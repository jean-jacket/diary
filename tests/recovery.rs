//! Cross-language compatibility: the standalone Python script must decrypt
//! files produced by the Rust implementation. Uses `DIARY_TEST_PYTHON`, the
//! project's `.venv`, or `python3`; skipped (with a message) if the
//! `cryptography` package is unavailable.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use diary::crypto::{ContentKind, DerivedKey, KdfParams, KeyId, encrypt};

fn python() -> Option<PathBuf> {
    let candidates = [
        std::env::var_os("DIARY_TEST_PYTHON").map(PathBuf::from),
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join(".venv/bin/python")),
        Some(PathBuf::from("python3")),
    ];
    for c in candidates.into_iter().flatten() {
        let ok = Command::new(&c).args(["-c", "import cryptography, hashlib; hashlib.scrypt"]).output().is_ok_and(|o| o.status.success());
        if ok {
            return Some(c);
        }
    }
    eprintln!("SKIPPED: no Python with the `cryptography` package (set DIARY_TEST_PYTHON or create .venv)");
    None
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/recover.py")
}

fn run(py: &Path, args: &[&std::ffi::OsStr], password: &str) -> std::process::Output {
    Command::new(py).arg("-I").arg(script()).args(args).env("DIARY_PASSWORD", password).output().unwrap()
}

#[test]
fn python_decrypts_single_file_with_default_parameters() {
    let Some(py) = python() else { return };
    let tmp = tempfile::tempdir().unwrap();
    // Production parameters (N = 2^17) to prove the maxmem handling works.
    let id = KeyId::random(KdfParams::DEFAULT).unwrap();
    let key = DerivedKey::derive(PASSWORD, &id.salt, id.params).unwrap();
    let text = "# Ünïcödé ☕ 東京\n\n- list\n\n```rust\nfn main() {}\n```\n";
    let path = tmp.path().join("2024-02-29.enc");
    fs::write(&path, encrypt(&key, id, ContentKind::Markdown, text.as_bytes()).unwrap()).unwrap();

    let out = run(&py, &[path.as_os_str()], PASSWORD);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), text);

    let wrong = run(&py, &[path.as_os_str()], "wrong password");
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("authentication failed"));
}

#[test]
fn python_recovers_whole_diary_preserving_structure() {
    let Some(py) = python() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let diary_dir = tmp.path().join("diary");
    let vault = sample_vault(&diary_dir);
    vault.write_cache("search.db.enc", ContentKind::Sqlite, b"binary\x00cache").unwrap();

    let out_dir = tmp.path().join("recovered");
    let out = run(&py, &[diary_dir.as_os_str(), out_dir.as_os_str(), "--include-cache".as_ref()], PASSWORD);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let mut n = 0;
    for entry in fs::read_dir(sample_fixtures()).unwrap() {
        let src = entry.unwrap().path();
        let name = src.file_name().unwrap().to_str().unwrap().to_string();
        let recovered = out_dir.join(&name[..4]).join(&name[5..7]).join(&name);
        assert_eq!(fs::read(&src).unwrap(), fs::read(&recovered).unwrap(), "{name}");
        n += 1;
    }
    assert!(n > 500);
    assert_eq!(fs::read(out_dir.join("cache/search.db")).unwrap(), b"binary\x00cache");

    // Never overwrites existing output.
    let again = run(&py, &[diary_dir.as_os_str(), out_dir.as_os_str()], PASSWORD);
    assert!(!again.status.success());
}

#[test]
fn python_rejects_tampered_header() {
    let Some(py) = python() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let vault = new_vault(&tmp.path().join("diary"));
    vault.write_entry(d("2025-06-14"), "secret").unwrap();
    let p = vault.storage.entry_path(d("2025-06-14"));
    let data = fs::read(&p).unwrap();
    let tampered = String::from_utf8_lossy(&data).replacen("content-type: text/markdown", "content-type: text/plain!!", 1);
    let mut bytes = tampered.as_bytes().to_vec();
    bytes.truncate(tampered.find("\n\n").unwrap() + 2);
    let hdr_len = String::from_utf8_lossy(&data).find("\n\n").unwrap() + 2;
    bytes.extend_from_slice(&data[hdr_len..]);
    fs::write(&p, bytes).unwrap();
    let out = run(&py, &[p.as_os_str()], PASSWORD);
    assert!(!out.status.success());
}
