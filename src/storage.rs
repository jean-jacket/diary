//! On-disk layout of a diary directory. This module is the only place that
//! knows how dates map to paths and how files are written atomically.
//!
//! ```text
//! <root>/entries/YYYY/MM/YYYY-MM-DD.enc   canonical entries
//! <root>/cache/search.db.enc             derived, disposable
//! <root>/cache/embeddings.bin.enc        derived, disposable
//! ```

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Datelike, NaiveDate};

pub const ENTRY_EXT: &str = "enc";
pub const ENTRIES_DIR: &str = "entries";
pub const CACHE_DIR: &str = "cache";
pub const SEARCH_CACHE: &str = "search.db.enc";
pub const EMBEDDINGS_CACHE: &str = "embeddings.bin.enc";
const LOCK_FILE: &str = ".diary.lock";

#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
}

/// Result of scanning the entries tree.
#[derive(Debug, Default)]
pub struct Discovery {
    pub entries: BTreeMap<NaiveDate, PathBuf>,
    /// Files or directories that look out of place (reported, never touched).
    pub problems: Vec<(PathBuf, String)>,
}

/// Held for the lifetime of the process to keep other instances out.
#[derive(Debug)]
pub struct DirLock {
    _file: File,
}

impl Storage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Storage { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn entries_dir(&self) -> PathBuf {
        self.root.join(ENTRIES_DIR)
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join(CACHE_DIR)
    }
    pub fn cache_path(&self, name: &str) -> PathBuf {
        self.cache_dir().join(name)
    }

    /// Whether this directory already looks like a diary.
    pub fn exists(&self) -> bool {
        self.entries_dir().is_dir()
    }

    /// Create the top-level directories (year/month directories are created lazily).
    pub fn create(&self) -> Result<()> {
        fs::create_dir_all(self.entries_dir()).with_context(|| format!("creating {}", self.entries_dir().display()))?;
        fs::create_dir_all(self.cache_dir())?;
        Ok(())
    }

    /// Take an advisory exclusive lock so two instances can't overwrite each other.
    pub fn lock(&self) -> Result<DirLock> {
        fs::create_dir_all(&self.root)?;
        let path = self.root.join(LOCK_FILE);
        let file = File::options().create(true).truncate(false).write(true).open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(DirLock { _file: file }),
            Err(fs::TryLockError::WouldBlock) => {
                anyhow::bail!("another diary instance is already using {}", self.root.display())
            }
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Canonical path for a date: `entries/YYYY/MM/YYYY-MM-DD.enc`.
    pub fn entry_path(&self, date: NaiveDate) -> PathBuf {
        self.entries_dir()
            .join(format!("{:04}", date.year()))
            .join(format!("{:02}", date.month()))
            .join(format!("{}.{ENTRY_EXT}", date.format("%Y-%m-%d")))
    }

    /// Inverse of [`entry_path`]: validates that the filename date agrees with
    /// its year and month directories.
    pub fn date_from_path(&self, path: &Path) -> Option<NaiveDate> {
        let rel = path.strip_prefix(self.entries_dir()).ok()?;
        let parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_str()).collect::<Option<_>>()?;
        let [year, month, file] = parts.as_slice() else { return None };
        let date = parse_date_filename(file, ENTRY_EXT)?;
        (is_digits(year, 4) && is_digits(month, 2) && *year == format!("{:04}", date.year()) && *month == format!("{:02}", date.month()))
            .then_some(date)
    }

    /// Walk `entries/YYYY/MM/` and collect canonical entries.
    pub fn discover(&self) -> Result<Discovery> {
        let mut out = Discovery::default();
        let root = self.entries_dir();
        if !root.is_dir() {
            return Ok(out);
        }
        for year in read_dir_sorted(&root)? {
            let yname = file_name(&year);
            if yname.starts_with('.') {
                continue;
            }
            if !year.is_dir() || !is_digits(&yname, 4) {
                out.problems.push((year, "unexpected item in entries/ (expected a YYYY directory)".into()));
                continue;
            }
            for month in read_dir_sorted(&year)? {
                let mname = file_name(&month);
                if mname.starts_with('.') {
                    continue;
                }
                if !month.is_dir() || !is_digits(&mname, 2) || !(1..=12).contains(&mname.parse::<u32>().unwrap_or(0)) {
                    out.problems.push((month, "unexpected item (expected a MM directory)".into()));
                    continue;
                }
                for file in read_dir_sorted(&month)? {
                    let fname = file_name(&file);
                    if fname.starts_with('.') || fname.ends_with(".tmp") {
                        continue;
                    }
                    match self.date_from_path(&file) {
                        Some(date) if file.is_file() => {
                            out.entries.insert(date, file);
                        }
                        _ => out.problems.push((file, "file name does not match its year/month directory".into())),
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn read_entry_bytes(&self, date: NaiveDate) -> Result<Option<Vec<u8>>> {
        read_optional(&self.entry_path(date))
    }

    /// Atomically write an (already encrypted) entry, creating YYYY/MM lazily.
    pub fn write_entry_bytes(&self, date: NaiveDate, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.entry_path(date);
        atomic_write(&path, bytes)?;
        Ok(path)
    }

    /// Remove an entry file, plus its month/year directories if they become empty.
    pub fn remove_entry(&self, date: NaiveDate) -> Result<()> {
        let path = self.entry_path(date);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        if let Some(month) = path.parent() {
            let _ = fs::remove_dir(month); // only succeeds when empty
            if let Some(year) = month.parent() {
                let _ = fs::remove_dir(year);
            }
        }
        Ok(())
    }

    pub fn read_cache_bytes(&self, name: &str) -> Result<Option<Vec<u8>>> {
        read_optional(&self.cache_path(name))
    }

    pub fn write_cache_bytes(&self, name: &str, bytes: &[u8]) -> Result<()> {
        atomic_write(&self.cache_path(name), bytes)
    }
}

/// Parse `YYYY-MM-DD.<ext>` into a valid calendar date.
pub fn parse_date_filename(name: &str, ext: &str) -> Option<NaiveDate> {
    let stem = name.strip_suffix(ext)?.strip_suffix('.')?;
    let b = stem.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if !(is_digits(&stem[0..4], 4) && is_digits(&stem[5..7], 2) && is_digits(&stem[8..10], 2)) {
        return None;
    }
    NaiveDate::parse_from_str(stem, "%Y-%m-%d").ok()
}

fn is_digits(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit())
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    v.sort();
    Ok(v)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write via a temporary file in the same directory, fsync, then rename over
/// the destination. Readers see either the old or the new file, never a mix.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".")
        .suffix(".tmp")
        .tempfile_in(dir)
        .with_context(|| format!("creating temporary file in {}", dir.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error).with_context(|| format!("replacing {}", path.display()))?;
    // Make the rename durable. On macOS `sync_all` is F_FULLFSYNC, which
    // already flushes the whole device cache, so a second one for the
    // directory only doubles the cost of every save.
    #[cfg(not(target_os = "macos"))]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Copy a directory tree (used for encrypted backups).
pub fn copy_tree(src: &Path, dst: &Path) -> Result<u64> {
    let mut n = 0;
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if from.is_dir() {
            n += copy_tree(&from, &to)?;
        } else {
            if to.exists() {
                anyhow::bail!("refusing to overwrite {}", to.display());
            }
            fs::copy(&from, &to)?;
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn date_path_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Storage::new(tmp.path());
        for date in [d(2024, 1, 1), d(2024, 2, 29), d(2026, 11, 29), d(1999, 12, 31), d(2025, 6, 14)] {
            let p = s.entry_path(date);
            assert!(p.ends_with(format!("entries/{}/{}", date.format("%Y/%m"), date.format("%Y-%m-%d.enc"))));
            assert_eq!(s.date_from_path(&p), Some(date));
        }
    }

    #[test]
    fn mismatched_paths_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Storage::new(tmp.path());
        let e = s.entries_dir();
        for bad in [
            e.join("2024/02/2024-01-01.enc"),
            e.join("2023/01/2024-01-01.enc"),
            e.join("2024/1/2024-01-01.enc"),
            e.join("2024/01/2024-01-32.enc"),
            e.join("2023/02/2023-02-29.enc"),
            e.join("2024/01/2024-01-01.md"),
            e.join("2024/01/extra/2024-01-01.enc"),
            e.join("2024-01-01.enc"),
        ] {
            assert_eq!(s.date_from_path(&bad), None, "{}", bad.display());
        }
    }

    #[test]
    fn filename_parsing() {
        assert_eq!(parse_date_filename("2024-02-29.md", "md"), Some(d(2024, 2, 29)));
        for bad in ["2023-02-29.md", "2024-13-01.md", "2024-1-01.md", "2024-01-01.txt", "x2024-01-01.md", "2024-01-01.md.bak", "２０２４-01-01.md"] {
            assert_eq!(parse_date_filename(bad, "md"), None, "{bad}");
        }
    }

    #[test]
    fn lazy_dirs_and_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Storage::new(tmp.path());
        s.create().unwrap();
        assert!(!s.entries_dir().join("2024").exists());
        for date in [d(2024, 1, 1), d(2024, 12, 31), d(2025, 6, 14)] {
            s.write_entry_bytes(date, b"x").unwrap();
        }
        assert!(s.entries_dir().join("2024/12").is_dir());
        fs::write(s.entries_dir().join("2024/01/2024-02-01.enc"), b"misplaced").unwrap();
        fs::write(s.entries_dir().join("2024/01/notes.txt"), b"?").unwrap();
        fs::create_dir_all(s.entries_dir().join("misc")).unwrap();
        let found = s.discover().unwrap();
        assert_eq!(found.entries.keys().copied().collect::<Vec<_>>(), vec![d(2024, 1, 1), d(2024, 12, 31), d(2025, 6, 14)]);
        assert_eq!(found.problems.len(), 3);
        // Misplaced files are reported, never removed.
        assert!(s.entries_dir().join("2024/01/2024-02-01.enc").exists());
    }

    #[test]
    fn atomic_replace() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a/b/file.enc");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        let leftovers: Vec<_> = fs::read_dir(p.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temporary files left behind");
    }

    #[test]
    fn advisory_lock_excludes_second_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Storage::new(tmp.path());
        let l = s.lock().unwrap();
        assert!(s.lock().is_err());
        drop(l);
        assert!(s.lock().is_ok());
    }
}
