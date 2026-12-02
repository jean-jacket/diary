//! Everything that exists while the diary is unlocked: the vault (keys), the
//! in-memory search index, entry metadata and embeddings. Independent of the
//! command-line front end so it can be tested directly.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chrono::NaiveDate;

use crate::crypto::ContentKind;
use crate::insights::Metas;
use crate::search::semantic::{self, Backend, Embedder, EmbeddingIndex, Topic};
use crate::search::{self, DateFilter, Hit, ParsedQuery, QueryError, SearchIndex, SortOrder, hybrid};
use crate::settings::DiarySettings;
use crate::storage::{EMBEDDINGS_CACHE, SEARCH_CACHE};
use crate::vault::Vault;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub errors: Vec<(NaiveDate, String)>,
}

pub struct Session {
    pub vault: Arc<Vault>,
    pub index: SearchIndex,
    pub metas: Metas,
    pub embeddings: EmbeddingIndex,
    pub settings: DiarySettings,
    pub problems: Vec<(PathBuf, String)>,
    pub notices: Vec<String>,
    embedder: Option<Box<dyn Embedder>>,
    index_dirty: bool,
    embeddings_dirty: bool,
}

impl Session {
    /// Load (or rebuild) caches, reconcile them with the entries on disk and
    /// read per-diary settings.
    pub fn open(vault: Vault) -> Result<Session> {
        let vault = Arc::new(vault);
        let settings = DiarySettings::load(vault.storage.root());
        let mut notices = Vec::new();

        let index = match vault.read_cache(SEARCH_CACHE) {
            Ok(Some(bytes)) => match SearchIndex::from_bytes(&bytes) {
                Ok(i) => i,
                Err(e) => {
                    notices.push(format!("Search cache was incompatible and has been rebuilt ({e:#})"));
                    SearchIndex::new_empty()?
                }
            },
            Ok(None) => SearchIndex::new_empty()?,
            Err(e) => {
                notices.push(format!("Search cache could not be read and has been rebuilt ({e:#})"));
                SearchIndex::new_empty()?
            }
        };
        let backend = Self::backend_for(&settings);
        let embeddings = match vault.read_cache(EMBEDDINGS_CACHE) {
            Ok(Some(bytes)) => match EmbeddingIndex::from_bytes(&bytes) {
                Ok(e) if e.is_compatible(backend) => e,
                Ok(_) => EmbeddingIndex::new(backend), // model or chunking changed
                Err(e) => {
                    notices.push(format!("Embedding cache was damaged and will be rebuilt ({e:#})"));
                    EmbeddingIndex::new(backend)
                }
            },
            _ => EmbeddingIndex::new(backend),
        };

        let mut s = Session {
            vault,
            index,
            metas: Metas::new(),
            embeddings,
            settings,
            problems: vec![],
            notices,
            embedder: None,
            index_dirty: false,
            embeddings_dirty: false,
        };
        let report = s.sync_index()?;
        if !report.errors.is_empty() {
            s.notices.push(format!("{} entries could not be decrypted — run `diary status`", report.errors.len()));
        }
        Ok(s)
    }

    pub fn backend_for(settings: &DiarySettings) -> Backend {
        if settings.semantic_model && Backend::available() { Backend::Model } else { Backend::Hashing }
    }

    pub fn backend(&self) -> Backend {
        Self::backend_for(&self.settings)
    }

    fn model_cache_dir(&self) -> PathBuf {
        self.vault.storage.cache_dir().join("models")
    }

    /// Reconcile the search index with the encrypted files on disk.
    pub fn sync_index(&mut self) -> Result<SyncReport> {
        let (files, problems) = self.vault.scan()?;
        self.problems = problems;
        let cached = self.index.fingerprints()?;
        let mut report = SyncReport::default();
        self.index.begin()?;
        for (date, f) in &files {
            match cached.get(date) {
                Some(fp) if *fp == f.fingerprint => continue,
                Some(_) => report.updated += 1,
                None => report.added += 1,
            }
            self.index_one(*date, &f.fingerprint, &mut report)?;
        }
        for date in cached.keys().filter(|d| !files.contains_key(d)) {
            self.index.remove(*date)?;
            report.removed += 1;
        }
        self.index.commit()?;
        if report != SyncReport::default() {
            self.index_dirty = true;
        }
        self.reload_metas()?;
        Ok(report)
    }

    fn index_one(&mut self, date: NaiveDate, fingerprint: &str, report: &mut SyncReport) -> Result<()> {
        match self.vault.read_entry(date) {
            Ok(Some(text)) => {
                self.index.upsert(date, fingerprint, &text)?;
            }
            Ok(None) => {
                self.index.remove(date)?;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                self.index.mark_error(date, fingerprint, &msg)?;
                report.errors.push((date, msg));
            }
        }
        Ok(())
    }

    /// Re-index specific dates after they were edited or imported.
    pub fn refresh_dates(&mut self, dates: &[NaiveDate]) -> Result<()> {
        if dates.is_empty() {
            return Ok(());
        }
        let (files, _) = self.vault.scan()?;
        let mut report = SyncReport::default();
        self.index.begin()?;
        for date in dates {
            match files.get(date) {
                Some(f) => self.index_one(*date, &f.fingerprint, &mut report)?,
                None => self.index.remove(*date)?,
            }
        }
        self.index.commit()?;
        self.index_dirty = true;
        self.reload_metas()?;
        Ok(())
    }

    fn reload_metas(&mut self) -> Result<()> {
        self.metas = self.index.all_meta()?.into_iter().map(|m| (m.date, m)).collect();
        Ok(())
    }

    /// Bring the embeddings up to date with the index, embedding stale or
    /// missing entries in this thread. Loads the embedder on first use (which,
    /// for the neural model, may download it after the user has consented).
    pub fn update_embeddings(&mut self, mut progress: impl FnMut(usize, usize)) -> Result<()> {
        let current: HashMap<NaiveDate, String> =
            self.metas.values().filter(|m| m.error.is_none()).map(|m| (m.date, m.fingerprint.clone())).collect();
        let (stale, gone) = self.embeddings.diff(&current);
        for d in gone {
            self.embeddings.remove(d);
            self.embeddings_dirty = true;
        }
        if stale.is_empty() {
            return Ok(());
        }
        let backend = self.backend();
        let cache = self.model_cache_dir();
        let embedder = match &mut self.embedder {
            Some(e) => e,
            None => self.embedder.insert(semantic::create_embedder(backend, cache)?),
        };
        for (i, date) in stale.iter().enumerate() {
            progress(i, stale.len());
            let text = self.index.body(*date).ok().flatten().unwrap_or_default();
            let chunks = semantic::embed_entry(embedder.as_mut(), &text)?;
            self.embeddings.insert(*date, current[date].clone(), chunks);
            self.embeddings_dirty = true;
        }
        progress(stale.len(), stale.len());
        Ok(())
    }

    /// Number of entries whose embeddings are missing or stale.
    pub fn stale_embeddings(&self) -> usize {
        let current: HashMap<NaiveDate, String> =
            self.metas.values().filter(|m| m.error.is_none()).map(|m| (m.date, m.fingerprint.clone())).collect();
        self.embeddings.diff(&current).0.len()
    }

    /// Embed a search query with the current backend.
    pub fn embed_query(&mut self, text: &str) -> Result<Vec<f32>> {
        let backend = self.backend();
        let cache = self.model_cache_dir();
        let embedder = match &mut self.embedder {
            Some(e) => e,
            None => self.embedder.insert(semantic::create_embedder(backend, cache)?),
        };
        Ok(embedder.embed(&[text.to_string()])?.pop().unwrap_or_default())
    }

    /// Switch the embedding backend (after the user consented to a download).
    /// Existing vectors are discarded; call `update_embeddings` afterwards.
    pub fn set_semantic_model(&mut self, enabled: bool) -> Result<()> {
        self.settings.semantic_model = enabled;
        self.settings.save(self.vault.storage.root())?;
        self.rebuild_embeddings();
        Ok(())
    }

    pub fn rebuild_embeddings(&mut self) {
        self.embedder = None;
        self.embeddings = EmbeddingIndex::new(self.backend());
        self.embeddings_dirty = true;
    }

    pub fn rebuild_index(&mut self) -> Result<SyncReport> {
        self.index = SearchIndex::new_empty()?;
        let r = self.sync_index()?;
        self.index_dirty = true;
        Ok(r)
    }

    /// Force the caches to be written on the next `persist`.
    pub fn mark_dirty(&mut self) {
        self.index_dirty = true;
        self.embeddings_dirty = true;
    }

    /// Forget pending cache changes (read-only use while another process writes).
    pub fn mark_clean(&mut self) {
        self.index_dirty = false;
        self.embeddings_dirty = false;
    }

    /// Whether the embedder (possibly a neural model) has been loaded yet.
    pub fn embedder_loaded(&self) -> bool {
        self.embedder.is_some()
    }

    pub fn is_dirty(&self) -> bool {
        self.index_dirty || self.embeddings_dirty
    }

    /// Encrypt and write the caches if they changed.
    pub fn persist(&mut self) -> Result<()> {
        if self.index_dirty {
            let bytes = self.index.to_bytes()?;
            self.vault.write_cache(SEARCH_CACHE, ContentKind::Sqlite, &bytes)?;
            self.index_dirty = false;
        }
        if self.embeddings_dirty {
            let bytes = zeroize::Zeroizing::new(self.embeddings.to_bytes()?);
            self.vault.write_cache(EMBEDDINGS_CACHE, ContentKind::Embeddings, &bytes)?;
            self.embeddings_dirty = false;
        }
        Ok(())
    }

    pub fn read_entry(&self, date: NaiveDate) -> Result<Option<String>> {
        self.vault.read_entry(date)
    }

    // ----- search -----

    pub fn fulltext(&self, q: &ParsedQuery, sort: SortOrder, limit: usize) -> Result<(usize, Vec<Hit>), QueryError> {
        self.index.search(&q.text, &q.filter, sort, limit)
    }

    pub fn regex(&self, q: &ParsedQuery, sort: SortOrder, limit: usize) -> Result<(usize, Vec<Hit>), QueryError> {
        search::regex_search(&self.index, q.text.trim(), &q.filter, sort, limit)
    }

    pub fn semantic(&self, vector: &[f32], filter: &DateFilter, sort: SortOrder, limit: usize) -> Vec<Hit> {
        let mut hits =
            semantic::semantic_hits(&self.embeddings, vector, filter, limit, |d| self.index.body(d).ok().flatten());
        sort_hits(&mut hits, sort);
        hits
    }

    pub fn hybrid(&self, q: &ParsedQuery, vector: &[f32], sort: SortOrder, limit: usize) -> Result<(usize, Vec<Hit>), QueryError> {
        let (_, lexical) = self.fulltext(q, SortOrder::Relevance, 100).unwrap_or_default();
        let sem = self.semantic(vector, &q.filter, SortOrder::Relevance, 100);
        let fused = hybrid::reciprocal_rank_fusion(&[&lexical, &sem], sort, limit);
        Ok((fused.len(), fused))
    }

    pub fn related(&self, date: NaiveDate, n: usize) -> Vec<(NaiveDate, f32)> {
        self.embeddings.related(date, n)
    }

    /// Data needed for topic clustering, so it can run on another thread.
    pub fn topic_inputs(&self) -> (EmbeddingIndex, HashMap<NaiveDate, String>) {
        let mut texts = HashMap::new();
        let _ = self.index.for_each_body(&DateFilter::default(), |d, b| {
            texts.insert(d, b.to_string());
        });
        (self.embeddings.clone(), texts)
    }

    pub fn topics(&self) -> Vec<Topic> {
        let (emb, texts) = self.topic_inputs();
        semantic::cluster_topics(&emb, &texts, None)
    }

    /// Persist caches and drop all decrypted state and keys.
    pub fn close(mut self) -> Result<()> {
        let r = self.persist();
        self.embedder = None;
        let Session { vault, index, metas, embeddings, .. } = self;
        drop(index);
        drop(metas);
        drop(embeddings);
        if let Ok(v) = Arc::try_unwrap(vault) {
            v.lock();
        }
        r
    }
}

pub fn sort_hits(hits: &mut [Hit], sort: SortOrder) {
    match sort {
        SortOrder::Relevance => {}
        SortOrder::Newest => hits.sort_by(|a, b| b.date.cmp(&a.date)),
        SortOrder::Oldest => hits.sort_by(|a, b| a.date.cmp(&b.date)),
    }
}
