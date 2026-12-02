//! Benchmarks against a synthetic fixture directory.
//!
//!     python3 scripts/generate_fixtures.py target/fixtures/large
//!     cargo run --release --example bench -- target/fixtures/large
//!
//! Set DIARY_BENCH_MODEL=1 to include the local neural model (downloads it
//! into the temporary diary's cache on first use).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use diary::crypto::{DerivedKey, KdfParams, KeyId};
use diary::import::{self, ConflictPolicy};
use diary::search::semantic::HashEmbedder;
use diary::search::{SortOrder, parse_query};
use diary::session::Session;
use diary::storage::Storage;
use diary::vault::Vault;

fn ms(d: Duration) -> String {
    format!("{:>9.1} ms", d.as_secs_f64() * 1000.0)
}

fn rss_mb() -> String {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|kb| format!("{:.0} MB", kb / 1024.0))
        .unwrap_or_else(|| "?".into())
}

fn main() -> anyhow::Result<()> {
    let src = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "target/fixtures/large".into()));
    anyhow::ensure!(src.is_dir(), "fixture directory {} not found (see scripts/generate_fixtures.py)", src.display());
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("diary");
    let pw = "benchmark password";
    println!("fixtures: {}", src.display());

    let t = Instant::now();
    let id = KeyId::random(KdfParams::DEFAULT)?;
    let _ = DerivedKey::derive(pw, &id.salt, id.params)?;
    println!("scrypt key derivation (N=2^17, r=8)   {}", ms(t.elapsed()));

    let vault = Vault::create(Storage::new(&dir), pw, KdfParams::DEFAULT)?;
    let no = AtomicBool::new(false);
    let t = Instant::now();
    let plan = import::plan(&vault, &src, &no, |_, _| {})?;
    let plan_t = t.elapsed();
    let t = Instant::now();
    let s = import::run(&vault, &plan, ConflictPolicy::Skip, &no, |_, _| {});
    let n = s.imported.len();
    println!("import: plan {} files                 {}", plan.items.len(), ms(plan_t));
    println!("import: encrypt + write {n} entries   {}  ({:.2} ms/entry)", ms(t.elapsed()), t.elapsed().as_secs_f64() * 1000.0 / n.max(1) as f64);
    drop(vault);

    // Cold start: no caches at all → decrypt and index everything.
    let t = Instant::now();
    let vault = Vault::unlock(Storage::new(&dir), pw)?;
    let unlock_t = t.elapsed();
    let t = Instant::now();
    let mut session = Session::open(vault)?;
    println!("unlock (scan headers + derive key)    {}", ms(unlock_t));
    println!("cold start: build FTS index           {}", ms(t.elapsed()));
    let t = Instant::now();
    session.update_embeddings(|_, _| {})?;
    println!(
        "lexical embeddings ({} chunks)       {}",
        session.embeddings.chunk_count(),
        ms(t.elapsed())
    );
    let t = Instant::now();
    session.persist()?;
    println!("persist encrypted caches              {}", ms(t.elapsed()));
    let sizes: Vec<String> = ["search.db.enc", "embeddings.bin.enc"]
        .iter()
        .map(|f| format!("{f} {:.1} MB", std::fs::metadata(dir.join("cache").join(f)).map(|m| m.len()).unwrap_or(0) as f64 / 1e6))
        .collect();
    println!("cache sizes: {}", sizes.join(", "));
    println!("memory (RSS) after indexing           {:>12}", rss_mb());
    session.close()?;

    // Warm start: caches present, nothing changed.
    let t = Instant::now();
    let vault = Vault::unlock(Storage::new(&dir), pw)?;
    let mut session = Session::open(vault)?;
    println!("warm start (unlock + load caches)     {}", ms(t.elapsed()));

    // Incremental: modify 10 entries outside the session, then sync.
    let dates: Vec<_> = session.metas.keys().copied().rev().take(10).collect();
    for d in &dates {
        let text = session.read_entry(*d)?.unwrap_or_default();
        session.vault.write_entry(*d, &format!("{text}\nedited"))?;
    }
    let t = Instant::now();
    let r = session.sync_index()?;
    println!("incremental sync ({} updated)         {}", r.updated, ms(t.elapsed()));

    for q in ["sourdough", "\"half marathon\"", "garden*", "biscuit beach gulls", "lighthouse NOT deploy", "run from:2020 to:2021"] {
        let pq = parse_query(q);
        let t = Instant::now();
        let iters = 50;
        let mut total = 0;
        for _ in 0..iters {
            total = session.fulltext(&pq, SortOrder::Relevance, 200).map(|r| r.0).unwrap_or(0);
        }
        println!("fts {:<28} {:>5} hits {}", q, total, ms(t.elapsed() / iters));
    }
    let t = Instant::now();
    let pq = parse_query(r"\d+ km");
    let (n, _) = session.regex(&pq, SortOrder::Relevance, 200).unwrap();
    println!("regex \\d+ km                  {n:>5} hits {}", ms(t.elapsed()));

    let qv = HashEmbedder::embed_one("baking bread on a cold morning");
    let t = Instant::now();
    for _ in 0..20 {
        let _ = session.semantic(&qv, &Default::default(), SortOrder::Relevance, 50);
    }
    println!("semantic brute-force cosine (lexical) {}", ms(t.elapsed() / 20));
    let d0 = *session.metas.keys().next_back().unwrap();
    let t = Instant::now();
    let rel = session.related(d0, 10);
    println!("related entries ({} found)            {}", rel.len(), ms(t.elapsed()));
    let t = Instant::now();
    let topics = session.topics();
    println!("topic clustering ({} topics)          {}", topics.len(), ms(t.elapsed()));

    // CLI output rendering (heatmap + entry list formatting).
    {
        let today = *session.metas.keys().next_back().unwrap();
        let t = Instant::now();
        for _ in 0..20 {
            let _ = diary::cli::heatmap(&session.metas, chrono::Datelike::year(&today), today, 120);
        }
        println!("render heatmap                        {}", ms(t.elapsed() / 20));
    }

    if std::env::var_os("DIARY_BENCH_MODEL").is_some() {
        let t = Instant::now();
        session.set_semantic_model(true)?;
        let ok = session.update_embeddings(|_, _| {}).is_ok();
        println!(
            "model embeddings ({} chunks, ok={ok})  {}  ({:.1} chunks/s)",
            session.embeddings.chunk_count(),
            ms(t.elapsed()),
            session.embeddings.chunk_count() as f64 / t.elapsed().as_secs_f64()
        );
        let t = Instant::now();
        let v = session.embed_query("feeling anxious before a big deadline")?;
        println!("model query embedding                 {}", ms(t.elapsed()));
        let t = Instant::now();
        let hits = session.semantic(&v, &Default::default(), SortOrder::Relevance, 10);
        println!("model semantic search                 {}", ms(t.elapsed()));
        for h in hits.iter().take(3) {
            println!("   {} {:.3} {}", h.date, h.score, h.passages.first().map(|p| p.text.chars().take(80).collect::<String>()).unwrap_or_default());
        }
        println!("memory (RSS) with model               {:>12}", rss_mb());
    }
    session.close()?;
    Ok(())
}

