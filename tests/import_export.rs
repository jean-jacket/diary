mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use diary::export::{self, Layout};
use diary::import::{self, ConflictPolicy, PlanStatus};

fn write(dir: &std::path::Path, name: &str, content: &[u8]) {
    fs::write(dir.join(name), content).unwrap();
}

#[test]
fn globbing_validation_and_unrelated_files() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    fs::create_dir_all(src.join("nested")).unwrap();
    write(&src, "2024-01-01.md", b"# New year\n");
    write(&src, "2024-02-29.md", "Leap day ✓\n".as_bytes());
    write(&src, "2023-02-29.md", b"not a real date");
    write(&src, "2024-13-01.md", b"bad month");
    write(&src, "2024-1-05.md", b"wrong digits");
    write(&src, "unrelated.txt", b"ignore me");
    write(&src, "notes.md", b"ignore me");
    write(&src, "2024-03-03.markdown", b"wrong extension");
    write(&src.join("nested"), "2024-03-04.md", b"nested is not recursed");
    write(&src, "2024-04-04.md", b"\xff\xfe invalid utf8");

    let vault = new_vault(&tmp.path().join("diary"));
    let no = AtomicBool::new(false);
    let plan = import::plan(&vault, &src, &no, |_, _| {}).unwrap();
    let dates: Vec<String> = plan.items.iter().map(|i| i.date.to_string()).collect();
    assert_eq!(dates, ["2024-01-01", "2024-02-29", "2024-04-04"]);
    assert_eq!(plan.invalid.len(), 2, "2023-02-29 and 2024-13-01: {:?}", plan.invalid);
    assert!(matches!(plan.items[2].status, PlanStatus::Unreadable(ref e) if e.contains("UTF-8")));

    let s = import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    assert_eq!(s.imported.len(), 2);
    assert_eq!(s.failed.len(), 1);
    assert!(vault.storage.entry_path(d("2024-02-29")).exists());
    assert!(vault.read_entry(d("2024-03-04")).unwrap().is_none());
    // Sources untouched.
    assert_eq!(fs::read(src.join("2024-01-01.md")).unwrap(), b"# New year\n");
    assert!(src.join("unrelated.txt").exists());
}

#[test]
fn empty_source_directory() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("empty")).unwrap();
    let vault = new_vault(&tmp.path().join("diary"));
    let plan = import::plan(&vault, &tmp.path().join("empty"), &AtomicBool::new(false), |_, _| {}).unwrap();
    assert!(plan.items.is_empty() && plan.invalid.is_empty());
    assert!(import::plan(&vault, &tmp.path().join("missing"), &AtomicBool::new(false), |_, _| {}).is_err());
}

#[test]
fn duplicate_and_conflicting_imports() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    write(&src, "2022-12-31.md", b"old year");
    write(&src, "2023-01-01.md", b"new year");
    let vault = new_vault(&tmp.path().join("diary"));
    let no = AtomicBool::new(false);
    let plan = import::plan(&vault, &src, &no, |_, _| {}).unwrap();
    assert_eq!(import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {}).imported.len(), 2);

    // Same directory again: everything identical, nothing rewritten.
    let before = fs::read(vault.storage.entry_path(d("2023-01-01"))).unwrap();
    let plan = import::plan(&vault, &src, &no, |_, _| {}).unwrap();
    assert_eq!(plan.identical_count(), 2);
    let s = import::run(&vault, &plan, ConflictPolicy::Replace, &no, |_, _| {});
    assert_eq!((s.imported.len(), s.identical), (0, 2));
    assert_eq!(fs::read(vault.storage.entry_path(d("2023-01-01"))).unwrap(), before);

    // A conflicting change is never silently overwritten…
    write(&src, "2023-01-01.md", b"edited elsewhere");
    let plan = import::plan(&vault, &src, &no, |_, _| {}).unwrap();
    assert_eq!(plan.conflict_count(), 1);
    let s = import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    assert_eq!(s.skipped_conflicts, 1);
    assert_eq!(vault.read_entry(d("2023-01-01")).unwrap().as_deref(), Some("new year"));
    // …unless explicitly replaced.
    let s = import::run(&vault, &plan, ConflictPolicy::Replace, &no, |_, _| {});
    assert_eq!(s.replaced, vec![d("2023-01-01")]);
    assert_eq!(vault.read_entry(d("2023-01-01")).unwrap().as_deref(), Some("edited elsewhere"));
}

#[test]
fn interrupted_import_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = new_vault(&tmp.path().join("diary"));
    let src = sample_fixtures();
    let cancel = AtomicBool::new(false);
    let plan = import::plan(&vault, &src, &cancel, |_, _| {}).unwrap();
    let total = plan.items.len();
    assert!(total > 500, "fixtures present");
    // Request cancellation while the 100th file is being processed.
    let s = import::run(&vault, &plan, ConflictPolicy::Skip, &cancel, |done, _| {
        if done == 99 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(s.cancelled);
    assert_eq!(s.imported.len(), 100);
    // Second run imports the rest; first 100 are identical.
    let no = AtomicBool::new(false);
    let plan = import::plan(&vault, &src, &no, |_, _| {}).unwrap();
    assert_eq!(plan.identical_count(), 100);
    let s = import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    assert_eq!(s.imported.len(), total - 100);
    assert_eq!(vault.discover().unwrap().entries.len(), total);
}

#[test]
fn import_export_round_trip_preserves_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = sample_vault(&tmp.path().join("diary"));
    let dates: Vec<_> = vault.discover().unwrap().entries.keys().copied().collect();

    // Hierarchical export.
    let out = tmp.path().join("export");
    let s = export::export_all(&vault, &dates, &out, Layout::Hierarchical, |_, _| {}).unwrap();
    assert_eq!(s.written, dates.len());
    assert!(out.join("2024/02/2024-02-29.md").exists());
    // Never overwrites: a second export skips everything.
    let s = export::export_all(&vault, &dates, &out, Layout::Hierarchical, |_, _| {}).unwrap();
    assert_eq!((s.written, s.skipped_existing.len()), (0, dates.len()));

    // Flat export is directly re-importable into a fresh diary.
    let flat = tmp.path().join("flat");
    export::export_all(&vault, &dates, &flat, Layout::Flat, |_, _| {}).unwrap();
    for entry in fs::read_dir(common::sample_fixtures()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap();
        assert_eq!(fs::read(&p).unwrap(), fs::read(flat.join(name)).unwrap(), "{name:?} changed");
    }
    let v2 = new_vault(&tmp.path().join("diary2"));
    let no = AtomicBool::new(false);
    let plan = import::plan(&v2, &flat, &no, |_, _| {}).unwrap();
    assert_eq!(plan.new_count(), dates.len());

    // Single-entry export refuses to overwrite.
    let one = tmp.path().join("one");
    let p = export::export_one(&vault, d("2024-02-29"), &one).unwrap();
    assert!(p.ends_with("2024-02-29.md"));
    assert!(export::export_one(&vault, d("2024-02-29"), &one).is_err());
}

#[test]
fn multi_year_import_creates_hierarchy() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = sample_vault(&tmp.path().join("diary"));
    let e = vault.storage.entries_dir();
    for y in ["2022", "2023", "2024", "2025"] {
        assert!(e.join(y).is_dir(), "{y}");
    }
    assert!(e.join("2022/12/2022-12-31.enc").exists());
    assert!(e.join("2023/01/2023-01-01.enc").exists());
    assert!(!e.join("2022/01").exists(), "month directories are created lazily");
}

#[test]
fn backup_is_self_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = sample_vault(&tmp.path().join("diary"));
    let (dir, n) = export::backup(&vault.storage, &tmp.path().join("backups")).unwrap();
    assert_eq!(n as usize, vault.discover().unwrap().entries.len());
    assert!(dir.join("FORMAT.md").exists() && dir.join("recover.py").exists());
    let a = fs::read(vault.storage.entry_path(d("2024-02-29"))).unwrap();
    let b = fs::read(dir.join("entries/2024/02/2024-02-29.enc")).unwrap();
    assert_eq!(a, b, "backups contain the encrypted files verbatim");
}
