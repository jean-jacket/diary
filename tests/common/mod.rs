#![allow(dead_code)]
//! Shared helpers for integration tests. Everything runs in temporary
//! directories with fictional fixtures only.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use diary::crypto::KdfParams;
use diary::import::{self, ConflictPolicy};
use diary::storage::Storage;
use diary::vault::Vault;

pub const PASSWORD: &str = "correct horse battery staple ☕";

pub fn sample_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample")
}

pub fn new_vault(dir: &Path) -> Vault {
    Vault::create(Storage::new(dir), PASSWORD, KdfParams::TESTING).unwrap()
}

/// A vault populated from the committed sample fixtures (≈640 entries).
pub fn sample_vault(dir: &Path) -> Vault {
    let v = new_vault(dir);
    let no = AtomicBool::new(false);
    let plan = import::plan(&v, &sample_fixtures(), &no, |_, _| {}).unwrap();
    let s = import::run(&v, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    v
}

pub fn d(s: &str) -> chrono::NaiveDate {
    s.parse().unwrap()
}
