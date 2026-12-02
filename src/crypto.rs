//! The self-describing encrypted container format (see `FORMAT.md`).
//!
//! Every encrypted file is:
//!
//! ```text
//! DIARY ENCRYPTED FILE v1\n
//! key: value\n   (one line per field, ASCII, LF line endings)
//! ...\n
//! \n             (blank line terminates the header)
//! <ciphertext><16-byte GCM tag>
//! ```
//!
//! The exact header bytes, including the terminating blank line, are the AES-GCM
//! associated data. The key is `scrypt(password UTF-8, salt, N, r, p, 32)`.

use std::fmt;
use std::io::Read;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

pub const MAGIC: &str = "DIARY ENCRYPTED FILE v1";
/// Headers larger than this are rejected before anything else is allocated.
pub const MAX_HEADER_LEN: usize = 4096;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 12;
pub const KEY_LEN: usize = 32;
pub const TAG_LEN: usize = 16;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("not a diary encrypted file (missing '{MAGIC}' header)")]
    NotEncrypted,
    #[error("malformed header: {0}")]
    Malformed(String),
    #[error("unsupported format: {0}")]
    Unsupported(String),
    #[error("authentication failed (wrong password, or the file was modified or truncated)")]
    Authentication,
    #[error("no key available for this file's salt and KDF parameters")]
    MissingKey,
    #[error("key derivation failed: {0}")]
    Kdf(String),
    #[error("random number generator failure")]
    Rng,
}

/// scrypt cost parameters. `n` is always a power of two and stored as `log_n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KdfParams {
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
}

impl KdfParams {
    /// N = 2^17 (131072), r = 8, p = 1: ~128 MiB and a few hundred ms on a laptop.
    pub const DEFAULT: KdfParams = KdfParams { log_n: 17, r: 8, p: 1 };
    /// Cheap parameters for tests only.
    pub const TESTING: KdfParams = KdfParams { log_n: 10, r: 8, p: 1 };

    pub fn n(&self) -> u64 {
        1u64 << self.log_n
    }

    /// Memory needed by scrypt, in bytes (128 * r * N).
    pub fn memory_bytes(&self) -> u64 {
        128 * self.r as u64 * self.n()
    }

    /// Reject parameters that are unreasonable before spending memory or time.
    pub fn validate(&self) -> Result<(), CryptoError> {
        if !(10..=22).contains(&self.log_n) {
            return Err(CryptoError::Unsupported(format!(
                "scrypt-n {} outside the supported range 2^10..2^22",
                self.n()
            )));
        }
        if !(1..=32).contains(&self.r) {
            return Err(CryptoError::Unsupported(format!("scrypt-r {} outside 1..=32", self.r)));
        }
        if !(1..=16).contains(&self.p) {
            return Err(CryptoError::Unsupported(format!("scrypt-p {} outside 1..=16", self.p)));
        }
        if self.memory_bytes() > 2 * 1024 * 1024 * 1024 {
            return Err(CryptoError::Unsupported("scrypt parameters need more than 2 GiB".into()));
        }
        Ok(())
    }
}

/// What an encrypted container holds. Only affects descriptive header fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    Markdown,
    Sqlite,
    Embeddings,
}

impl ContentKind {
    pub fn content_type(self) -> &'static str {
        match self {
            ContentKind::Markdown => "text/markdown",
            ContentKind::Sqlite => "application/vnd.sqlite3",
            ContentKind::Embeddings => "application/x-diary-embeddings",
        }
    }
    pub fn plaintext_encoding(self) -> &'static str {
        match self {
            ContentKind::Markdown => "UTF-8",
            _ => "binary",
        }
    }
}

/// A 32-byte AES key, wiped from memory on drop.
#[derive(Clone)]
pub struct DerivedKey(Zeroizing<[u8; KEY_LEN]>);

impl fmt::Debug for DerivedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DerivedKey(<redacted>)")
    }
}

impl DerivedKey {
    pub fn derive(password: &str, salt: &[u8; SALT_LEN], params: KdfParams) -> Result<Self, CryptoError> {
        params.validate()?;
        let sp = scrypt::Params::new(params.log_n, params.r, params.p)
            .map_err(|e| CryptoError::Kdf(e.to_string()))?;
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        scrypt::scrypt(password.as_bytes(), salt, &sp, out.as_mut())
            .map_err(|e| CryptoError::Kdf(e.to_string()))?;
        Ok(DerivedKey(out))
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(self.0.as_ref()).expect("32-byte key")
    }
}

/// The identity of a key: salt + KDF parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyId {
    pub salt: [u8; SALT_LEN],
    pub params: KdfParams,
}

impl KeyId {
    pub fn random(params: KdfParams) -> Result<Self, CryptoError> {
        let mut salt = [0u8; SALT_LEN];
        getrandom::fill(&mut salt).map_err(|_| CryptoError::Rng)?;
        Ok(KeyId { salt, params })
    }
}

/// All keys derived during this session. The first key is used for new writes.
#[derive(Default)]
pub struct KeyRing {
    keys: Vec<(KeyId, DerivedKey)>,
}

impl fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyRing({} keys)", self.keys.len())
    }
}

impl KeyRing {
    pub fn new(primary: KeyId, key: DerivedKey) -> Self {
        KeyRing { keys: vec![(primary, key)] }
    }
    pub fn add(&mut self, id: KeyId, key: DerivedKey) {
        if self.get(&id).is_none() {
            self.keys.push((id, key));
        }
    }
    pub fn get(&self, id: &KeyId) -> Option<&DerivedKey> {
        self.keys.iter().find(|(k, _)| k == id).map(|(_, v)| v)
    }
    pub fn primary(&self) -> Option<(KeyId, &DerivedKey)> {
        self.keys.first().map(|(k, v)| (*k, v))
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
    /// Drop (and thereby zeroize) every key.
    pub fn clear(&mut self) {
        self.keys.clear();
    }

    /// Encrypt with the primary key.
    pub fn encrypt(&self, kind: ContentKind, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let (id, key) = self.primary().ok_or(CryptoError::MissingKey)?;
        encrypt(key, id, kind, plaintext)
    }

    /// Decrypt with whichever key matches the file's header.
    pub fn decrypt(&self, data: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let header = Header::parse(data)?;
        let key = self.get(&header.key_id()).ok_or(CryptoError::MissingKey)?;
        decrypt_with(key, &header, data)
    }
}

/// A parsed header. `len` is the byte offset where the payload starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub params: KdfParams,
    pub salt: [u8; SALT_LEN],
    pub nonce: [u8; NONCE_LEN],
    pub content_type: String,
    pub plaintext_encoding: String,
    pub len: usize,
}

impl Header {
    pub fn key_id(&self) -> KeyId {
        KeyId { salt: self.salt, params: self.params }
    }

    /// Render the canonical header text (including the terminating blank line).
    pub fn render(id: KeyId, nonce: &[u8; NONCE_LEN], kind: ContentKind) -> String {
        format!(
            "{MAGIC}\n\
             cipher: AES-256-GCM\n\
             kdf: scrypt\n\
             scrypt-n: {}\n\
             scrypt-r: {}\n\
             scrypt-p: {}\n\
             salt: {}\n\
             nonce: {}\n\
             key-length: 32 bytes\n\
             password-encoding: UTF-8\n\
             plaintext-encoding: {}\n\
             content-type: {}\n\
             payload: raw ciphertext followed by 16-byte GCM tag\n\
             aad: entire header including terminating blank line\n\
             delimiter: LF LF\n\
             \n",
            id.params.n(),
            id.params.r,
            id.params.p,
            hex::encode(id.salt),
            hex::encode(nonce),
            kind.plaintext_encoding(),
            kind.content_type(),
        )
    }

    /// Parse and validate a header from the start of `data`.
    pub fn parse(data: &[u8]) -> Result<Header, CryptoError> {
        if !data.starts_with(MAGIC.as_bytes()) {
            return Err(CryptoError::NotEncrypted);
        }
        let window = &data[..data.len().min(MAX_HEADER_LEN)];
        let end = window
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(|| CryptoError::Malformed(format!("no blank line within the first {MAX_HEADER_LEN} bytes")))?;
        let len = end + 2;
        let text = std::str::from_utf8(&data[..end])
            .map_err(|_| CryptoError::Malformed("header is not ASCII".into()))?;
        if !text.is_ascii() || text.contains('\r') {
            return Err(CryptoError::Malformed("header must be ASCII with LF line endings".into()));
        }
        let mut lines = text.split('\n');
        let first = lines.next().unwrap_or_default();
        if first != MAGIC {
            if first.starts_with("DIARY ENCRYPTED FILE v") {
                return Err(CryptoError::Unsupported(format!("format version '{first}'")));
            }
            return Err(CryptoError::NotEncrypted);
        }

        let mut fields: Vec<(&str, &str)> = Vec::new();
        for line in lines {
            let (k, v) = line
                .split_once(": ")
                .ok_or_else(|| CryptoError::Malformed(format!("bad header line '{line}'")))?;
            if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return Err(CryptoError::Malformed(format!("bad header key '{k}'")));
            }
            if fields.iter().any(|(fk, _)| *fk == k) {
                return Err(CryptoError::Malformed(format!("duplicate header field '{k}'")));
            }
            fields.push((k, v.trim()));
        }
        let get = |k: &str| -> Result<&str, CryptoError> {
            fields
                .iter()
                .find(|(fk, _)| *fk == k)
                .map(|(_, v)| *v)
                .ok_or_else(|| CryptoError::Malformed(format!("missing required field '{k}'")))
        };

        if get("cipher")? != "AES-256-GCM" {
            return Err(CryptoError::Unsupported(format!("cipher '{}'", get("cipher")?)));
        }
        if get("kdf")? != "scrypt" {
            return Err(CryptoError::Unsupported(format!("kdf '{}'", get("kdf")?)));
        }
        if get("key-length")? != "32 bytes" {
            return Err(CryptoError::Unsupported(format!("key-length '{}'", get("key-length")?)));
        }
        if let Ok(enc) = get("password-encoding") {
            if !enc.eq_ignore_ascii_case("UTF-8") {
                return Err(CryptoError::Unsupported(format!("password-encoding '{enc}'")));
            }
        }
        let parse_u64 = |k: &str| -> Result<u64, CryptoError> {
            let v = get(k)?;
            if v.is_empty() || v.len() > 12 || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(CryptoError::Malformed(format!("field '{k}' is not a number")));
            }
            v.parse::<u64>().map_err(|_| CryptoError::Malformed(format!("field '{k}' is not a number")))
        };
        let n = parse_u64("scrypt-n")?;
        if n < 2 || !n.is_power_of_two() {
            return Err(CryptoError::Malformed("scrypt-n must be a power of two".into()));
        }
        let params = KdfParams {
            log_n: n.trailing_zeros() as u8,
            r: u32::try_from(parse_u64("scrypt-r")?).map_err(|_| CryptoError::Malformed("scrypt-r".into()))?,
            p: u32::try_from(parse_u64("scrypt-p")?).map_err(|_| CryptoError::Malformed("scrypt-p".into()))?,
        };
        params.validate()?;

        let salt = decode_fixed::<SALT_LEN>(get("salt")?, "salt")?;
        let nonce = decode_fixed::<NONCE_LEN>(get("nonce")?, "nonce")?;
        let content_type = get("content-type").unwrap_or("application/octet-stream").to_string();
        let plaintext_encoding = get("plaintext-encoding").unwrap_or("binary").to_string();

        if data.len() < len + TAG_LEN {
            return Err(CryptoError::Malformed("file is truncated (payload shorter than the GCM tag)".into()));
        }
        Ok(Header { params, salt, nonce, content_type, plaintext_encoding, len })
    }

    /// Read and parse only the header of a file on disk (cheap fingerprinting).
    pub fn read_from_file(path: &Path) -> Result<(Header, u64), std::io::Error> {
        let mut f = std::fs::File::open(path)?;
        let size = f.metadata()?.len();
        let mut buf = Vec::with_capacity(MAX_HEADER_LEN + TAG_LEN);
        (&mut f).take((MAX_HEADER_LEN + TAG_LEN) as u64).read_to_end(&mut buf)?;
        Header::parse(&buf)
            .map(|h| (h, size))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    }
}

fn decode_fixed<const N: usize>(v: &str, name: &str) -> Result<[u8; N], CryptoError> {
    if v.len() != N * 2 {
        return Err(CryptoError::Malformed(format!("{name} must be {N} bytes of hex")));
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(v, &mut out).map_err(|_| CryptoError::Malformed(format!("{name} is not valid hex")))?;
    Ok(out)
}

pub fn random_nonce() -> Result<[u8; NONCE_LEN], CryptoError> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| CryptoError::Rng)?;
    Ok(nonce)
}

/// Encrypt `plaintext` into a complete container. A fresh nonce is generated every call.
pub fn encrypt(key: &DerivedKey, id: KeyId, kind: ContentKind, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let nonce = random_nonce()?;
    let header = Header::render(id, &nonce, kind);
    let ct = key
        .cipher()
        .encrypt(&Nonce::from(nonce), Payload { msg: plaintext, aad: header.as_bytes() })
        .map_err(|_| CryptoError::Authentication)?;
    let mut out = Vec::with_capacity(header.len() + ct.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Decrypt a full container whose header has already been parsed.
pub fn decrypt_with(key: &DerivedKey, header: &Header, data: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let aad = &data[..header.len];
    let ct = &data[header.len..];
    let pt = key
        .cipher()
        .decrypt(&Nonce::from(header.nonce), Payload { msg: ct, aad })
        .map_err(|_| CryptoError::Authentication)?;
    Ok(Zeroizing::new(pt))
}

/// Convenience: derive from a password and decrypt (used by tests and tools).
pub fn decrypt_with_password(password: &str, data: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let header = Header::parse(data)?;
    let key = DerivedKey::derive(password, &header.salt, header.params)?;
    decrypt_with(&key, &header, data)
}

/// Wipe a password string in place.
pub fn wipe(s: &mut String) {
    s.zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring() -> (KeyRing, KeyId) {
        let id = KeyId::random(KdfParams::TESTING).unwrap();
        let key = DerivedKey::derive("correct horse", &id.salt, id.params).unwrap();
        (KeyRing::new(id, key), id)
    }

    #[test]
    fn round_trip_unicode() {
        let (ring, _) = ring();
        let text = "# Café ☕\n\nnaïve 東京 🌧️\n";
        let enc = ring.encrypt(ContentKind::Markdown, text.as_bytes()).unwrap();
        assert!(enc.starts_with(MAGIC.as_bytes()));
        let dec = ring.decrypt(&enc).unwrap();
        assert_eq!(std::str::from_utf8(&dec).unwrap(), text);
        // Also decryptable from the password alone.
        let dec = decrypt_with_password("correct horse", &enc).unwrap();
        assert_eq!(&dec[..], text.as_bytes());
    }

    #[test]
    fn empty_plaintext() {
        let (ring, _) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"").unwrap();
        assert_eq!(ring.decrypt(&enc).unwrap().len(), 0);
    }

    #[test]
    fn header_shape_matches_spec() {
        let (ring, id) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"x").unwrap();
        let h = Header::parse(&enc).unwrap();
        let text = std::str::from_utf8(&enc[..h.len]).unwrap();
        assert!(text.ends_with("delimiter: LF LF\n\n"));
        assert!(text.contains(&format!("salt: {}\n", hex::encode(id.salt))));
        assert!(text.contains("scrypt-n: 1024\n"));
        assert!(text.contains("content-type: text/markdown\n"));
        assert_eq!(enc.len(), h.len + 1 + TAG_LEN);
    }

    #[test]
    fn wrong_password() {
        let (ring, _) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"secret").unwrap();
        assert!(matches!(decrypt_with_password("wrong", &enc), Err(CryptoError::Authentication)));
    }

    #[test]
    fn nonces_are_fresh() {
        let (ring, _) = ring();
        let a = Header::parse(&ring.encrypt(ContentKind::Markdown, b"same").unwrap()).unwrap();
        let b = Header::parse(&ring.encrypt(ContentKind::Markdown, b"same").unwrap()).unwrap();
        assert_ne!(a.nonce, b.nonce);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            assert!(seen.insert(random_nonce().unwrap()));
        }
    }

    #[test]
    fn header_tampering_detected() {
        let (ring, _) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"secret").unwrap();
        // Change a descriptive field: still parses, but authentication must fail.
        let s = String::from_utf8_lossy(&enc).into_owned();
        assert!(s.contains("content-type: text/markdown"));
        let mut tampered = enc.clone();
        let pos = find(&tampered, b"text/markdown").unwrap();
        tampered[pos] = b'T';
        assert!(matches!(ring.decrypt(&tampered), Err(CryptoError::Authentication)));
        // Changing the KDF parameters changes the key -> missing key in ring.
        let tampered = String::from_utf8_lossy(&enc).replacen("scrypt-r: 8", "scrypt-r: 9", 1);
        assert!(ring.decrypt(tampered.as_bytes()).is_err());
    }

    #[test]
    fn ciphertext_tampering_detected() {
        let (ring, _) = ring();
        let mut enc = ring.encrypt(ContentKind::Markdown, b"secret entry").unwrap();
        let last = enc.len() - 1;
        enc[last] ^= 1;
        assert!(matches!(ring.decrypt(&enc), Err(CryptoError::Authentication)));
        let mut enc = ring.encrypt(ContentKind::Markdown, b"secret entry").unwrap();
        let h = Header::parse(&enc).unwrap();
        enc[h.len] ^= 0x80;
        assert!(matches!(ring.decrypt(&enc), Err(CryptoError::Authentication)));
    }

    #[test]
    fn truncation_detected() {
        let (ring, _) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"secret entry").unwrap();
        let h = Header::parse(&enc).unwrap();
        assert!(ring.decrypt(&enc[..enc.len() - 1]).is_err());
        assert!(ring.decrypt(&enc[..h.len + 3]).is_err());
        assert!(ring.decrypt(&enc[..h.len - 1]).is_err());
        assert!(ring.decrypt(&enc[..10]).is_err());
    }

    #[test]
    fn malformed_headers_rejected() {
        let (ring, _) = ring();
        let enc = ring.encrypt(ContentKind::Markdown, b"x").unwrap();
        let s = String::from_utf8_lossy(&enc[..Header::parse(&enc).unwrap().len]).into_owned();
        let body = &enc[s.len()..];
        let cases = [
            s.replacen("cipher: AES-256-GCM\n", "cipher: AES-256-GCM\ncipher: AES-256-GCM\n", 1),
            s.replacen("cipher: AES-256-GCM", "cipher: ChaCha20", 1),
            s.replacen("kdf: scrypt", "kdf: argon2", 1),
            s.replacen("scrypt-n: 1024", "scrypt-n: 1000", 1),
            s.replacen("scrypt-n: 1024", "scrypt-n: 1099511627776", 1),
            s.replacen("scrypt-n: 1024", "scrypt-n: abc", 1),
            s.replacen("scrypt-p: 1", "scrypt-p: 9999", 1),
            s.replacen("salt: ", "salt: 00", 1),
            s.replacen("nonce: ", "nonce: zz", 1),
            s.replacen("salt: ", "pepper: ", 1),
            s.replacen("DIARY ENCRYPTED FILE v1", "DIARY ENCRYPTED FILE v9", 1),
            s.replacen("kdf: scrypt\n", "kdf scrypt\n", 1),
            s.replace('\n', "\r\n"),
        ];
        for (i, c) in cases.iter().enumerate() {
            let mut data = c.as_bytes().to_vec();
            data.extend_from_slice(body);
            assert!(Header::parse(&data).is_err(), "case {i} should be rejected: {c}");
        }
        // Huge header without terminator.
        let mut big = MAGIC.as_bytes().to_vec();
        big.extend(std::iter::repeat_n(b'a', 10_000));
        assert!(matches!(Header::parse(&big), Err(CryptoError::Malformed(_))));
        assert!(matches!(Header::parse(b"# plain markdown"), Err(CryptoError::NotEncrypted)));
    }

    fn find(h: &[u8], n: &[u8]) -> Option<usize> {
        h.windows(n.len()).position(|w| w == n)
    }
}
