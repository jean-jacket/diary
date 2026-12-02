//! Non-recursive bulk import of dated Markdown files (`YYYY-MM-DD.md` by
//! default, or another [`NameFormat`]) from a directory the user explicitly
//! selected. Source files are only ever read.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use chrono::NaiveDate;

use crate::vault::{Vault, WriteOutcome};

/// How the date is written in source file names, e.g. `yyyy-mm-dd` (the
/// default) or `dd-mm-yy`. Made of exactly one year (`yyyy` or `yy`), one
/// `mm` and one `dd`, plus any separators that are not letters or digits.
/// Every number must have exactly that many digits. Two-digit years 00–69 are
/// read as 2000–2069 and 70–99 as 1970–1999.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFormat {
    spec: String,
    parts: Vec<Part>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Year4,
    Year2,
    Month,
    Day,
    Sep(char),
}

impl Default for NameFormat {
    fn default() -> Self {
        NameFormat::parse("yyyy-mm-dd").expect("valid default")
    }
}

impl std::fmt::Display for NameFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.spec)
    }
}

impl NameFormat {
    pub fn parse(spec: &str) -> Result<NameFormat> {
        let spec = spec.trim().to_ascii_lowercase();
        let spec = spec.strip_suffix(".md").unwrap_or(&spec).to_string();
        let mut parts = Vec::new();
        let mut rest = spec.as_str();
        while let Some(c) = rest.chars().next() {
            let (part, len) = if rest.starts_with("yyyy") {
                (Part::Year4, 4)
            } else if rest.starts_with("yy") {
                (Part::Year2, 2)
            } else if rest.starts_with("mm") {
                (Part::Month, 2)
            } else if rest.starts_with("dd") {
                (Part::Day, 2)
            } else if c.is_alphanumeric() {
                anyhow::bail!("name format '{spec}': use yyyy or yy, mm and dd, with separators such as - _ . or spaces");
            } else {
                (Part::Sep(c), c.len_utf8())
            };
            parts.push(part);
            rest = &rest[len..];
        }
        let count = |f: &dyn Fn(&Part) -> bool| parts.iter().filter(|p| f(p)).count();
        anyhow::ensure!(
            count(&|p| matches!(p, Part::Year4 | Part::Year2)) == 1
                && count(&|p| *p == Part::Month) == 1
                && count(&|p| *p == Part::Day) == 1,
            "name format '{spec}' needs exactly one year (yyyy or yy), one mm and one dd"
        );
        Ok(NameFormat { spec, parts })
    }

    /// Split a file stem into (year, month, day) numbers if it has the right
    /// shape, whether or not they make a real date.
    fn numbers(&self, stem: &str) -> Option<(i32, u32, u32)> {
        let (mut y, mut m, mut d) = (0, 0, 0);
        let mut rest = stem;
        for part in &self.parts {
            let digits = |rest: &str, n: usize| -> Option<u32> {
                let head = rest.get(..n)?;
                head.bytes().all(|b| b.is_ascii_digit()).then(|| head.parse().ok())?
            };
            rest = match *part {
                Part::Sep(c) => rest.strip_prefix(c)?,
                Part::Year4 => {
                    y = digits(rest, 4)? as i32;
                    &rest[4..]
                }
                Part::Year2 => {
                    let yy = digits(rest, 2)? as i32;
                    y = if yy < 70 { 2000 + yy } else { 1900 + yy };
                    &rest[2..]
                }
                Part::Month => {
                    m = digits(rest, 2)?;
                    &rest[2..]
                }
                Part::Day => {
                    d = digits(rest, 2)?;
                    &rest[2..]
                }
            };
        }
        rest.is_empty().then_some((y, m, d))
    }

    /// What a file name says, e.g. `03-04-21.md` is 2021-04-03 with `dd-mm-yy`.
    pub fn date_of(&self, file_name: &str) -> NameMatch {
        let Some((y, m, d)) = file_name.strip_suffix(".md").and_then(|stem| self.numbers(stem)) else {
            return NameMatch::Other;
        };
        NaiveDate::from_ymd_opt(y, m, d).map_or(NameMatch::NotADate, NameMatch::Date)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMatch {
    Date(NaiveDate),
    /// The right shape, but not a real date (such as `31-02-21`).
    NotADate,
    /// Not named in this format at all.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStatus {
    /// No entry exists for this date.
    New,
    /// An entry exists with exactly the same content.
    Identical,
    /// An entry exists with different content.
    Conflict,
    /// The source or the existing entry couldn't be read.
    Unreadable(String),
}

#[derive(Debug, Clone)]
pub struct ImportItem {
    pub date: NaiveDate,
    pub path: PathBuf,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Default)]
pub struct ImportPlan {
    pub source: PathBuf,
    pub items: Vec<ImportItem>,
    /// Files named in the expected format that are not real calendar dates.
    pub invalid: Vec<PathBuf>,
    /// Other `.md` files, whose names don't follow the format at all.
    pub other: Vec<PathBuf>,
}

impl ImportPlan {
    pub fn count(&self, f: impl Fn(&PlanStatus) -> bool) -> usize {
        self.items.iter().filter(|i| f(&i.status)).count()
    }
    pub fn new_count(&self) -> usize {
        self.count(|s| *s == PlanStatus::New)
    }
    pub fn identical_count(&self) -> usize {
        self.count(|s| *s == PlanStatus::Identical)
    }
    pub fn conflict_count(&self) -> usize {
        self.count(|s| *s == PlanStatus::Conflict)
    }
    pub fn unreadable(&self) -> Vec<&ImportItem> {
        self.items.iter().filter(|i| matches!(i.status, PlanStatus::Unreadable(_))).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    Skip,
    Replace,
}

#[derive(Debug, Clone, Default)]
pub struct ImportSummary {
    pub imported: Vec<NaiveDate>,
    pub replaced: Vec<NaiveDate>,
    pub identical: usize,
    pub skipped_conflicts: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub cancelled: bool,
}

impl ImportSummary {
    /// Dates whose canonical entries changed (for index updates).
    pub fn changed(&self) -> Vec<NaiveDate> {
        self.imported.iter().chain(&self.replaced).copied().collect()
    }
}

/// The `.md` files directly inside `source` (not in subdirectories).
pub fn candidates(source: &Path) -> Result<Vec<PathBuf>> {
    anyhow::ensure!(source.is_dir(), "{} is not a directory", source.display());
    let mut v: Vec<PathBuf> = fs::read_dir(source)
        .with_context(|| format!("reading {}", source.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "md") && p.is_file())
        .collect();
    v.sort();
    Ok(v)
}

/// Read a source file as UTF-8 Markdown, unchanged.
pub fn read_source(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 at byte {}", e.utf8_error().valid_up_to()))
}

/// Classify every `YYYY-MM-DD.md` file. Files are read one at a time.
pub fn plan(vault: &Vault, source: &Path, cancel: &AtomicBool, progress: impl FnMut(usize, usize)) -> Result<ImportPlan> {
    plan_with_format(vault, source, &NameFormat::default(), cancel, progress)
}

/// Classify every `.md` file whose name is a date in `format`.
pub fn plan_with_format(
    vault: &Vault,
    source: &Path,
    format: &NameFormat,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize),
) -> Result<ImportPlan> {
    let files = candidates(source)?;
    let mut plan = ImportPlan { source: source.to_path_buf(), ..Default::default() };
    let total = files.len();
    for (i, path) in files.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        progress(i, total);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let date = match format.date_of(name) {
            NameMatch::Date(date) => date,
            NameMatch::Other => {
                plan.other.push(path);
                continue;
            }
            NameMatch::NotADate => {
                plan.invalid.push(path);
                continue;
            }
        };
        let status = match read_source(&path) {
            Err(e) => PlanStatus::Unreadable(e),
            Ok(text) => match vault.read_entry(date) {
                Ok(None) => PlanStatus::New,
                Ok(Some(existing)) if existing == text => PlanStatus::Identical,
                Ok(Some(_)) => PlanStatus::Conflict,
                Err(e) => PlanStatus::Unreadable(format!("existing entry unreadable: {e:#}")),
            },
        };
        plan.items.push(ImportItem { date, path, status });
    }
    progress(total, total);
    Ok(plan)
}

/// Execute a plan. Each file is re-read and written individually through the
/// ordinary vault API, so an interrupted import leaves completed entries
/// intact and can simply be run again.
pub fn run(
    vault: &Vault,
    plan: &ImportPlan,
    policy: ConflictPolicy,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize),
) -> ImportSummary {
    let mut s = ImportSummary::default();
    let total = plan.items.len();
    for (i, item) in plan.items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            s.cancelled = true;
            break;
        }
        progress(i, total);
        if let PlanStatus::Unreadable(e) = &item.status {
            s.failed.push((item.path.clone(), e.clone()));
            continue;
        }
        let text = match read_source(&item.path) {
            Ok(t) => t,
            Err(e) => {
                s.failed.push((item.path.clone(), e));
                continue;
            }
        };
        // Re-check the destination: it may have changed since planning.
        let existing = match vault.read_entry(item.date) {
            Ok(e) => e,
            Err(e) => {
                s.failed.push((item.path.clone(), format!("existing entry unreadable: {e:#}")));
                continue;
            }
        };
        match existing {
            Some(ref cur) if *cur == text => {
                s.identical += 1;
                continue;
            }
            Some(_) if policy == ConflictPolicy::Skip => {
                s.skipped_conflicts += 1;
                continue;
            }
            _ => {}
        }
        match vault.write_entry(item.date, &text) {
            Ok(WriteOutcome::Written) if existing.is_some() => s.replaced.push(item.date),
            Ok(WriteOutcome::Written) => s.imported.push(item.date),
            Ok(WriteOutcome::Unchanged) => s.identical += 1,
            Err(e) => s.failed.push((item.path.clone(), format!("{e:#}"))),
        }
    }
    progress(total.min(s.imported.len() + s.replaced.len() + s.identical + s.skipped_conflicts + s.failed.len()), total);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(f: &str, name: &str) -> Result<Option<String>, ()> {
        match NameFormat::parse(f).unwrap().date_of(name) {
            NameMatch::Date(d) => Ok(Some(d.to_string())),
            NameMatch::Other => Ok(None),
            NameMatch::NotADate => Err(()),
        }
    }

    #[test]
    fn name_formats() {
        assert_eq!(date("yyyy-mm-dd", "2024-02-29.md"), Ok(Some("2024-02-29".into())));
        assert_eq!(date("dd-mm-yy", "03-04-21.md"), Ok(Some("2021-04-03".into())));
        assert_eq!(date("mm-dd-yy", "03-04-21.md"), Ok(Some("2021-03-04".into())));
        assert_eq!(date("DD.MM.YYYY", "29.02.2024.md"), Ok(Some("2024-02-29".into())));
        assert_eq!(date("yymmdd", "991231.md"), Ok(Some("1999-12-31".into())));
        assert_eq!(date("dd-mm-yy", "01-01-69.md"), Ok(Some("2069-01-01".into())));
        assert_eq!(date("dd-mm-yy.md", "01-01-70.md"), Ok(Some("1970-01-01".into())), "a trailing .md is allowed");
        assert_eq!(date("dd-mm-yy", "31-02-21.md"), Err(()), "right shape, not a date");
        assert_eq!(date("dd-mm-yy", "13-13-21.md"), Err(()));
        for other in ["3-04-21.md", "03-04-2021.md", "03_04_21.md", "03-04-21.txt", "03-04-21 notes.md", "notes.md", "٠٣-٠٤-٢١.md"] {
            assert_eq!(date("dd-mm-yy", other), Ok(None), "{other}");
        }
        for bad in ["dd-mm", "yyyy-mm-dd-dd", "d-m-y", "dd-mm-yyy", "dd-mon-yy", "dd1mm1yy", ""] {
            assert!(NameFormat::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(NameFormat::default().to_string(), "yyyy-mm-dd");
    }
}
