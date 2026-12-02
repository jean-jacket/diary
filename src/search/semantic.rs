//! Embeddings: the embedder abstraction, the encrypted vector cache, brute-force
//! cosine search, related entries and k-means topic clustering.
//!
//! Two embedders exist:
//! * `fastembed` (feature `semantic`): a local ONNX sentence-embedding model,
//!   downloaded only after the user enables it.
//! * `hashing`: a dependency-free hashed bag-of-words embedder. It is used by
//!   the tests (deterministic) and as a lexical fallback so related entries
//!   and topics work before/without a model download.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::{DateFilter, Hit, Passage};
use crate::entry;

/// Chunking strategy identity; bump the version when the algorithm changes.
pub const CHUNKING_VERSION: u32 = 1;
pub const CHUNK_TARGET_TOKENS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// Built-in hashed bag-of-words vectors (no download, lexical).
    Hashing,
    /// fastembed BGE-small-en-v1.5 (local ONNX inference).
    Model,
}

impl Backend {
    pub fn model_id(self) -> &'static str {
        match self {
            Backend::Hashing => "hashing-bow-v1",
            Backend::Model => "fastembed:Xenova/bge-small-en-v1.5",
        }
    }
    pub fn dim(self) -> usize {
        match self {
            Backend::Hashing => 512,
            Backend::Model => 384,
        }
    }
    /// Model token limit; chunks stay comfortably below it.
    pub fn max_tokens(self) -> usize {
        match self {
            Backend::Hashing => usize::MAX,
            Backend::Model => 512,
        }
    }
    pub fn chunk_target(self) -> usize {
        CHUNK_TARGET_TOKENS.min(self.max_tokens() / 2)
    }
    pub fn chunking_id(self) -> String {
        format!("paragraph-v{CHUNKING_VERSION}:{}", self.chunk_target())
    }
    pub fn is_semantic(self) -> bool {
        matches!(self, Backend::Model)
    }
    pub fn available() -> bool {
        cfg!(feature = "semantic")
    }
}

pub trait Embedder: Send {
    fn backend(&self) -> Backend;
    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

pub fn create_embedder(backend: Backend, cache_dir: PathBuf) -> Result<Box<dyn Embedder>> {
    match backend {
        Backend::Hashing => Ok(Box::new(HashEmbedder)),
        Backend::Model => model::create(cache_dir),
    }
}

// ---------------------------------------------------------------------------
// Hashing embedder
// ---------------------------------------------------------------------------

pub struct HashEmbedder;

const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be", "been", "before",
    "being", "but", "by", "can", "could", "did", "do", "does", "doing", "don't", "down", "each", "even", "far", "few",
    "first", "for", "from", "get", "got", "had", "has", "have", "he", "her", "here", "him", "his", "how", "i", "i'm",
    "if", "in", "into", "is", "it", "it's", "its", "just", "last", "like", "made", "make", "maybe", "me", "more",
    "most", "much", "my", "myself", "new", "no", "not", "now", "of", "off", "on", "once", "one", "only", "or",
    "other", "our", "out", "over", "own", "really", "same", "she", "should", "so", "some", "still", "such", "than",
    "that", "the", "their", "them", "then", "there", "these", "they", "thing", "things", "this", "those", "through",
    "time", "to", "today", "too", "two", "under", "until", "up", "us", "very", "was", "way", "we", "well", "went",
    "were", "what", "when", "where", "which", "while", "who", "why", "will", "with", "would", "yet", "you", "your",
    "day", "days", "felt", "feel", "bit", "lot", "again", "back", "around", "three", "four", "five", "next", "every",
];

pub fn is_stopword(w: &str) -> bool {
    STOPWORDS.contains(&w)
}

/// Lowercased content words with a crude suffix-stripping stemmer.
pub fn content_terms(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|w| w.trim_matches('\'').to_lowercase())
        .filter(|w| w.chars().count() >= 3 && !is_stopword(w) && !w.chars().all(|c| c.is_ascii_digit()))
        .map(|w| stem(&w))
        .collect()
}

pub fn stem(w: &str) -> String {
    for suf in ["ingly", "edly", "ing", "ies", "ied", "ed", "es", "ly", "s"] {
        if let Some(base) = w.strip_suffix(suf) {
            if base.chars().count() >= 3 {
                return match suf {
                    "ies" | "ied" => format!("{base}y"),
                    _ => base.to_string(),
                };
            }
        }
    }
    w.to_string()
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl HashEmbedder {
    pub fn embed_one(text: &str) -> Vec<f32> {
        let dim = Backend::Hashing.dim();
        let mut v = vec![0f32; dim];
        let terms = content_terms(text);
        let mut tf: HashMap<&str, f32> = HashMap::new();
        for t in &terms {
            *tf.entry(t.as_str()).or_default() += 1.0;
        }
        for (t, c) in tf {
            let h = fnv1a(t);
            let w = 1.0 + c.ln();
            v[(h % dim as u64) as usize] += if (h >> 63) == 0 { w } else { -w };
        }
        normalize(&mut v);
        v
    }
}

impl Embedder for HashEmbedder {
    fn backend(&self) -> Backend {
        Backend::Hashing
    }
    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| Self::embed_one(t)).collect())
    }
}

// ---------------------------------------------------------------------------
// fastembed (optional)
// ---------------------------------------------------------------------------

#[cfg(feature = "semantic")]
mod model {
    use super::*;
    use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions as InitOptions};

    pub struct FastEmbedder {
        model: TextEmbedding,
    }

    pub fn create(cache_dir: PathBuf) -> Result<Box<dyn Embedder>> {
        std::fs::create_dir_all(&cache_dir)?;
        let opts = InitOptions::new(EmbeddingModel::BGESmallENV15)
            .with_cache_dir(cache_dir)
            .with_max_length(Backend::Model.max_tokens())
            .with_show_download_progress(false);
        let model = TextEmbedding::try_new(opts).map_err(|e| anyhow::anyhow!("loading embedding model: {e}"))?;
        Ok(Box::new(FastEmbedder { model }))
    }

    impl Embedder for FastEmbedder {
        fn backend(&self) -> Backend {
            Backend::Model
        }
        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            let mut out = self.model.embed(texts, Some(16)).map_err(|e| anyhow::anyhow!("embedding failed: {e}"))?;
            for v in &mut out {
                normalize(v);
            }
            Ok(out)
        }
    }
}

#[cfg(not(feature = "semantic"))]
mod model {
    use super::*;
    pub fn create(_cache_dir: PathBuf) -> Result<Box<dyn Embedder>> {
        bail!("this build of diary was compiled without the `semantic` feature")
    }
}

// ---------------------------------------------------------------------------
// Vector maths
// ---------------------------------------------------------------------------

pub fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

// ---------------------------------------------------------------------------
// The vector cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ChunkVec {
    /// Byte range within the entry's indexed text.
    pub start: usize,
    pub end: usize,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryVectors {
    pub fingerprint: String,
    pub chunks: Vec<ChunkVec>,
    /// Normalised mean of the chunk vectors (entry-level vector).
    pub mean: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingIndex {
    pub model_id: String,
    pub dim: usize,
    pub chunking: String,
    pub entries: BTreeMap<NaiveDate, EntryVectors>,
}

#[derive(Serialize, Deserialize)]
struct FileMeta {
    format: u32,
    model_id: String,
    model_version: String,
    dim: usize,
    chunking: String,
    entries: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    date: NaiveDate,
    fingerprint: String,
    chunks: Vec<(usize, usize)>,
}

const EMB_MAGIC: &[u8] = b"DIARY-EMBEDDINGS\n";

impl EmbeddingIndex {
    pub fn new(backend: Backend) -> Self {
        EmbeddingIndex {
            model_id: backend.model_id().to_string(),
            dim: backend.dim(),
            chunking: backend.chunking_id(),
            entries: BTreeMap::new(),
        }
    }

    pub fn is_compatible(&self, backend: Backend) -> bool {
        self.model_id == backend.model_id() && self.dim == backend.dim() && self.chunking == backend.chunking_id()
    }

    pub fn chunk_count(&self) -> usize {
        self.entries.values().map(|e| e.chunks.len()).sum()
    }

    pub fn insert(&mut self, date: NaiveDate, fingerprint: String, chunks: Vec<ChunkVec>) {
        let mut mean = vec![0f32; self.dim];
        for c in &chunks {
            for (m, x) in mean.iter_mut().zip(&c.vector) {
                *m += x;
            }
        }
        normalize(&mut mean);
        self.entries.insert(date, EntryVectors { fingerprint, chunks, mean });
    }

    pub fn remove(&mut self, date: NaiveDate) {
        self.entries.remove(&date);
    }

    /// Dates whose vectors are missing or stale, and dates no longer present.
    pub fn diff(&self, current: &HashMap<NaiveDate, String>) -> (Vec<NaiveDate>, Vec<NaiveDate>) {
        let mut stale: Vec<NaiveDate> = current
            .iter()
            .filter(|(d, fp)| self.entries.get(d).is_none_or(|e| &e.fingerprint != *fp))
            .map(|(d, _)| *d)
            .collect();
        stale.sort_unstable_by(|a, b| b.cmp(a)); // newest first
        let gone = self.entries.keys().filter(|d| !current.contains_key(d)).copied().collect();
        (stale, gone)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let meta = FileMeta {
            format: 1,
            model_id: self.model_id.clone(),
            model_version: "1".into(),
            dim: self.dim,
            chunking: self.chunking.clone(),
            entries: self
                .entries
                .iter()
                .map(|(d, e)| FileEntry {
                    date: *d,
                    fingerprint: e.fingerprint.clone(),
                    chunks: e.chunks.iter().map(|c| (c.start, c.end)).collect(),
                })
                .collect(),
        };
        let json = serde_json::to_vec(&meta)?;
        let mut out = Vec::with_capacity(json.len() + self.chunk_count() * self.dim * 4 + 32);
        out.extend_from_slice(EMB_MAGIC);
        out.extend_from_slice(&(json.len() as u64).to_le_bytes());
        out.extend_from_slice(&json);
        for e in self.entries.values() {
            for c in &e.chunks {
                for x in &c.vector {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
        }
        Ok(out)
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let rest = data.strip_prefix(EMB_MAGIC).context("not an embeddings cache")?;
        if rest.len() < 8 {
            bail!("embeddings cache truncated");
        }
        let jlen = u64::from_le_bytes(rest[..8].try_into().unwrap()) as usize;
        let rest = &rest[8..];
        if jlen > rest.len() {
            bail!("embeddings cache truncated");
        }
        let meta: FileMeta = serde_json::from_slice(&rest[..jlen]).context("embeddings cache metadata")?;
        if meta.format != 1 || meta.dim == 0 || meta.dim > 8192 {
            bail!("unsupported embeddings cache");
        }
        let mut floats = rest[jlen..].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b));
        let total: usize = meta.entries.iter().map(|e| e.chunks.len()).sum();
        if rest.len() - jlen != total * meta.dim * 4 {
            bail!("embeddings cache size mismatch");
        }
        let mut idx = EmbeddingIndex { model_id: meta.model_id, dim: meta.dim, chunking: meta.chunking, entries: BTreeMap::new() };
        for fe in meta.entries {
            let chunks = fe
                .chunks
                .iter()
                .map(|&(start, end)| ChunkVec { start, end, vector: floats.by_ref().take(idx.dim).collect() })
                .collect();
            idx.insert(fe.date, fe.fingerprint, chunks);
        }
        Ok(idx)
    }

    /// Brute-force cosine search over all chunks, aggregated per entry.
    /// Returns (date, best score, chunk indices sorted by score).
    pub fn search(&self, query: &[f32], filter: &DateFilter, limit: usize) -> Vec<(NaiveDate, f32, Vec<usize>)> {
        let mut per_entry: Vec<(NaiveDate, f32, Vec<usize>)> = Vec::new();
        for (date, e) in &self.entries {
            if !filter.contains(*date) || e.chunks.is_empty() {
                continue;
            }
            let mut scored: Vec<(usize, f32)> = e.chunks.iter().enumerate().map(|(i, c)| (i, dot(query, &c.vector))).collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            let best = scored[0].1;
            // Small bonus when several passages match well.
            let bonus = scored.iter().skip(1).take(2).filter(|(_, s)| *s > best - 0.05).count() as f32 * 0.01;
            per_entry.push((*date, best + bonus, scored.into_iter().map(|(i, _)| i).collect()));
        }
        per_entry.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        per_entry.truncate(limit);
        per_entry
    }

    /// Entries most similar to `date` (excluding itself).
    pub fn related(&self, date: NaiveDate, limit: usize) -> Vec<(NaiveDate, f32)> {
        let Some(me) = self.entries.get(&date) else { return vec![] };
        if me.chunks.is_empty() {
            return vec![];
        }
        let mut out: Vec<(NaiveDate, f32)> = self
            .entries
            .iter()
            .filter(|(d, e)| **d != date && !e.chunks.is_empty())
            .map(|(d, e)| (*d, dot(&me.mean, &e.mean)))
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(limit);
        out
    }
}

/// Turn chunk indices into display passages using the entry's indexed text.
pub fn passages_for(index: &EmbeddingIndex, date: NaiveDate, chunk_ids: &[usize], body: &str, n: usize) -> Vec<Passage> {
    let Some(e) = index.entries.get(&date) else { return vec![] };
    chunk_ids
        .iter()
        .take(n)
        .filter_map(|&i| e.chunks.get(i))
        .filter_map(|c| body.get(c.start..c.end))
        .map(|t| Passage { text: entry::truncate(&t.replace('\n', " "), 400), highlights: vec![] })
        .collect()
}

pub fn semantic_hits(
    index: &EmbeddingIndex,
    query: &[f32],
    filter: &DateFilter,
    limit: usize,
    body: impl Fn(NaiveDate) -> Option<String>,
) -> Vec<Hit> {
    index
        .search(query, filter, limit)
        .into_iter()
        .map(|(date, score, chunks)| {
            let passages = body(date).map(|b| passages_for(index, date, &chunks, &b, 2)).unwrap_or_default();
            Hit { date, score, passages }
        })
        .collect()
}

/// Chunk an entry's indexed text and embed it.
pub fn embed_entry(embedder: &mut dyn Embedder, text: &str) -> Result<Vec<ChunkVec>> {
    let chunks = entry::chunk_plain_text(text, embedder.backend().chunk_target());
    if chunks.is_empty() {
        return Ok(vec![]);
    }
    let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
    let vecs = embedder.embed(&texts)?;
    Ok(chunks.into_iter().zip(vecs).map(|(c, vector)| ChunkVec { start: c.start, end: c.end, vector }).collect())
}

// ---------------------------------------------------------------------------
// Topic clustering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Topic {
    pub label: String,
    pub terms: Vec<String>,
    pub dates: Vec<NaiveDate>,
}

/// Spherical k-means with deterministic k-means++ initialisation.
pub fn kmeans(vectors: &[&[f32]], k: usize, iterations: usize, seed: u64) -> Vec<usize> {
    let n = vectors.len();
    if n == 0 || k == 0 {
        return vec![0; n];
    }
    let k = k.min(n);
    let dim = vectors[0].len();
    let mut rng = seed.max(1);
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut centroids: Vec<Vec<f32>> = vec![vectors[(next() * n as f64) as usize % n].to_vec()];
    let mut best_sim: Vec<f32> = vectors.iter().map(|v| dot(v, &centroids[0])).collect();
    while centroids.len() < k {
        let weights: Vec<f64> = best_sim.iter().map(|s| ((1.0 - *s as f64).max(0.0)).powi(2)).collect();
        let total: f64 = weights.iter().sum();
        let pick = if total <= 0.0 {
            (next() * n as f64) as usize % n
        } else {
            let mut target = next() * total;
            let mut idx = n - 1;
            for (i, w) in weights.iter().enumerate() {
                if target < *w {
                    idx = i;
                    break;
                }
                target -= w;
            }
            idx
        };
        let c = vectors[pick].to_vec();
        for (i, v) in vectors.iter().enumerate() {
            best_sim[i] = best_sim[i].max(dot(v, &c));
        }
        centroids.push(c);
    }
    let mut assign = vec![usize::MAX; n];
    for _ in 0..iterations {
        let mut changed = false;
        for (i, v) in vectors.iter().enumerate() {
            let best = centroids
                .iter()
                .enumerate()
                .map(|(j, c)| (j, dot(v, c)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(j, _)| j)
                .unwrap_or(0);
            if assign[i] != best {
                assign[i] = best;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        for (j, c) in centroids.iter_mut().enumerate() {
            let mut sum = vec![0f32; dim];
            let mut count = 0;
            for (i, v) in vectors.iter().enumerate() {
                if assign[i] == j {
                    count += 1;
                    for (s, x) in sum.iter_mut().zip(v.iter()) {
                        *s += x;
                    }
                }
            }
            if count > 0 {
                normalize(&mut sum);
                *c = sum;
            }
        }
    }
    assign
}

/// Cluster entries into topics and label each with its most distinctive terms
/// (class-based TF-IDF over the entries' text).
pub fn cluster_topics(index: &EmbeddingIndex, texts: &HashMap<NaiveDate, String>, k: Option<usize>) -> Vec<Topic> {
    let items: Vec<(NaiveDate, &[f32])> = index
        .entries
        .iter()
        .filter(|(_, e)| !e.chunks.is_empty())
        .map(|(d, e)| (*d, e.mean.as_slice()))
        .collect();
    if items.len() < 4 {
        return vec![];
    }
    let k = k.unwrap_or_else(|| ((items.len() as f64 / 2.0).sqrt() as usize).clamp(3, 14));
    let vecs: Vec<&[f32]> = items.iter().map(|(_, v)| *v).collect();
    let assign = kmeans(&vecs, k, 30, 0x5eed);

    // Document frequencies, overall and per cluster.
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut cdf: Vec<HashMap<String, usize>> = vec![HashMap::new(); k];
    let mut members: Vec<Vec<NaiveDate>> = vec![vec![]; k];
    for ((date, _), &c) in items.iter().zip(&assign) {
        members[c].push(*date);
        let Some(text) = texts.get(date) else { continue };
        let mut uniq: Vec<String> = content_terms(text);
        uniq.sort();
        uniq.dedup();
        for t in uniq {
            *df.entry(t.clone()).or_default() += 1;
            *cdf[c].entry(t).or_default() += 1;
        }
    }
    let n = items.len() as f64;
    let mut topics: Vec<Topic> = members
        .into_iter()
        .enumerate()
        .filter(|(_, m)| !m.is_empty())
        .map(|(c, dates)| {
            let size = dates.len() as f64;
            let mut scored: Vec<(String, f64)> = cdf[c]
                .iter()
                .filter(|(_, cnt)| **cnt >= 2 || size < 4.0)
                .map(|(t, cnt)| {
                    let idf = (n / df[t] as f64).ln();
                    (t.clone(), (*cnt as f64 / size) * idf)
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let terms: Vec<String> = scored.into_iter().take(4).map(|(t, _)| t).collect();
            let label = if terms.is_empty() { "misc".to_string() } else { terms[..terms.len().min(3)].join(" · ") };
            Topic { label, terms, dates }
        })
        .collect();
    topics.sort_by(|a, b| b.dates.len().cmp(&a.dates.len()));
    topics
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn build(texts: &[(&str, &str)]) -> EmbeddingIndex {
        let mut idx = EmbeddingIndex::new(Backend::Hashing);
        let mut emb = HashEmbedder;
        for (date, text) in texts {
            let chunks = embed_entry(&mut emb, text).unwrap();
            idx.insert(d(date), format!("fp-{date}"), chunks);
        }
        idx
    }

    const CORPUS: &[(&str, &str)] = &[
        ("2020-01-01", "Sourdough starter bubbling, baked a loaf of bread with a crisp crust."),
        ("2021-03-04", "Baked rye bread; the sourdough loaf rose beautifully in the oven."),
        ("2022-05-06", "Long run along the canal, knee pain after ten kilometres of running."),
        ("2023-07-08", "Interval running at the track; my knee hurt during the last kilometres."),
        ("2024-02-29", "The dog chased gulls on the beach and rolled in seaweed."),
        ("2025-01-01", "Walked the dog through the woods; she chased squirrels and gulls."),
    ];

    #[test]
    fn deterministic_vectors_and_search() {
        let a = HashEmbedder::embed_one("bread loaf");
        let b = HashEmbedder::embed_one("bread loaf");
        assert_eq!(a, b);
        assert!((dot(&a, &a) - 1.0).abs() < 1e-5);
        let idx = build(CORPUS);
        let q = HashEmbedder::embed_one("baking bread");
        let res = idx.search(&q, &DateFilter::default(), 2);
        let dates: Vec<_> = res.iter().map(|r| r.0.to_string()).collect();
        assert!(dates.contains(&"2020-01-01".to_string()) && dates.contains(&"2021-03-04".to_string()), "{dates:?}");
        let f = DateFilter { from: Some(d("2021-01-01")), to: None };
        assert!(idx.search(&q, &f, 10).iter().all(|r| r.0 >= d("2021-01-01")));
    }

    #[test]
    fn related_excludes_self() {
        let idx = build(CORPUS);
        let rel = idx.related(d("2022-05-06"), 3);
        assert!(rel.iter().all(|(date, _)| *date != d("2022-05-06")));
        assert_eq!(rel[0].0, d("2023-07-08"));
    }

    #[test]
    fn cache_round_trip_and_invalidation() {
        let idx = build(CORPUS);
        let bytes = idx.to_bytes().unwrap();
        let back = EmbeddingIndex::from_bytes(&bytes).unwrap();
        assert_eq!(back, idx);
        assert!(back.is_compatible(Backend::Hashing));
        assert!(!back.is_compatible(Backend::Model));
        assert!(EmbeddingIndex::from_bytes(&bytes[..bytes.len() - 3]).is_err());
        let mut current: HashMap<NaiveDate, String> = CORPUS.iter().map(|(dt, _)| (d(dt), format!("fp-{dt}"))).collect();
        current.insert(d("2020-01-01"), "changed".into());
        current.remove(&d("2025-01-01"));
        current.insert(d("2026-01-01"), "new".into());
        let (stale, gone) = idx.diff(&current);
        assert_eq!(stale, vec![d("2026-01-01"), d("2020-01-01")]);
        assert_eq!(gone, vec![d("2025-01-01")]);
    }

    #[test]
    fn topics_group_similar_entries() {
        let idx = build(CORPUS);
        let texts: HashMap<NaiveDate, String> = CORPUS.iter().map(|(dt, t)| (d(dt), t.to_string())).collect();
        let topics = cluster_topics(&idx, &texts, Some(3));
        assert_eq!(topics.len(), 3);
        for t in &topics {
            assert_eq!(t.dates.len(), 2, "{topics:?}");
        }
        assert!(topics.iter().any(|t| t.terms.iter().any(|x| x.starts_with("sourdough") || x.starts_with("bread"))));
    }
}
