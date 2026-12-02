//! External editor integration.
//!
//! An entry is decrypted into memory-backed scratch storage, handed to
//! `$VISUAL`/`$EDITOR` as an ordinary `.md` file, and every save is encrypted
//! back into the canonical entry immediately. The scratch directory (not the
//! file) is watched because many editors save by writing a new file and
//! renaming it over the old one.
//!
//! Scratch storage:
//! * macOS: a RAM disk (`diskutil image attach --noMount ram://…`, falling back
//!   to `hdiutil attach -nomount`), formatted with `newfs_hfs` and mounted with
//!   `diskutil mount nobrowse` inside the per-user `$TMPDIR`. No root needed.
//! * Linux: a private directory in `/dev/shm` (tmpfs).
//! * Anywhere: `DIARY_SCRATCH_DIR` explicitly names a directory to use instead.
//!
//! If none of these is available, editing fails: plaintext is never silently
//! written to persistent storage.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use notify::{RecursiveMode, Watcher};

use crate::vault::{Vault, WriteOutcome};

/// Memory-backed scratch space for plaintext while an editor is open.
pub struct Scratch {
    dir: PathBuf,
    kind: ScratchKind,
}

enum ScratchKind {
    #[allow(dead_code)]
    RamDisk { device: String },
    Directory { remove: bool },
}

impl std::fmt::Debug for Scratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Scratch({})", self.dir.display())
    }
}

fn random_suffix() -> String {
    let mut b = [0u8; 6];
    let _ = getrandom::fill(&mut b);
    hex::encode(b)
}

impl Scratch {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn description(&self) -> String {
        match &self.kind {
            ScratchKind::RamDisk { device } => format!("RAM disk {device}"),
            ScratchKind::Directory { .. } => format!("{}", self.dir.display()),
        }
    }

    /// Use an explicit directory (tests, or `DIARY_SCRATCH_DIR`). The caller
    /// takes responsibility for it being appropriate for plaintext.
    pub fn in_directory(dir: &Path) -> Result<Self> {
        let d = dir.join(format!("diary-edit-{}", random_suffix()));
        create_private_dir(&d)?;
        Ok(Scratch { dir: d, kind: ScratchKind::Directory { remove: true } })
    }

    /// Create memory-backed scratch storage, or fail.
    pub fn memory_backed() -> Result<Self> {
        if let Some(dir) = std::env::var_os("DIARY_SCRATCH_DIR") {
            return Self::in_directory(Path::new(&dir));
        }
        #[cfg(target_os = "macos")]
        {
            macos_ramdisk()
        }
        #[cfg(target_os = "linux")]
        {
            let shm = Path::new("/dev/shm");
            if shm.is_dir() {
                return Self::in_directory(shm);
            }
            bail!("/dev/shm is not available; set DIARY_SCRATCH_DIR to a memory-backed directory")
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            bail!("no memory-backed storage known for this platform; set DIARY_SCRATCH_DIR")
        }
    }
}

fn create_private_dir(d: &Path) -> Result<()> {
    std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_quiet(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn macos_ramdisk() -> Result<Scratch> {
    const SECTORS: &str = "ram://65536"; // 32 MiB of 512-byte sectors
    let out = run_quiet("diskutil", &["image", "attach", "--noMount", SECTORS])
        .or_else(|_| run_quiet("hdiutil", &["attach", "-nomount", SECTORS]))
        .context("creating RAM disk")?;
    let device = out
        .split_whitespace()
        .find(|w| w.starts_with("/dev/disk"))
        .ok_or_else(|| anyhow!("unexpected output while creating RAM disk: {out}"))?
        .to_string();
    let detach = |dev: &str| {
        let _ = run_quiet("diskutil", &["eject", "force", dev]).or_else(|_| run_quiet("hdiutil", &["detach", "-force", dev]));
    };
    let mount = std::env::temp_dir().join(format!("diary-ram-{}-{}", std::process::id(), random_suffix()));
    let result = (|| -> Result<()> {
        run_quiet("newfs_hfs", &["-v", "DiaryScratch", &device])?;
        create_private_dir(&mount)?;
        run_quiet("diskutil", &["mount", "nobrowse", "-mountPoint", &mount.to_string_lossy(), &device])?;
        Ok(())
    })();
    if let Err(e) = result {
        detach(&device);
        let _ = std::fs::remove_dir(&mount);
        return Err(e.context("preparing RAM disk"));
    }
    Ok(Scratch { dir: mount, kind: ScratchKind::RamDisk { device } })
}

impl Drop for Scratch {
    fn drop(&mut self) {
        match &self.kind {
            ScratchKind::Directory { remove } => {
                if *remove {
                    let _ = std::fs::remove_dir_all(&self.dir);
                }
            }
            #[allow(unused_variables)]
            ScratchKind::RamDisk { device } => {
                #[cfg(target_os = "macos")]
                {
                    // Remove files first so nothing lingers if the eject is delayed.
                    if let Ok(rd) = std::fs::read_dir(&self.dir) {
                        for e in rd.flatten() {
                            let _ = std::fs::remove_dir_all(e.path()).or_else(|_| std::fs::remove_file(e.path()));
                        }
                    }
                    let _ = run_quiet("diskutil", &["eject", "force", device])
                        .or_else(|_| run_quiet("hdiutil", &["detach", "-force", device]));
                    let _ = std::fs::remove_dir(&self.dir);
                }
            }
        }
    }
}

/// The editor command: `$VISUAL`, `$EDITOR`, or the first of nvim/vim/vi/nano found on PATH.
pub fn editor_command() -> Option<String> {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                return Some(v);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for cand in ["nvim", "vim", "vi", "nano"] {
        if std::env::split_paths(&path).any(|p| p.join(cand).is_file()) {
            return Some(cand.to_string());
        }
    }
    None
}

/// Launch the editor on `file` and wait for it to exit. The command is run via
/// `sh -c` so values like `code --wait` work.
pub fn launch_editor(file: &Path) -> Result<ExitStatus> {
    let editor = editor_command().ok_or_else(|| anyhow!("no editor found: set $EDITOR"))?;
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("diary-editor")
        .arg(file)
        .current_dir(file.parent().unwrap_or(Path::new(".")))
        .status()
        .with_context(|| format!("launching editor '{editor}'"))?;
    Ok(status)
}

pub fn new_entry_template(date: NaiveDate) -> String {
    format!("# {}\n\n", date.format("%A, %-d %B %Y"))
}

#[derive(Debug, Default, Clone)]
pub struct EditOutcome {
    /// Number of times the canonical entry was rewritten.
    pub writes: usize,
    /// Whether an entry exists for the date after editing.
    pub exists: bool,
    pub errors: Vec<String>,
}

/// Tracks what has been persisted and decides whether a snapshot must be written.
struct Syncer<'a> {
    vault: &'a Vault,
    date: NaiveDate,
    /// Plaintext currently in the canonical file (None: no entry yet).
    persisted: Option<String>,
    template: String,
    outcome: EditOutcome,
}

impl Syncer<'_> {
    fn sync(&mut self, text: &str) {
        if self.persisted.as_deref() == Some(text) {
            return;
        }
        if self.persisted.is_none() && (text == self.template || text.trim().is_empty()) {
            return; // don't create an entry for an untouched template
        }
        match self.vault.write_entry(self.date, text) {
            Ok(WriteOutcome::Written) => {
                self.outcome.writes += 1;
                self.persisted = Some(text.to_string());
            }
            Ok(WriteOutcome::Unchanged) => self.persisted = Some(text.to_string()),
            Err(e) => self.outcome.errors.push(format!("{e:#}")),
        }
    }
}

/// Read the editing file if it is complete, valid UTF-8.
fn snapshot(path: &Path) -> Option<(String, (SystemTime, u64))> {
    let meta = std::fs::metadata(path).ok()?;
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?; // a partial multi-byte write: wait for the next event
    Some((text, (meta.modified().ok()?, meta.len())))
}

/// Edit one entry in an external editor. `launch` blocks until the editor exits.
pub fn edit_entry(
    vault: &Vault,
    date: NaiveDate,
    scratch: &Scratch,
    launch: impl FnOnce(&Path) -> Result<ExitStatus>,
) -> Result<EditOutcome> {
    let existing = vault.read_entry(date)?;
    let template = new_entry_template(date);
    let initial = existing.clone().unwrap_or_else(|| template.clone());

    let session = scratch.dir().join(random_suffix());
    create_private_dir(&session)?;
    let file = session.join(format!("{}.md", date.format("%Y-%m-%d")));
    std::fs::write(&file, &initial)?;

    let syncer = Mutex::new(Syncer { vault, date, persisted: existing.clone(), template, outcome: EditOutcome::default() });
    let stop = Arc::new(AtomicBool::new(false));

    let launch_result = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<()>();
        // The watcher only signals "something changed"; the loop below debounces.
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                let _ = tx.send(());
            }
        })
        .ok();
        if let Some(w) = watcher.as_mut() {
            if w.watch(&session, RecursiveMode::NonRecursive).is_err() {
                watcher = None;
            }
        }
        let stop2 = stop.clone();
        let file2 = file.clone();
        let syncer_ref = &syncer;
        let initial_sig = snapshot(&file).map(|s| s.1);
        scope.spawn(move || {
            let mut pending: Option<Instant> = None;
            let mut last_sig = initial_sig;
            let mut last_poll = Instant::now();
            while !stop2.load(Ordering::Relaxed) {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(()) => pending = Some(Instant::now() + Duration::from_millis(120)),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {}
                }
                // Polling fallback in case filesystem events are unavailable.
                if last_poll.elapsed() > Duration::from_millis(700) {
                    last_poll = Instant::now();
                    let sig = std::fs::metadata(&file2).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
                    if sig.is_some() && sig != last_sig {
                        pending.get_or_insert_with(Instant::now);
                    }
                }
                if pending.is_some_and(|t| Instant::now() >= t) {
                    pending = None;
                    if let Some((text, sig)) = snapshot(&file2) {
                        last_sig = Some(sig);
                        syncer_ref.lock().unwrap().sync(&text);
                    }
                }
            }
        });
        let r = launch(&file);
        stop.store(true, Ordering::Relaxed);
        drop(watcher);
        r
    });

    // Final synchronisation after the editor has exited (or crashed).
    let mut s = syncer.into_inner().unwrap();
    if let Some((text, _)) = snapshot(&file) {
        s.sync(&text);
    }
    // Best-effort scrub, then remove the session directory.
    if let Ok(meta) = std::fs::metadata(&file) {
        let _ = std::fs::write(&file, vec![0u8; meta.len() as usize]);
    }
    let _ = std::fs::remove_dir_all(&session);

    let mut outcome = s.outcome;
    outcome.exists = s.persisted.is_some();
    match launch_result {
        Ok(status) if !status.success() => outcome.errors.push(format!("editor exited with {status}")),
        Ok(_) => {}
        Err(e) => outcome.errors.push(format!("{e:#}")),
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::KdfParams;
    use crate::storage::Storage;
    use std::os::unix::process::ExitStatusExt;

    fn setup() -> (tempfile::TempDir, Vault, Scratch) {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::create(Storage::new(tmp.path().join("diary")), "pw", KdfParams::TESTING).unwrap();
        let scratch = Scratch::in_directory(&tmp.path().join("scratch")).unwrap();
        (tmp, vault, scratch)
    }

    fn ok() -> Result<ExitStatus> {
        Ok(ExitStatus::from_raw(0))
    }

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn untouched_template_creates_nothing() {
        let (_t, vault, scratch) = setup();
        let out = edit_entry(&vault, d("2026-11-30"), &scratch, |p| {
            assert!(std::fs::read_to_string(p).unwrap().starts_with("# Monday, 30 November 2026"));
            ok()
        })
        .unwrap();
        assert_eq!(out.writes, 0);
        assert!(!out.exists);
        assert!(vault.read_entry(d("2026-11-30")).unwrap().is_none());
        assert!(!vault.storage.entries_dir().join("2026").exists());
    }

    #[test]
    fn saves_are_persisted_while_editing_and_on_exit() {
        let (_t, vault, scratch) = setup();
        let date = d("2024-02-29");
        let out = edit_entry(&vault, date, &scratch, |p| {
            std::fs::write(p, "first save").unwrap();
            // Wait for the watcher to persist the save while the "editor" is open.
            let deadline = Instant::now() + Duration::from_secs(5);
            while vault.read_entry(date).unwrap().as_deref() != Some("first save") {
                assert!(Instant::now() < deadline, "save was not persisted while editing");
                std::thread::sleep(Duration::from_millis(20));
            }
            // Atomic save: write a new file and rename it over the original.
            let tmp = p.with_extension("md.tmp~");
            std::fs::write(&tmp, "second save — final").unwrap();
            std::fs::rename(&tmp, p).unwrap();
            ok()
        })
        .unwrap();
        assert!(out.writes >= 2, "{out:?}");
        assert_eq!(vault.read_entry(date).unwrap().as_deref(), Some("second save — final"));
        assert!(std::fs::read_dir(scratch.dir()).unwrap().next().is_none(), "session cleaned up");
    }

    #[test]
    fn rapid_saves_and_editor_crash() {
        let (_t, vault, scratch) = setup();
        let date = d("2025-12-31");
        vault.write_entry(date, "original").unwrap();
        let out = edit_entry(&vault, date, &scratch, |p| {
            for i in 0..20 {
                std::fs::write(p, format!("draft {i}")).unwrap();
            }
            Ok(ExitStatus::from_raw(9)) // killed by a signal
        })
        .unwrap();
        assert_eq!(vault.read_entry(date).unwrap().as_deref(), Some("draft 19"));
        assert!(!out.errors.is_empty(), "crash reported");
    }

    #[test]
    fn unchanged_existing_entry_is_not_rewritten() {
        let (_t, vault, scratch) = setup();
        let date = d("2023-01-01");
        vault.write_entry(date, "same").unwrap();
        let before = std::fs::read(vault.storage.entry_path(date)).unwrap();
        let out = edit_entry(&vault, date, &scratch, |p| {
            std::fs::write(p, "same").unwrap();
            ok()
        })
        .unwrap();
        assert_eq!(out.writes, 0);
        assert_eq!(std::fs::read(vault.storage.entry_path(date)).unwrap(), before);
    }
}
