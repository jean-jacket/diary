//! Search: full text (SQLite FTS5), semantic (embeddings), hybrid (RRF) and regex.

pub mod fulltext;
pub mod hybrid;
pub mod semantic;

use chrono::{Datelike, NaiveDate};
use regex::RegexBuilder;

pub use fulltext::{EntryMeta, QueryError, SearchIndex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    #[default]
    FullText,
    Semantic,
    Hybrid,
    Regex,
}

impl SearchMode {
    pub const ALL: [SearchMode; 4] = [SearchMode::FullText, SearchMode::Semantic, SearchMode::Hybrid, SearchMode::Regex];
    pub fn label(self) -> &'static str {
        match self {
            SearchMode::FullText => "Full text",
            SearchMode::Semantic => "Semantic",
            SearchMode::Hybrid => "Hybrid",
            SearchMode::Regex => "Regex",
        }
    }
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|m| *m == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Relevance,
    Newest,
    Oldest,
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Relevance => "relevance",
            SortOrder::Newest => "newest",
            SortOrder::Oldest => "oldest",
        }
    }
    pub fn next(self) -> Self {
        match self {
            SortOrder::Relevance => SortOrder::Newest,
            SortOrder::Newest => SortOrder::Oldest,
            SortOrder::Oldest => SortOrder::Relevance,
        }
    }
}

/// Inclusive date range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DateFilter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
}

impl DateFilter {
    pub fn contains(&self, d: NaiveDate) -> bool {
        self.from.is_none_or(|f| d >= f) && self.to.is_none_or(|t| d <= t)
    }
    pub fn day_range(&self) -> (i64, i64) {
        (
            self.from.map(fulltext::day_key).unwrap_or(i64::MIN),
            self.to.map(fulltext::day_key).unwrap_or(i64::MAX),
        )
    }
    pub fn is_empty(&self) -> bool {
        self.from.is_none() && self.to.is_none()
    }
    pub fn describe(&self) -> String {
        match (self.from, self.to) {
            (None, None) => "all dates".into(),
            (Some(f), None) => format!("from {f}"),
            (None, Some(t)) => format!("until {t}"),
            (Some(f), Some(t)) => format!("{f} → {t}"),
        }
    }
}

/// A highlighted passage of text; ranges are byte offsets into `text`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Passage {
    pub text: String,
    pub highlights: Vec<(usize, usize)>,
}

/// An entry-level search result.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub date: NaiveDate,
    pub score: f32,
    pub passages: Vec<Passage>,
}

/// User input split into search text and inline date filters:
/// `from:2023`, `to:2024-06`, `year:2022`, `after:`/`before:` (inclusive aliases).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedQuery {
    pub text: String,
    pub filter: DateFilter,
}

pub fn parse_query(input: &str) -> ParsedQuery {
    let mut filter = DateFilter::default();
    let mut words = Vec::new();
    for tok in input.split(' ') {
        let lower = tok.to_ascii_lowercase();
        let handled = if let Some(v) = lower.strip_prefix("from:").or_else(|| lower.strip_prefix("after:")) {
            parse_partial_date(v, false).map(|d| filter.from = Some(d)).is_some()
        } else if let Some(v) = lower.strip_prefix("to:").or_else(|| lower.strip_prefix("before:")) {
            parse_partial_date(v, true).map(|d| filter.to = Some(d)).is_some()
        } else if let Some(v) = lower.strip_prefix("year:") {
            match (parse_partial_date(v, false), parse_partial_date(v, true)) {
                (Some(a), Some(b)) => {
                    filter.from = Some(a);
                    filter.to = Some(b);
                    true
                }
                _ => false,
            }
        } else {
            false
        };
        if !handled {
            words.push(tok);
        }
    }
    // Keep a trailing space so prefix matching knows the user finished a word.
    let mut text = words.join(" ");
    if input.ends_with(' ') && !text.ends_with(' ') && !text.is_empty() {
        text.push(' ');
    }
    ParsedQuery { text, filter }
}

/// `2023` / `2023-06` / `2023-06-14`; `end` selects the last day of the period.
pub fn parse_partial_date(s: &str, end: bool) -> Option<NaiveDate> {
    let parts: Vec<&str> = s.split('-').collect();
    let y: i32 = parts.first()?.parse().ok().filter(|_| parts[0].len() == 4)?;
    match parts.len() {
        1 => NaiveDate::from_ymd_opt(y, if end { 12 } else { 1 }, if end { 31 } else { 1 }),
        2 => {
            let m: u32 = parts[1].parse().ok()?;
            let first = NaiveDate::from_ymd_opt(y, m, 1)?;
            if end { Some(last_day_of_month(first)) } else { Some(first) }
        }
        3 => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok(),
        _ => None,
    }
}

pub fn last_day_of_month(d: NaiveDate) -> NaiveDate {
    let (y, m) = if d.month() == 12 { (d.year() + 1, 1) } else { (d.year(), d.month() + 1) };
    NaiveDate::from_ymd_opt(y, m, 1).unwrap().pred_opt().unwrap()
}

/// Regex search over the indexed plain text (an optional fallback mode).
pub fn regex_search(
    index: &SearchIndex,
    pattern: &str,
    filter: &DateFilter,
    sort: SortOrder,
    limit: usize,
) -> Result<(usize, Vec<Hit>), QueryError> {
    if pattern.trim().is_empty() {
        return Ok((0, vec![]));
    }
    let re = RegexBuilder::new(pattern)
        .case_insensitive(!pattern.chars().any(char::is_uppercase))
        .size_limit(1 << 20)
        .build()
        .map_err(|_| QueryError("Invalid regular expression".into()))?;
    let mut hits = Vec::new();
    index
        .for_each_body(filter, |date, body| {
            let mut count = 0;
            let mut first = None;
            for m in re.find_iter(body) {
                if m.start() == m.end() {
                    continue;
                }
                count += 1;
                if first.is_none() {
                    first = Some((m.start(), m.end()));
                }
            }
            if let Some((s, e)) = first {
                hits.push(Hit { date, score: count as f32, passages: vec![context_passage(body, s, e, 80)] });
            }
        })
        .map_err(|_| QueryError("Search failed".into()))?;
    match sort {
        SortOrder::Relevance => hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.date.cmp(&a.date))),
        SortOrder::Newest => hits.sort_by(|a, b| b.date.cmp(&a.date)),
        SortOrder::Oldest => hits.sort_by(|a, b| a.date.cmp(&b.date)),
    }
    let total = hits.len();
    hits.truncate(limit);
    Ok((total, hits))
}

/// A window of `body` around `[s, e)` with that range highlighted.
pub fn context_passage(body: &str, s: usize, e: usize, radius: usize) -> Passage {
    let mut start = s.saturating_sub(radius);
    while !body.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (e + radius).min(body.len());
    while !body.is_char_boundary(end) {
        end += 1;
    }
    let mut text = String::new();
    if start > 0 {
        text.push('…');
    }
    let off = text.len();
    text.push_str(&body[start..end].replace(['\n', '\r', '\t'], " "));
    if end < body.len() {
        text.push('…');
    }
    Passage { text, highlights: vec![(s - start + off, e - start + off)] }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn inline_filters() {
        let q = parse_query("sourdough from:2023 to:2024-02");
        assert_eq!(q.text, "sourdough");
        assert_eq!(q.filter.from, Some(d("2023-01-01")));
        assert_eq!(q.filter.to, Some(d("2024-02-29")));
        let q = parse_query("year:2023 bread ");
        assert_eq!(q.text, "bread ");
        assert_eq!(q.filter.to, Some(d("2023-12-31")));
        let q = parse_query("from:yesterday");
        assert_eq!(q.text, "from:yesterday", "unparseable filters stay as text");
    }

    #[test]
    fn regex_mode() {
        let idx = SearchIndex::new_empty().unwrap();
        idx.upsert(d("2024-01-01"), "a", "Ran 10 km, then 5 km.").unwrap();
        idx.upsert(d("2024-01-02"), "b", "Ran 3 km.").unwrap();
        let (n, hits) = regex_search(&idx, r"\d+ km", &DateFilter::default(), SortOrder::Relevance, 10).unwrap();
        assert_eq!(n, 2);
        assert_eq!(hits[0].date, d("2024-01-01"));
        assert!(regex_search(&idx, "(", &DateFilter::default(), SortOrder::Relevance, 10).is_err());
    }
}
