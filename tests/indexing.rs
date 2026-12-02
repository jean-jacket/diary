mod common;

use std::fs;

use common::*;
use diary::search::semantic::{Backend, EmbeddingIndex};
use diary::search::{SortOrder, parse_query};
use diary::session::Session;
use diary::storage::{EMBEDDINGS_CACHE, SEARCH_CACHE, Storage};
use diary::vault::Vault;

fn open(dir: &std::path::Path) -> Session {
    Session::open(Vault::unlock(Storage::new(dir), PASSWORD).unwrap()).unwrap()
}

fn count(s: &Session, q: &str) -> usize {
    s.fulltext(&parse_query(q), SortOrder::Relevance, 1000).unwrap().0
}

#[test]
fn cold_start_builds_index_and_caches_persist() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    let n = sample_vault(&dir).discover().unwrap().entries.len();

    let mut s = open(&dir);
    assert_eq!(s.metas.len(), n);
    assert!(count(&s, "sourdough") > 10, "recurring themes are searchable");
    assert!(count(&s, "\"half marathon\"") > 0);
    s.update_embeddings(|_, _| {}).unwrap();
    assert_eq!(s.embeddings.entries.len(), s.metas.values().filter(|m| m.error.is_none()).count());
    s.close().unwrap();
    assert!(dir.join("cache").join(SEARCH_CACHE).exists());
    assert!(dir.join("cache").join(EMBEDDINGS_CACHE).exists());

    // Warm start: nothing to re-index.
    let mut s = open(&dir);
    let r = s.sync_index().unwrap();
    assert_eq!((r.added, r.updated, r.removed), (0, 0, 0));
}

#[test]
fn incremental_updates_after_external_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    sample_vault(&dir);
    let s = open(&dir);
    s.close().unwrap();

    // Simulate a crash after writing entries but before the index was updated:
    // modify, add and delete entries without a session.
    let v = Vault::unlock(Storage::new(&dir), PASSWORD).unwrap();
    v.write_entry(d("2024-02-29"), "Completely rewritten: kayaking on the fjord.").unwrap();
    v.write_entry(d("2026-01-01"), "A brand new entry about zeppelins.").unwrap();
    v.storage.remove_entry(d("2023-01-01")).unwrap();
    drop(v);

    let mut s = open(&dir);
    assert_eq!(count(&s, "fjord"), 1);
    assert_eq!(count(&s, "zeppelins"), 1);
    assert!(!s.metas.contains_key(&d("2023-01-01")));
    let r = s.sync_index().unwrap();
    assert_eq!((r.added, r.updated, r.removed), (0, 0, 0), "already reconciled at open");

    // Embeddings follow the changes (stale vectors replaced, removed dropped).
    s.update_embeddings(|_, _| {}).unwrap();
    assert!(s.embeddings.entries.contains_key(&d("2026-01-01")));
    assert!(!s.embeddings.entries.contains_key(&d("2023-01-01")));
    let fp = &s.metas[&d("2024-02-29")].fingerprint;
    assert_eq!(&s.embeddings.entries[&d("2024-02-29")].fingerprint, fp);
}

#[test]
fn deleting_or_corrupting_caches_is_harmless() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    sample_vault(&dir);
    let s = open(&dir);
    let expected = count(&s, "garden*");
    s.close().unwrap();

    fs::remove_dir_all(dir.join("cache")).unwrap();
    let s = open(&dir);
    assert_eq!(count(&s, "garden*"), expected, "rebuilt from entries");
    s.close().unwrap();

    fs::write(dir.join("cache").join(SEARCH_CACHE), b"DIARY ENCRYPTED FILE v1\ngarbage").unwrap();
    let mut s = open(&dir);
    assert_eq!(count(&s, "garden*"), expected);
    assert!(s.notices.iter().any(|n| n.contains("rebuilt")), "{:?}", s.notices);
    s.persist().unwrap();
}

#[test]
fn undecryptable_entries_are_reported_not_destroyed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    let v = sample_vault(&dir);
    let p = v.storage.entry_path(d("2024-02-29"));
    let mut bytes = fs::read(&p).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x55;
    fs::write(&p, &bytes).unwrap();
    drop(v);

    let s = open(&dir);
    let m = &s.metas[&d("2024-02-29")];
    assert!(m.error.is_some());
    assert!(s.notices.iter().any(|n| n.contains("could not be decrypted")));
    s.close().unwrap();
    assert_eq!(fs::read(&p).unwrap(), bytes, "never rewritten");
}

#[test]
fn semantic_hybrid_and_related_with_deterministic_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    sample_vault(&dir);
    let mut s = open(&dir);
    s.update_embeddings(|_, _| {}).unwrap();
    assert!(!s.backend().is_semantic(), "tests never load the neural model");

    let q = diary::search::semantic::HashEmbedder::embed_one("sourdough starter loaf");
    let hits = s.semantic(&q, &Default::default(), SortOrder::Relevance, 10);
    assert!(!hits.is_empty());
    let top = s.read_entry(hits[0].date).unwrap().unwrap().to_lowercase();
    assert!(top.contains("sourdough") || top.contains("loaf"), "{top}");
    assert!(!hits[0].passages.is_empty(), "chunk passages are returned");

    let (n, fused) = s.hybrid(&parse_query("sourdough"), &q, SortOrder::Relevance, 20).unwrap();
    assert!(n > 0 && fused.len() <= 20);

    let date = hits[0].date;
    let related = s.related(date, 10);
    assert_eq!(related.len(), 10);
    assert!(related.iter().all(|(d, _)| *d != date));

    let topics = s.topics();
    assert!(topics.len() >= 3);
    let total: usize = topics.iter().map(|t| t.dates.len()).sum();
    assert_eq!(total, s.embeddings.entries.values().filter(|e| !e.chunks.is_empty()).count());
}

#[test]
fn incompatible_embedding_cache_is_rebuilt() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    sample_vault(&dir);
    let mut s = open(&dir);
    // Pretend the cache came from a different model / chunking strategy.
    let mut other = EmbeddingIndex::new(Backend::Hashing);
    other.chunking = "paragraph-v0:999".into();
    other.insert(d("2024-02-29"), "stale".into(), vec![]);
    s.embeddings = other;
    s.mark_dirty();
    s.persist().unwrap();
    drop(s);
    let mut s = open(&dir);
    assert!(s.embeddings.is_compatible(Backend::Hashing));
    s.update_embeddings(|_, _| {}).unwrap();
    assert_eq!(s.embeddings.entries.len(), s.metas.len());
}

/// Real local inference. Downloads the model, so it only runs when asked:
/// `cargo test --test indexing -- --ignored model_inference`.
#[test]
#[ignore]
fn model_inference() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diary");
    let v = new_vault(&dir);
    v.write_entry(d("2024-01-01"), "My dog chased seagulls along the beach all morning.").unwrap();
    v.write_entry(d("2024-01-02"), "Spent the day debugging a race condition in the message queue.").unwrap();
    v.write_entry(d("2024-01-03"), "Baked bread with a new sourdough starter.").unwrap();
    drop(v);
    let mut s = open(&dir);
    s.set_semantic_model(true).unwrap();
    s.update_embeddings(|_, _| {}).unwrap();
    let vector = s.embed_query("puppy playing by the sea").unwrap();
    let hits = s.semantic(&vector, &Default::default(), SortOrder::Relevance, 3);
    assert_eq!(hits[0].date, d("2024-01-01"));
}
