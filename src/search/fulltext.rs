//! The derived search cache: an in-memory SQLite database with FTS5.
//!
//! It also stores per-entry metadata (fingerprint, word count, preview) so
//! that listings and insights can be drawn without decrypting every entry on
//! every command. It is serialised, encrypted with the
//! ordinary container format and written to `cache/search.db.enc`.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use chrono::{Datelike, NaiveDate};
use rusqlite::{Connection, MAIN_DB, OptionalExtension, params};
use zeroize::Zeroizing;

use super::{DateFilter, Hit, SortOrder};
use crate::entry;

/// Bump when the schema or the indexed text changes; old caches are rebuilt.
pub const SCHEMA_VERSION: &str = "4";
const HL_START: &str = "\u{1}";
const HL_END: &str = "\u{2}";

/// Per-entry metadata kept in the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMeta {
    pub date: NaiveDate,
    pub fingerprint: String,
    pub words: u32,
    pub nonempty: bool,
    pub preview: String,
    /// Set when the canonical file could not be decrypted or parsed.
    pub error: Option<String>,
}

pub struct SearchIndex {
    conn: Connection,
}

pub fn day_key(date: NaiveDate) -> i64 {
    date.num_days_from_ce() as i64
}

pub fn from_day_key(k: i64) -> NaiveDate {
    NaiveDate::from_num_days_from_ce_opt(k as i32).unwrap_or_default()
}

impl SearchIndex {
    pub fn new_empty() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE entries(
                 day INTEGER PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 words INTEGER NOT NULL,
                 nonempty INTEGER NOT NULL,
                 preview TEXT NOT NULL,
                 error TEXT
             );
             CREATE VIRTUAL TABLE fts USING fts5(body, tokenize = 'porter unicode61 remove_diacritics 2');",
        )?;
        conn.execute("INSERT INTO meta(key, value) VALUES ('schema', ?1)", [SCHEMA_VERSION])?;
        Ok(SearchIndex { conn })
    }

    /// Load a serialised database. Fails if it is not a compatible cache.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        conn.deserialize_read_exact(MAIN_DB, bytes, bytes.len(), false).context("deserialising search cache")?;
        let v: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0))
            .optional()
            .context("search cache has no schema information")?;
        if v.as_deref() != Some(SCHEMA_VERSION) {
            bail!("search cache schema {:?} is incompatible (expected {SCHEMA_VERSION})", v);
        }
        conn.query_row("SELECT count(*) FROM fts", [], |r| r.get::<_, i64>(0)).context("search cache is damaged")?;
        Ok(SearchIndex { conn })
    }

    pub fn to_bytes(&mut self) -> Result<Zeroizing<Vec<u8>>> {
        let data = self.conn.serialize(MAIN_DB)?;
        Ok(Zeroizing::new(data.to_vec()))
    }

    pub fn begin(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        Ok(())
    }
    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn fingerprints(&self) -> Result<HashMap<NaiveDate, String>> {
        let mut st = self.conn.prepare_cached("SELECT day, fingerprint FROM entries")?;
        let rows = st.query_map([], |r| Ok((from_day_key(r.get(0)?), r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Index (or re-index) an entry's full Markdown text.
    pub fn upsert(&self, date: NaiveDate, fingerprint: &str, text: &str) -> Result<EntryMeta> {
        let meta = EntryMeta {
            date,
            fingerprint: fingerprint.to_string(),
            words: entry::word_count(text) as u32,
            nonempty: entry::is_nonempty(text),
            preview: entry::preview(text, 160),
            error: None,
        };
        let k = day_key(date);
        self.conn.execute(
            "INSERT OR REPLACE INTO entries(day, fingerprint, words, nonempty, preview, error)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![k, meta.fingerprint, meta.words, meta.nonempty, meta.preview],
        )?;
        self.conn.execute("DELETE FROM fts WHERE rowid = ?1", [k])?;
        self.conn.execute("INSERT INTO fts(rowid, body) VALUES (?1, ?2)", params![k, entry::index_text(text)])?;
        Ok(meta)
    }

    /// Record an entry that exists on disk but could not be read.
    pub fn mark_error(&self, date: NaiveDate, fingerprint: &str, error: &str) -> Result<()> {
        let k = day_key(date);
        self.conn.execute(
            "INSERT OR REPLACE INTO entries(day, fingerprint, words, nonempty, preview, error)
             VALUES (?1, ?2, 0, 0, '', ?3)",
            params![k, fingerprint, error],
        )?;
        self.conn.execute("DELETE FROM fts WHERE rowid = ?1", [k])?;
        Ok(())
    }

    pub fn remove(&self, date: NaiveDate) -> Result<()> {
        let k = day_key(date);
        self.conn.execute("DELETE FROM entries WHERE day = ?1", [k])?;
        self.conn.execute("DELETE FROM fts WHERE rowid = ?1", [k])?;
        Ok(())
    }

    pub fn all_meta(&self) -> Result<Vec<EntryMeta>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT day, fingerprint, words, nonempty, preview, error FROM entries ORDER BY day")?;
        let rows = st.query_map([], |r| {
            Ok(EntryMeta {
                date: from_day_key(r.get(0)?),
                fingerprint: r.get(1)?,
                words: r.get(2)?,
                nonempty: r.get(3)?,
                preview: r.get(4)?,
                error: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Indexed plain text of an entry.
    pub fn body(&self, date: NaiveDate) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT body FROM fts WHERE rowid = ?1", [day_key(date)], |r| r.get(0))
            .optional()?)
    }

    /// Visit every indexed body (used by regex search and topic labelling).
    pub fn for_each_body(&self, filter: &DateFilter, mut f: impl FnMut(NaiveDate, &str)) -> Result<()> {
        let (lo, hi) = filter.day_range();
        let mut st = self.conn.prepare_cached("SELECT rowid, body FROM fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid")?;
        let mut rows = st.query(params![lo, hi])?;
        while let Some(r) = rows.next()? {
            let body: String = r.get(1)?;
            f(from_day_key(r.get(0)?), &body);
        }
        Ok(())
    }

    pub fn len(&self) -> Result<usize> {
        Ok(self.conn.query_row("SELECT count(*) FROM entries", [], |r| r.get::<_, i64>(0))? as usize)
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Full-text search. Natural-language input is converted into a safe FTS5
    /// query; advanced FTS5 syntax is honoured when it parses.
    pub fn search(&self, input: &str, filter: &DateFilter, sort: SortOrder, limit: usize) -> Result<(usize, Vec<Hit>), QueryError> {
        let candidates = match_candidates(input);
        if candidates.is_empty() {
            return Ok((0, Vec::new()));
        }
        let mut last_err = None;
        for q in candidates {
            match self.run_match(&q, filter, sort, limit) {
                Ok(r) => return Ok(r),
                Err(e) => last_err = Some(e),
            }
        }
        Err(QueryError(last_err.map(|e| friendly_fts_error(&e.to_string())).unwrap_or_default()))
    }

    fn run_match(&self, q: &str, filter: &DateFilter, sort: SortOrder, limit: usize) -> rusqlite::Result<(usize, Vec<Hit>)> {
        let (lo, hi) = filter.day_range();
        let total: i64 = self.conn.query_row(
            "SELECT count(*) FROM fts WHERE fts MATCH ?1 AND rowid BETWEEN ?2 AND ?3",
            params![q, lo, hi],
            |r| r.get(0),
        )?;
        let order = match sort {
            SortOrder::Relevance => "score",
            SortOrder::Newest => "fts.rowid DESC",
            SortOrder::Oldest => "fts.rowid ASC",
        };
        let sql = format!(
            "SELECT fts.rowid, bm25(fts) AS score, snippet(fts, 0, ?4, ?5, '…', 18)
             FROM fts WHERE fts MATCH ?1 AND fts.rowid BETWEEN ?2 AND ?3
             ORDER BY {order} LIMIT ?6"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        let rows = st.query_map(params![q, lo, hi, HL_START, HL_END, limit as i64], |r| {
            let score: f64 = r.get(1)?;
            Ok(Hit {
                date: from_day_key(r.get(0)?),
                score: -score as f32,
                passages: vec![parse_highlights(&r.get::<_, String>(2)?)],
            })
        })?;
        Ok((total as usize, rows.collect::<Result<_, _>>()?))
    }
}

/// A user-facing query problem (never a raw SQLite message).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueryError(pub String);

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn friendly_fts_error(raw: &str) -> String {
    if raw.contains("syntax error") || raw.contains("unterminated") || raw.contains("fts5") {
        "Couldn't understand that query — try plain words, \"a phrase\", prefix*, AND/OR/NOT".into()
    } else {
        "Search failed for this query".into()
    }
}

/// Words in natural-language input (letters, digits, inner apostrophes).
pub fn query_terms(input: &str) -> Vec<String> {
    input
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’'))
        .map(|w| w.trim_matches(|c| c == '\'' || c == '’'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Queries to try, most specific first.
pub fn match_candidates(input: &str) -> Vec<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let advanced = trimmed.contains('"')
        || trimmed.contains('*')
        || trimmed.contains('(')
        || trimmed.contains('^')
        || [" AND ", " OR ", " NOT ", "NEAR("].iter().any(|op| trimmed.contains(op));
    if advanced {
        out.push(trimmed.to_string());
    }
    let terms = query_terms(trimmed);
    if !terms.is_empty() {
        let typing = !input.ends_with(char::is_whitespace);
        let n = terms.len();
        let q = terms
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let quoted = format!("\"{}\"", t.replace('"', ""));
                if i == n - 1 && typing { format!("{quoted}*") } else { quoted }
            })
            .collect::<Vec<_>>()
            .join(" ");
        out.push(q);
    }
    out
}

/// Turn `before\x01match\x02after` into (text, highlighted ranges).
pub fn parse_highlights(s: &str) -> super::Passage {
    let mut text = String::with_capacity(s.len());
    let mut ranges = Vec::new();
    let mut start = None;
    for ch in s.chars() {
        match ch {
            '\u{1}' => start = Some(text.len()),
            '\u{2}' => {
                if let Some(st) = start.take() {
                    ranges.push((st, text.len()));
                }
            }
            '\n' | '\r' | '\t' => {
                if !text.ends_with(' ') {
                    text.push(' ')
                }
            }
            c => text.push(c),
        }
    }
    super::Passage { text, highlights: ranges }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn sample() -> SearchIndex {
        let idx = SearchIndex::new_empty().unwrap();
        idx.upsert(d("2023-01-05"), "f1", "# Running\n\nRan along the canal; my knees hurt.").unwrap();
        idx.upsert(d("2024-02-29"), "f2", "Baked a sourdough loaf. The starter was lively.").unwrap();
        idx.upsert(d("2025-06-14"), "f3", "---\nmood: wistful\n---\n\nThe sourdough starter died. Running instead.").unwrap();
        idx.upsert(d("2025-06-15"), "f4", "Café visit, naïve questions about the façade.").unwrap();
        idx
    }

    fn dates(hits: &[Hit]) -> Vec<String> {
        hits.iter().map(|h| h.date.to_string()).collect()
    }

    #[test]
    fn stemming_phrase_prefix_boolean() {
        let idx = sample();
        let all = DateFilter::default();
        let (n, hits) = idx.search("run", &all, SortOrder::Oldest, 10).unwrap();
        assert_eq!(n, 2, "porter stemming matches 'Ran'? no, but 'Running' -> run");
        assert_eq!(dates(&hits), ["2023-01-05", "2025-06-14"]);
        let (n, _) = idx.search("\"sourdough starter\"", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 1);
        let (n, _) = idx.search("sourd", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 2, "live prefix matching");
        let (n, _) = idx.search("sourdough NOT died", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 1);
        let (n, _) = idx.search("canal OR loaf", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 2);
        let (n, _) = idx.search("cafe naive", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 1, "diacritics are folded");
        let (n, _) = idx.search("wistful", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 1, "front matter is searchable");
    }

    #[test]
    fn invalid_queries_are_graceful() {
        let idx = sample();
        let all = DateFilter::default();
        for q in ["\"unterminated", "AND", "(((", "NEAR(", "*", "a OR", "\"\"", "^", "-", "'"] {
            match idx.search(q, &all, SortOrder::Relevance, 10) {
                Ok(_) => {}
                Err(QueryError(msg)) => assert!(!msg.to_lowercase().contains("sqlite"), "{q}: {msg}"),
            }
        }
        // Unterminated quote falls back to natural search.
        let (n, _) = idx.search("\"sourdough", &all, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn date_filter_and_snippets() {
        let idx = sample();
        let f = DateFilter { from: Some(d("2025-01-01")), to: None };
        let (n, hits) = idx.search("sourdough", &f, SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 1);
        let p = &hits[0].passages[0];
        assert!(!p.highlights.is_empty());
        let (s, e) = p.highlights[0];
        assert_eq!(p.text[s..e].to_lowercase(), "sourdough");
    }

    #[test]
    fn serialise_round_trip_and_incremental_updates() {
        let mut idx = sample();
        let bytes = idx.to_bytes().unwrap();
        let idx2 = SearchIndex::from_bytes(&bytes).unwrap();
        assert_eq!(idx2.len().unwrap(), 4);
        assert_eq!(idx2.fingerprints().unwrap()[&d("2024-02-29")], "f2");
        idx2.upsert(d("2024-02-29"), "f2b", "Now about kayaking.").unwrap();
        idx2.remove(d("2023-01-05")).unwrap();
        let all = DateFilter::default();
        assert_eq!(idx2.search("sourdough", &all, SortOrder::Relevance, 10).unwrap().0, 1);
        assert_eq!(idx2.search("kayaking", &all, SortOrder::Relevance, 10).unwrap().0, 1);
        assert_eq!(idx2.search("canal", &all, SortOrder::Relevance, 10).unwrap().0, 0);
        let meta = idx2.all_meta().unwrap();
        assert_eq!(meta.len(), 3);
        assert!(SearchIndex::from_bytes(b"garbage").is_err());
    }
}
