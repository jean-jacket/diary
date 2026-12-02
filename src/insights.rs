//! Journaling statistics: streaks, heatmap geometry and historical summaries.
//! Pure functions over entry metadata so they can be tested in isolation.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::search::EntryMeta;

pub type Metas = BTreeMap<NaiveDate, EntryMeta>;

/// An entry counts as "written" if it has any body text. Unreadable entries
/// are counted too: the file exists, we just can't see inside it.
pub fn counts_as_written(m: &EntryMeta) -> bool {
    m.nonempty || m.error.is_some()
}

pub fn written_dates(metas: &Metas) -> BTreeSet<NaiveDate> {
    metas.values().filter(|m| counts_as_written(m)).map(|m| m.date).collect()
}

/// The current streak: consecutive written days ending today, or ending
/// yesterday if today has not been written yet (the day isn't over).
pub fn current_streak(dates: &BTreeSet<NaiveDate>, today: NaiveDate) -> u32 {
    let mut day = if dates.contains(&today) {
        today
    } else {
        match today.pred_opt() {
            Some(y) if dates.contains(&y) => y,
            _ => return 0,
        }
    };
    let mut n = 0;
    while dates.contains(&day) {
        n += 1;
        day = match day.pred_opt() {
            Some(d) => d,
            None => break,
        };
    }
    n
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Streak {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub len: u32,
}

/// All runs of consecutive written days up to `today` (future dates excluded),
/// longest first.
pub fn streaks(dates: &BTreeSet<NaiveDate>, today: NaiveDate) -> Vec<Streak> {
    let mut out = Vec::new();
    let mut cur: Option<Streak> = None;
    for &d in dates.range(..=today) {
        match &mut cur {
            Some(s) if s.end.succ_opt() == Some(d) => {
                s.end = d;
                s.len += 1;
            }
            _ => {
                if let Some(s) = cur.take() {
                    out.push(s);
                }
                cur = Some(Streak { start: d, end: d, len: 1 });
            }
        }
    }
    out.extend(cur);
    out.sort_by(|a, b| b.len.cmp(&a.len).then(b.end.cmp(&a.end)));
    out
}

pub fn longest_streak(dates: &BTreeSet<NaiveDate>, today: NaiveDate) -> u32 {
    streaks(dates, today).first().map(|s| s.len).unwrap_or(0)
}

/// Heatmap activity level for a word count (0 = no entry).
pub fn intensity(words: u32, exists: bool) -> u8 {
    if !exists {
        return 0;
    }
    match words {
        0..=100 => 1,
        101..=250 => 2,
        251..=500 => 3,
        _ => 4,
    }
}

/// Heatmap geometry: rows are weekdays (Mon = 0), columns are weeks. Column 0
/// is the week (Mon–Sun) that contains 1 January.
pub fn heatmap_cell(date: NaiveDate) -> (usize, usize) {
    let jan1 = NaiveDate::from_ymd_opt(date.year(), 1, 1).unwrap();
    let offset = jan1.weekday().num_days_from_monday() as usize;
    let col = (date.ordinal0() as usize + offset) / 7;
    (col, date.weekday().num_days_from_monday() as usize)
}

/// Number of week columns the year spans (53 or 54).
pub fn heatmap_columns(year: i32) -> usize {
    heatmap_cell(NaiveDate::from_ymd_opt(year, 12, 31).unwrap()).0 + 1
}

/// The date at a heatmap cell, if that cell belongs to `year`.
pub fn heatmap_date(year: i32, col: usize, row: usize) -> Option<NaiveDate> {
    let jan1 = NaiveDate::from_ymd_opt(year, 1, 1)?;
    let offset = jan1.weekday().num_days_from_monday() as i64;
    let ord = (col * 7 + row) as i64 - offset;
    let d = jan1 + Duration::days(ord);
    (d.year() == year).then_some(d)
}

pub fn days_in_year(year: i32) -> u32 {
    if NaiveDate::from_ymd_opt(year, 2, 29).is_some() { 366 } else { 365 }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overview {
    pub total_entries: usize,
    pub total_words: u64,
    pub average_words: u64,
    pub current_streak: u32,
    pub longest_streak: u32,
    pub entries_this_year: usize,
    pub elapsed_days: u32,
    pub written_this_year: usize,
    pub percent_this_year: f64,
}

pub fn overview(metas: &Metas, today: NaiveDate) -> Overview {
    let dates = written_dates(metas);
    let past: Vec<&EntryMeta> = metas.values().filter(|m| m.date <= today && counts_as_written(m)).collect();
    let total_words: u64 = past.iter().map(|m| m.words as u64).sum();
    let jan1 = NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap();
    let written_this_year = dates.range(jan1..=today).count();
    let elapsed = today.ordinal();
    Overview {
        total_entries: past.len(),
        total_words,
        average_words: if past.is_empty() { 0 } else { total_words / past.len() as u64 },
        current_streak: current_streak(&dates, today),
        longest_streak: longest_streak(&dates, today),
        entries_this_year: written_this_year,
        elapsed_days: elapsed,
        written_this_year,
        percent_this_year: written_this_year as f64 * 100.0 / elapsed as f64,
    }
}

/// (entries, words) per month of `year`.
pub fn monthly(metas: &Metas, year: i32) -> [(u32, u64); 12] {
    let mut out = [(0u32, 0u64); 12];
    for m in metas.values().filter(|m| m.date.year() == year && counts_as_written(m)) {
        let i = m.date.month0() as usize;
        out[i].0 += 1;
        out[i].1 += m.words as u64;
    }
    out
}

/// Entries per weekday (Mon..Sun), up to today.
pub fn weekday_counts(metas: &Metas, today: NaiveDate) -> [u32; 7] {
    let mut out = [0u32; 7];
    for m in metas.values().filter(|m| m.date <= today && counts_as_written(m)) {
        out[m.date.weekday().num_days_from_monday() as usize] += 1;
    }
    out
}

pub const WEEKDAYS: [Weekday; 7] = [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun];

/// (year, entries, words), oldest first, up to today.
pub fn yearly(metas: &Metas, today: NaiveDate) -> Vec<(i32, u32, u64)> {
    let mut map: BTreeMap<i32, (u32, u64)> = BTreeMap::new();
    for m in metas.values().filter(|m| m.date <= today && counts_as_written(m)) {
        let e = map.entry(m.date.year()).or_default();
        e.0 += 1;
        e.1 += m.words as u64;
    }
    map.into_iter().map(|(y, (n, w))| (y, n, w)).collect()
}

pub fn longest_entries(metas: &Metas, n: usize) -> Vec<&EntryMeta> {
    let mut v: Vec<&EntryMeta> = metas.values().filter(|m| m.words > 0).collect();
    v.sort_by(|a, b| b.words.cmp(&a.words).then(b.date.cmp(&a.date)));
    v.truncate(n);
    v
}

/// Entries written on this month/day in earlier years, newest first.
pub fn on_this_day(metas: &Metas, today: NaiveDate) -> Vec<&EntryMeta> {
    let mut v: Vec<&EntryMeta> = metas
        .values()
        .filter(|m| m.date.month() == today.month() && m.date.day() == today.day() && m.date.year() < today.year())
        .filter(|m| counts_as_written(m))
        .collect();
    v.reverse();
    v
}

pub fn reading_minutes(words: u32) -> u32 {
    words.div_ceil(200).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn set(ds: &[&str]) -> BTreeSet<NaiveDate> {
        ds.iter().map(|s| d(s)).collect()
    }

    fn meta(date: &str, words: u32) -> EntryMeta {
        EntryMeta {
            date: d(date),
            fingerprint: String::new(),
            words,
            nonempty: words > 0,
            preview: String::new(),
            error: None,
        }
    }

    #[test]
    fn current_streak_grace_period() {
        let today = d("2026-11-30");
        let s = set(&["2026-11-27", "2026-11-28", "2026-11-29"]);
        assert_eq!(current_streak(&s, today), 3, "not broken until today ends");
        let s2 = set(&["2026-11-27", "2026-11-28", "2026-11-29", "2026-11-30"]);
        assert_eq!(current_streak(&s2, today), 4);
        let s3 = set(&["2026-11-27", "2026-11-28"]);
        assert_eq!(current_streak(&s3, today), 0);
        // Future entries don't extend the current streak.
        let s4 = set(&["2026-11-30", "2026-12-01", "2026-12-02"]);
        assert_eq!(current_streak(&s4, today), 1);
        assert_eq!(longest_streak(&s4, today), 1);
    }

    #[test]
    fn streaks_across_year_and_leap_boundaries() {
        let today = d("2026-11-30");
        let s = set(&["2023-12-30", "2023-12-31", "2024-01-01", "2024-02-28", "2024-02-29", "2024-03-01", "2024-03-02"]);
        let st = streaks(&s, today);
        assert_eq!(st[0], Streak { start: d("2024-02-28"), end: d("2024-03-02"), len: 4 });
        assert_eq!(st[1].len, 3);
        assert_eq!(longest_streak(&set(&["2023-02-28", "2023-03-01"]), today), 2, "non-leap Feb→Mar");
    }

    #[test]
    fn heatmap_alignment() {
        // 2024-01-01 is a Monday: column 0, row 0.
        assert_eq!(heatmap_cell(d("2024-01-01")), (0, 0));
        assert_eq!(heatmap_cell(d("2024-01-07")), (0, 6));
        assert_eq!(heatmap_cell(d("2024-01-08")), (1, 0));
        // 2026-01-01 is a Thursday.
        assert_eq!(heatmap_cell(d("2026-01-01")), (0, 3));
        assert_eq!(heatmap_cell(d("2026-01-05")), (1, 0));
        // Round trips for every day of several years, including leap years.
        for year in [2012, 2020, 2023, 2024, 2026, 2028] {
            let mut count = 0;
            for col in 0..heatmap_columns(year) {
                for row in 0..7 {
                    if let Some(date) = heatmap_date(year, col, row) {
                        assert_eq!(heatmap_cell(date), (col, row));
                        count += 1;
                    }
                }
            }
            assert_eq!(count, days_in_year(year));
        }
        assert_eq!(heatmap_columns(2012), 54); // leap year starting on a Sunday
        assert_eq!(heatmap_columns(2026), 53);
    }

    #[test]
    fn intensity_thresholds() {
        assert_eq!(intensity(0, false), 0);
        assert_eq!(intensity(0, true), 1);
        assert_eq!(intensity(100, true), 1);
        assert_eq!(intensity(101, true), 2);
        assert_eq!(intensity(250, true), 2);
        assert_eq!(intensity(251, true), 3);
        assert_eq!(intensity(501, true), 4);
    }

    #[test]
    fn overview_and_summaries() {
        let today = d("2026-11-30");
        let mut metas = Metas::new();
        for (date, w) in [("2025-11-30", 100), ("2024-11-30", 50), ("2026-01-05", 300), ("2026-11-29", 10), ("2026-12-25", 999), ("2026-03-03", 0)] {
            metas.insert(d(date), meta(date, w));
        }
        let o = overview(&metas, today);
        assert_eq!(o.total_entries, 4, "empty and future entries excluded");
        assert_eq!(o.total_words, 460);
        assert_eq!(o.written_this_year, 2);
        assert_eq!(o.current_streak, 1);
        assert!((o.percent_this_year - 200.0 / 334.0).abs() < 1e-9);
        let otd: Vec<_> = on_this_day(&metas, today).iter().map(|m| m.date.to_string()).collect();
        assert_eq!(otd, ["2025-11-30", "2024-11-30"]);
        assert_eq!(monthly(&metas, 2026)[0], (1, 300));
        assert_eq!(weekday_counts(&metas, today).iter().sum::<u32>(), 4);
        assert_eq!(yearly(&metas, today).len(), 3);
        assert_eq!(longest_entries(&metas, 1)[0].words, 999);
    }
}
