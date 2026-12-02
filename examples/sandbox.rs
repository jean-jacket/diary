//! Create an encrypted sandbox diary from a folder of fictional entries.
//!
//!     cargo run --release --example sandbox -- SOURCE TARGET [PASSWORD]
//!
//! Uses the production KDF settings, so it behaves exactly like a real diary.
//! Refuses to touch an existing TARGET.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, bail};
use diary::crypto::KdfParams;
use diary::import::{self, ConflictPolicy};
use diary::session::Session;
use diary::storage::Storage;
use diary::vault::Vault;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [source, target, rest @ ..] = args.as_slice() else {
        bail!("usage: sandbox SOURCE TARGET [PASSWORD]");
    };
    let password = rest.first().map(String::as_str).unwrap_or("sandbox");
    let (source, target) = (PathBuf::from(source), PathBuf::from(target));
    if target.exists() {
        bail!("{} already exists; remove it first", target.display());
    }

    let vault = Vault::create(Storage::new(&target), password, KdfParams::DEFAULT).context("creating vault")?;
    let no = AtomicBool::new(false);
    let plan = import::plan(&vault, &source, &no, |_, _| {})?;
    let summary = import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    println!("imported {} entries ({} files ignored)", summary.changed().len(), plan.invalid.len());

    // Build the search and embedding caches so the first launch is warm.
    let mut session = Session::open(vault)?;
    session.update_embeddings(|_, _| {})?;
    session.close()?;
    println!("created {}", target.display());
    Ok(())
}
