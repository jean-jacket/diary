//! Plaintext Markdown export and encrypted backups. Nothing is ever overwritten.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Local, NaiveDate};

use crate::storage::{self, Storage};
use crate::vault::Vault;

pub const FORMAT_MD: &str = include_str!("../FORMAT.md");
pub const RECOVER_PY: &str = include_str!("../scripts/recover.py");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `YYYY/MM/YYYY-MM-DD.md`
    Hierarchical,
    /// `YYYY-MM-DD.md` in one directory (compatible with the importer).
    Flat,
}

#[derive(Debug, Default, Clone)]
pub struct ExportSummary {
    pub written: usize,
    pub skipped_existing: Vec<PathBuf>,
    pub failed: Vec<(NaiveDate, String)>,
}

pub fn export_path(dest: &Path, date: NaiveDate, layout: Layout) -> PathBuf {
    let name = format!("{}.md", date.format("%Y-%m-%d"));
    match layout {
        Layout::Flat => dest.join(name),
        Layout::Hierarchical => dest.join(format!("{:04}", date.year())).join(format!("{:02}", date.month())).join(name),
    }
}

/// Write a new file; fails if it already exists.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Export one entry's original Markdown into `dest_dir`.
pub fn export_one(vault: &Vault, date: NaiveDate, dest_dir: &Path) -> Result<PathBuf> {
    let text = vault.read_entry(date)?.with_context(|| format!("no entry for {date}"))?;
    let path = export_path(dest_dir, date, Layout::Flat);
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    write_new(&path, &text).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Export every entry. Existing files are skipped and reported.
pub fn export_all(
    vault: &Vault,
    dates: &[NaiveDate],
    dest: &Path,
    layout: Layout,
    mut progress: impl FnMut(usize, usize),
) -> Result<ExportSummary> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut s = ExportSummary::default();
    for (i, &date) in dates.iter().enumerate() {
        progress(i, dates.len());
        let path = export_path(dest, date, layout);
        if path.exists() {
            s.skipped_existing.push(path);
            continue;
        }
        match vault.read_entry(date) {
            Ok(Some(text)) => match write_new(&path, &text) {
                Ok(()) => s.written += 1,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => s.skipped_existing.push(path),
                Err(e) => s.failed.push((date, e.to_string())),
            },
            Ok(None) => {}
            Err(e) => s.failed.push((date, format!("{e:#}"))),
        }
    }
    progress(dates.len(), dates.len());
    Ok(s)
}

/// Copy the encrypted entries (never plaintext) into a new timestamped
/// directory together with FORMAT.md and the standalone recovery script, so
/// the backup is recoverable without this application.
pub fn backup(storage: &Storage, dest_parent: &Path) -> Result<(PathBuf, u64)> {
    let name = format!("diary-backup-{}", Local::now().format("%Y%m%d-%H%M%S"));
    let dest = dest_parent.join(name);
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    fs::create_dir_all(&dest)?;
    let n = storage::copy_tree(&storage.entries_dir(), &dest.join(storage::ENTRIES_DIR))?;
    write_new(&dest.join("FORMAT.md"), FORMAT_MD)?;
    write_new(&dest.join("recover.py"), RECOVER_PY)?;
    write_new(
        &dest.join("README.txt"),
        "Encrypted diary backup.\n\nEach entries/YYYY/MM/YYYY-MM-DD.enc file is self-describing: open one in a text\n\
         editor to read its header. FORMAT.md documents the format; recover.py decrypts it:\n\n\
         \x20   pip install cryptography\n\x20   python3 recover.py . recovered/\n",
    )?;
    Ok((dest, n))
}
