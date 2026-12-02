//! An unlocked diary: storage plus the session's derived keys. Every read and
//! write of encrypted data in the application goes through here.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::crypto::{ContentKind, CryptoError, DerivedKey, Header, KdfParams, KeyId, KeyRing};
use crate::storage::{Discovery, EMBEDDINGS_CACHE, SEARCH_CACHE, Storage};

#[derive(Debug, Error)]
pub enum UnlockError {
    #[error("incorrect password")]
    WrongPassword,
    #[error("no encrypted files found; this diary has not been set up yet")]
    NoFiles,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    Unchanged,
}

/// An entry file on disk with a cheap change fingerprint (nonce + size).
#[derive(Debug, Clone)]
pub struct EntryFile {
    pub path: PathBuf,
    pub fingerprint: String,
}

#[derive(Debug)]
pub struct Vault {
    pub storage: Storage,
    keys: KeyRing,
}

impl Vault {
    /// Create a brand-new diary with a fresh random salt.
    pub fn create(storage: Storage, password: &str, params: KdfParams) -> Result<Vault> {
        storage.create()?;
        let id = KeyId::random(params)?;
        let key = DerivedKey::derive(password, &id.salt, id.params)?;
        Ok(Vault { storage, keys: KeyRing::new(id, key) })
    }

    /// Derive keys for the salts found in the diary and verify the password.
    pub fn unlock(storage: Storage, password: &str) -> Result<Vault, UnlockError> {
        let discovery = storage.discover()?;
        let mut candidates: Vec<PathBuf> = discovery.entries.values().cloned().collect();
        for name in [SEARCH_CACHE, EMBEDDINGS_CACHE] {
            let p = storage.cache_path(name);
            if p.is_file() {
                candidates.push(p);
            }
        }
        // Group files by key identity; most common first.
        let mut groups: HashMap<KeyId, Vec<PathBuf>> = HashMap::new();
        for path in candidates {
            if let Ok((h, _)) = Header::read_from_file(&path) {
                groups.entry(h.key_id()).or_default().push(path);
            }
        }
        if groups.is_empty() {
            return Err(UnlockError::NoFiles);
        }
        let mut ordered: Vec<(KeyId, Vec<PathBuf>)> = groups.into_iter().collect();
        ordered.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.1[0].cmp(&b.1[0])));
        if ordered.len() > 8 {
            ordered.truncate(8); // bound KDF work; files with other salts will report errors
        }

        let mut ring: Option<KeyRing> = None;
        for (i, (id, files)) in ordered.iter().enumerate() {
            if id.params.validate().is_err() {
                continue;
            }
            let key = DerivedKey::derive(password, &id.salt, id.params).map_err(|e| anyhow!(e))?;
            let verified = files.iter().take(3).any(|p| {
                std::fs::read(p).ok().and_then(|d| Header::parse(&d).ok().map(|h| (h, d))).is_some_and(|(h, d)| {
                    crate::crypto::decrypt_with(&key, &h, &d).is_ok()
                })
            });
            match (&mut ring, verified) {
                (None, true) => ring = Some(KeyRing::new(*id, key)),
                (Some(r), true) => r.add(*id, key),
                (None, false) if i == 0 => return Err(UnlockError::WrongPassword),
                _ => {}
            }
        }
        let keys = ring.ok_or(UnlockError::WrongPassword)?;
        Ok(Vault { storage, keys })
    }

    pub fn key_id(&self) -> KeyId {
        self.keys.primary().expect("unlocked vault has a key").0
    }

    pub fn discover(&self) -> Result<Discovery> {
        self.storage.discover()
    }

    /// Discover entries and compute fingerprints from their headers only.
    pub fn scan(&self) -> Result<(BTreeMap<NaiveDate, EntryFile>, Vec<(PathBuf, String)>)> {
        let disc = self.storage.discover()?;
        let mut problems = disc.problems;
        let mut out = BTreeMap::new();
        for (date, path) in disc.entries {
            match Header::read_from_file(&path) {
                Ok((h, size)) => {
                    out.insert(date, EntryFile { fingerprint: format!("{}:{size}", hex::encode(h.nonce)), path });
                }
                Err(e) => problems.push((path, format!("unreadable header: {e}"))),
            }
        }
        Ok((out, problems))
    }

    pub fn decrypt_bytes(&self, data: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        self.keys.decrypt(data)
    }

    /// Read and decrypt an entry. `Ok(None)` if no entry exists for that date.
    pub fn read_entry(&self, date: NaiveDate) -> Result<Option<String>> {
        let Some(data) = self.storage.read_entry_bytes(date)? else { return Ok(None) };
        let pt = self.keys.decrypt(&data).with_context(|| format!("decrypting entry {date}"))?;
        let text = String::from_utf8(pt.to_vec()).map_err(|_| anyhow!("entry {date} is not valid UTF-8"))?;
        Ok(Some(text))
    }

    /// Encrypt and atomically write an entry. Never overwrites an existing
    /// file that cannot be authenticated with this session's keys.
    pub fn write_entry(&self, date: NaiveDate, text: &str) -> Result<WriteOutcome> {
        if let Some(existing) = self.storage.read_entry_bytes(date)? {
            match self.keys.decrypt(&existing) {
                Ok(pt) if pt.as_slice() == text.as_bytes() => return Ok(WriteOutcome::Unchanged),
                Ok(_) => {}
                Err(e) => bail!(
                    "refusing to overwrite {}: existing file cannot be decrypted ({e})",
                    self.storage.entry_path(date).display()
                ),
            }
        }
        let enc = self.keys.encrypt(ContentKind::Markdown, text.as_bytes())?;
        self.storage.write_entry_bytes(date, &enc)?;
        Ok(WriteOutcome::Written)
    }

    pub fn read_cache(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let Some(data) = self.storage.read_cache_bytes(name)? else { return Ok(None) };
        Ok(Some(self.keys.decrypt(&data).with_context(|| format!("decrypting cache {name}"))?))
    }

    pub fn write_cache(&self, name: &str, kind: ContentKind, bytes: &[u8]) -> Result<()> {
        let enc = self.keys.encrypt(kind, bytes)?;
        self.storage.write_cache_bytes(name, &enc)
    }

    /// Wipe keys. The vault is unusable afterwards.
    pub fn lock(mut self) {
        self.keys.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn create_write_unlock() {
        let tmp = tempfile::tempdir().unwrap();
        let v = Vault::create(Storage::new(tmp.path()), "pw", KdfParams::TESTING).unwrap();
        assert_eq!(v.write_entry(d("2024-02-29"), "leap day").unwrap(), WriteOutcome::Written);
        assert_eq!(v.write_entry(d("2024-02-29"), "leap day").unwrap(), WriteOutcome::Unchanged);
        assert_eq!(v.read_entry(d("2024-02-29")).unwrap().as_deref(), Some("leap day"));
        assert_eq!(v.read_entry(d("2024-03-01")).unwrap(), None);
        drop(v);
        assert!(matches!(Vault::unlock(Storage::new(tmp.path()), "nope"), Err(UnlockError::WrongPassword)));
        let v = Vault::unlock(Storage::new(tmp.path()), "pw").unwrap();
        assert_eq!(v.read_entry(d("2024-02-29")).unwrap().as_deref(), Some("leap day"));
    }

    #[test]
    fn empty_dir_has_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(Vault::unlock(Storage::new(tmp.path()), "pw"), Err(UnlockError::NoFiles)));
    }

    #[test]
    fn refuses_to_overwrite_unauthenticated_file() {
        let tmp = tempfile::tempdir().unwrap();
        let v = Vault::create(Storage::new(tmp.path()), "pw", KdfParams::TESTING).unwrap();
        v.write_entry(d("2025-01-01"), "hello").unwrap();
        let path = v.storage.entry_path(d("2025-01-01"));
        let mut bytes = std::fs::read(&path).unwrap();
        let n = bytes.len();
        bytes[n - 1] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(v.read_entry(d("2025-01-01")).is_err());
        assert!(v.write_entry(d("2025-01-01"), "new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "corrupt file left untouched");
    }

    #[test]
    fn fingerprints_change_on_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let v = Vault::create(Storage::new(tmp.path()), "pw", KdfParams::TESTING).unwrap();
        v.write_entry(d("2025-01-01"), "a").unwrap();
        let f1 = v.scan().unwrap().0[&d("2025-01-01")].fingerprint.clone();
        v.write_entry(d("2025-01-01"), "b").unwrap();
        let f2 = v.scan().unwrap().0[&d("2025-01-01")].fingerprint.clone();
        assert_ne!(f1, f2);
    }
}
