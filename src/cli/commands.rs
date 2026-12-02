//! One function per command. Output for reading goes to stdout (paged when it
//! is a terminal); status messages, prompts and progress go to stderr.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, NaiveDate};

use super::term::{self, Interrupts, Progress, INTERRUPTED};
use super::{Access, Mode, OnOff, Opened, Range, Sort, missing_diary, new_password, open};
use crate::crypto::KdfParams;
use crate::editor::{self, Scratch};
use crate::entry;
use crate::export::{self, Layout};
use crate::import::{self, ConflictPolicy, NameFormat, PlanStatus};
use crate::insights::{self, Metas};
use crate::search::semantic::Backend;
use crate::search::{self, DateFilter, EntryMeta, Hit, ParsedQuery, SortOrder};
use crate::session::Session;
use crate::settings;
use crate::storage::Storage;
use crate::vault::Vault;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn long_date(d: NaiveDate) -> String {
    d.format("%A, %-d %B %Y").to_string()
}

fn short_date(d: NaiveDate) -> String {
    term::date(&d.format("%Y-%m-%d %a").to_string())
}

fn status(msg: impl AsRef<str>) {
    eprintln!("{}", msg.as_ref());
}

// ----- init & edit -----------------------------------------------------------

pub fn default_edit(dir: &Path, explicit_dir: bool, today: NaiveDate) -> Result<()> {
    if !Storage::new(dir).exists() {
        if !term::interactive() {
            return Err(missing_diary(dir));
        }
        status(format!("No diary found at {}.", dir.display()));
        if !term::confirm("Create a new encrypted diary there?")? {
            return Ok(());
        }
        let opened = init(dir, explicit_dir, None)?;
        return edit_opened(opened, today);
    }
    edit(dir, today)
}

/// Create a new diary and return it unlocked.
pub fn init(dir: &Path, explicit_dir: bool, import_from: Option<(&Path, &NameFormat)>) -> Result<Opened> {
    let storage = Storage::new(dir);
    if storage.exists() {
        bail!("{} already contains a diary", dir.display());
    }
    if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
        bail!("{} exists and is not empty; choose a new or empty directory", dir.display());
    }
    let lock = storage.lock()?;
    let password = new_password()?;
    let vault = Vault::create(storage, &password, KdfParams::DEFAULT).context("creating the diary")?;
    drop(password);
    let mut session = Session::open(vault)?;
    // Write the (empty) encrypted cache now so the directory records its salt
    // and the password can be verified before the first entry exists.
    session.mark_dirty();
    session.persist()?;
    status(format!("{} Created a new diary in {}", term::good("✓"), dir.display()));

    // Remember a non-default location so `--dir` isn't needed every time.
    let default_dir = settings::home_dir().map(|h| h.join("diary"));
    if explicit_dir && Some(dir) != default_dir.as_deref() && std::env::var_os("DIARY_DIR").is_none() {
        let abs = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if settings::save_global(&settings::GlobalConfig { diary_dir: Some(abs) }).is_ok() {
            if let Some(p) = settings::config_path() {
                status(term::dim(&format!("  Remembered as your default diary (in {}).", p.display())));
            }
        }
    }

    let mut opened = Opened { session, lock: Some(lock) };
    if let Some((src, format)) = import_from {
        import_into(&mut opened, src, format, false, false)?;
    }
    Ok(opened)
}

pub fn edit(dir: &Path, date: NaiveDate) -> Result<()> {
    let opened = open(dir, Access::Write)?;
    edit_opened(opened, date)
}

fn edit_opened(mut o: Opened, date: NaiveDate) -> Result<()> {
    if editor::editor_command().is_none() {
        bail!("no editor found: set $EDITOR (for example `export EDITOR=nvim`)");
    }
    let scratch = Scratch::memory_backed()
        .context("no memory-backed storage for editing (plaintext is never written to disk); set DIARY_SCRATCH_DIR")?;
    let outcome = {
        // Ctrl-C belongs to the editor; we must survive it to save and clean up.
        let _signals = Interrupts::catch();
        editor::edit_entry(&o.session.vault, date, &scratch, editor::launch_editor)
    };
    drop(scratch); // ejects the RAM disk
    let outcome = outcome?;
    o.session.refresh_dates(&[date])?;
    for e in &outcome.errors {
        status(format!("{} {e}", term::warn("warning:")));
    }
    if outcome.writes > 0 {
        let words = o.session.metas.get(&date).map(|m| m.words).unwrap_or(0);
        status(format!("{} Saved {} · {} (encrypted)", term::good("✓"), long_date(date), term::plural(words as usize, "word", "words")));
    } else if !outcome.exists {
        status(term::dim(&format!("Nothing written — no entry created for {date}.")));
    } else {
        status(term::dim("No changes."));
    }
    o.close()
}

// ----- reading ---------------------------------------------------------------

fn entry_header(date: NaiveDate, meta: Option<&EntryMeta>) -> String {
    let mut h = term::bold(&long_date(date));
    if let Some(m) = meta {
        h.push_str(&term::dim(&format!("  ·  {}", term::plural(m.words as usize, "word", "words"))));
    }
    h
}

fn read_or_explain(s: &Session, date: NaiveDate) -> Result<String> {
    if let Some(e) = s.metas.get(&date).and_then(|m| m.error.as_ref()) {
        bail!("the entry for {date} could not be decrypted: {e}");
    }
    s.read_entry(date)?.ok_or_else(|| anyhow!("no entry for {} (write one with `diary edit {date}`)", long_date(date)))
}

fn render_entry(s: &Session, date: NaiveDate, text: &str) -> String {
    let mut out = entry_header(date, s.metas.get(&date));
    out.push_str("\n\n");
    out.push_str(entry::body(text).trim());
    out.push('\n');
    out
}

pub fn show(dir: &Path, date: NaiveDate, raw: bool) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let text = read_or_explain(&o.session, date)?;
    let out = if raw { text.to_string() } else { render_entry(&o.session, date, &text) };
    o.close()?;
    term::page(&out)
}

fn filter_from(range: &Range) -> Result<DateFilter> {
    let mut f = DateFilter::default();
    if let Some(y) = range.year {
        f.from = NaiveDate::from_ymd_opt(y, 1, 1);
        f.to = NaiveDate::from_ymd_opt(y, 12, 31);
    }
    if let Some(s) = &range.from {
        f.from = Some(search::parse_partial_date(s, false).ok_or_else(|| anyhow!("--from: '{s}' is not a date"))?);
    }
    if let Some(s) = &range.to {
        f.to = Some(search::parse_partial_date(s, true).ok_or_else(|| anyhow!("--to: '{s}' is not a date"))?);
    }
    Ok(f)
}

fn preview_line(m: &EntryMeta, width: usize) -> String {
    let prefix = format!("{}  {:>6}  ", short_date(m.date), format!("{}w", m.words));
    let room = width.saturating_sub(term::visible_len(&prefix)).max(10);
    let tail = match &m.error {
        Some(e) => term::bad(&entry::truncate(&format!("unreadable: {e}"), room)),
        None if m.preview.trim().is_empty() => term::dim("(empty)"),
        None => entry::truncate(&m.preview, room),
    };
    format!("{prefix}{tail}")
}

pub fn list(dir: &Path, range: &Range, oldest: bool, limit: Option<usize>) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let filter = filter_from(range)?;
    let mut items: Vec<&EntryMeta> =
        o.session.metas.values().filter(|m| filter.contains(m.date)).collect();
    if !oldest {
        items.reverse();
    }
    let total = items.len();
    items.truncate(limit.unwrap_or(usize::MAX));
    let width = term::width();
    let mut out = String::new();
    let mut month = None;
    for m in &items {
        let key = (m.date.year(), m.date.month());
        if month != Some(key) {
            let n = items.iter().filter(|x| (x.date.year(), x.date.month()) == key).count();
            if month.is_some() {
                out.push('\n');
            }
            let _ = writeln!(out, "{}  {}", term::bold(&m.date.format("%B %Y").to_string()), term::dim(&term::plural(n, "entry", "entries")));
            month = Some(key);
        }
        let _ = writeln!(out, "{}", preview_line(m, width));
    }
    if items.is_empty() {
        out.push_str(&term::dim("No entries.\n"));
    } else if items.len() < total {
        let _ = writeln!(out, "\n{}", term::dim(&format!("… {} more (use -n to show more)", total - items.len())));
    }
    o.close()?;
    term::page(&out)
}

/// Make sure embeddings exist for every entry, with progress on stderr.
fn ensure_embeddings(s: &mut Session) -> Result<()> {
    let stale = s.stale_embeddings();
    if stale == 0 {
        return Ok(());
    }
    if s.backend().is_semantic() && !s.embedder_loaded() {
        status(term::dim("Loading the local embedding model…"));
    }
    let mut p = Progress::new("Analysing entries");
    let r = s.update_embeddings(|d, t| p.update(d, t));
    p.finish();
    r
}

fn query_vector(s: &mut Session, text: &str) -> Result<Vec<f32>> {
    if s.backend().is_semantic() && !s.embedder_loaded() {
        status(term::dim("Loading the local embedding model…"));
    }
    s.embed_query(text)
}

fn sort_order(s: Sort) -> SortOrder {
    match s {
        Sort::Relevance => SortOrder::Relevance,
        Sort::Newest => SortOrder::Newest,
        Sort::Oldest => SortOrder::Oldest,
    }
}

/// Run a query in the given mode. Returns the parsed query, the total number
/// of matches and up to `limit` hits.
fn find(
    s: &mut Session,
    input: &str,
    mode: Mode,
    range: &Range,
    sort: SortOrder,
    limit: usize,
) -> Result<(ParsedQuery, usize, Vec<Hit>)> {
    let mut q = search::parse_query(input);
    let extra = filter_from(range)?;
    q.filter.from = extra.from.or(q.filter.from);
    q.filter.to = extra.to.or(q.filter.to);
    let (total, hits) = match mode {
        Mode::Text => s.fulltext(&q, sort, limit).map_err(|e| anyhow!("{e}"))?,
        Mode::Regex => s.regex(&q, sort, limit).map_err(|e| anyhow!("{e}"))?,
        Mode::Semantic | Mode::Hybrid => {
            if q.text.trim().is_empty() {
                bail!("nothing to search for");
            }
            ensure_embeddings(s)?;
            let v = query_vector(s, &q.text)?;
            if mode == Mode::Semantic {
                let hits = s.semantic(&v, &q.filter, sort, limit);
                (hits.len(), hits)
            } else {
                s.hybrid(&q, &v, sort, limit).map_err(|e| anyhow!("{e}"))?
            }
        }
    };
    Ok((q, total, hits))
}

/// The dim "N entries match …" line (plus a note when semantic search is off).
fn match_summary(s: &Session, q: &ParsedQuery, mode: Mode, total: usize, shown: usize) -> String {
    let mut summary = match mode {
        Mode::Semantic | Mode::Hybrid => format!("{} closest to “{}”", term::plural(shown, "entry", "entries"), q.text.trim()),
        _ => format!("{} match “{}”", term::plural(total, "entry", "entries"), q.text.trim()),
    };
    if !q.filter.is_empty() {
        summary.push_str(&format!(" · {}", q.filter.describe()));
    }
    let mut out = format!("{}\n", term::dim(&format!("{summary} · {}", format!("{mode:?}").to_lowercase())));
    if mode == Mode::Semantic && !s.backend().is_semantic() {
        let _ = writeln!(out, "{}", term::dim("(matching shared words; `diary semantic on` enables search by meaning)"));
    }
    out
}

pub fn search(dir: &Path, input: &str, mode: Mode, range: &Range, sort: Sort, limit: usize) -> Result<()> {
    let mut o = open(dir, Access::Read)?;
    let s = &mut o.session;
    let (q, total, hits) = find(s, input, mode, range, sort_order(sort), limit)?;
    let width = term::width();
    let mut out = match_summary(s, &q, mode, total, hits.len());
    for h in &hits {
        let meta = s.metas.get(&h.date);
        let words = meta.map(|m| term::dim(&format!("  {}w", m.words))).unwrap_or_default();
        let _ = writeln!(out, "\n{}{words}", short_date(h.date));
        if h.passages.is_empty() {
            if let Some(m) = meta {
                out.push_str(&term::wrap(&m.preview, &[], width, "    "));
            }
        }
        // Semantic passages are whole chunks; keep each result to a few lines.
        for p in h.passages.iter().take(2) {
            out.push_str(&term::wrap(&entry::truncate(&p.text, 320), &p.highlights, width, "    "));
        }
    }
    if hits.len() < total {
        let _ = writeln!(out, "\n{}", term::dim(&format!("… {} more (use -n to show more)", total - hits.len())));
    }
    if !hits.is_empty() {
        let _ = writeln!(out, "\n{}", term::dim("Read the matching entries in full with `diary read` and the same query."));
    }
    o.close()?;
    term::page(&out)
}

/// Which words to highlight when printing whole entries.
enum Marker {
    None,
    /// Query words, matched by crude stem or as a prefix (like the index does).
    Words(Vec<String>),
    Regex(regex::Regex),
}

impl Marker {
    fn words(query: &str) -> Marker {
        let terms: Vec<String> = search::fulltext::query_terms(query)
            .into_iter()
            .filter(|t| !matches!(t.as_str(), "AND" | "OR" | "NOT" | "NEAR"))
            .map(|t| t.to_lowercase())
            .collect();
        if terms.is_empty() { Marker::None } else { Marker::Words(terms) }
    }

    fn regex(pattern: &str) -> Marker {
        regex::RegexBuilder::new(pattern)
            .case_insensitive(!pattern.chars().any(char::is_uppercase))
            .size_limit(1 << 20)
            .build()
            .map_or(Marker::None, Marker::Regex)
    }

    /// Byte ranges of `text` to highlight.
    fn ranges(&self, text: &str) -> Vec<(usize, usize)> {
        match self {
            Marker::None => vec![],
            Marker::Regex(re) => re.find_iter(text).filter(|m| !m.is_empty()).map(|m| (m.start(), m.end())).collect(),
            Marker::Words(terms) => {
                let mut out = Vec::new();
                let mut start = None;
                for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
                    let word_char = c.is_alphanumeric() || c == '\'' || c == '’';
                    match (word_char, start) {
                        (true, None) => start = Some(i),
                        (false, Some(s)) => {
                            let w = text[s..i].trim_matches(['\'', '’']).to_lowercase();
                            let stemmed = root(&w);
                            if terms.iter().any(|t| w.starts_with(t.as_str()) || root(t) == stemmed) {
                                out.push((s, i));
                            }
                            start = None;
                        }
                        _ => {}
                    }
                }
                out
            }
        }
    }

    fn apply(&self, text: &str) -> String {
        let ranges = self.ranges(text);
        if ranges.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len() + ranges.len() * 16);
        let mut at = 0;
        for (s, e) in ranges {
            if s < at {
                continue;
            }
            out.push_str(&text[at..s]);
            out.push_str(&term::highlight(&text[s..e]));
            at = e;
        }
        out.push_str(&text[at..]);
        out
    }
}

/// A crude word root, so `bake` also marks `baked` and `baking`.
fn root(w: &str) -> String {
    let s = search::semantic::stem(w);
    match s.strip_suffix('e') {
        Some(base) if base.chars().count() >= 3 => base.to_string(),
        _ => s,
    }
}

/// Complete entries one after another, separated by a rule. Entries that
/// cannot be decrypted are noted in place rather than stopping the output.
fn render_entries(s: &Session, dates: &[NaiveDate], marker: &Marker) -> String {
    let rule = term::dim(&"─".repeat(term::width().min(72)));
    let mut out = String::new();
    for (i, &date) in dates.iter().enumerate() {
        if i > 0 {
            let _ = writeln!(out, "\n{rule}\n");
        }
        match read_or_explain(s, date) {
            Ok(text) => {
                out.push_str(&entry_header(date, s.metas.get(&date)));
                out.push_str("\n\n");
                out.push_str(&marker.apply(entry::body(&text).trim()));
                out.push('\n');
            }
            Err(e) => {
                let _ = writeln!(out, "{}\n\n{}", term::bold(&long_date(date)), term::bad(&format!("{e:#}")));
            }
        }
    }
    out
}

pub fn read(dir: &Path, input: &str, mode: Mode, range: &Range, newest: bool, limit: Option<usize>) -> Result<()> {
    let mut o = open(dir, Access::Read)?;
    let s = &mut o.session;
    let mut out = String::new();
    let (dates, total, marker) = if input.trim().is_empty() {
        let filter = filter_from(range)?;
        // Blank entries have nothing to read.
        let mut dates: Vec<NaiveDate> =
            s.metas.values().filter(|m| filter.contains(m.date) && (m.nonempty || m.error.is_some())).map(|m| m.date).collect();
        if newest {
            dates.reverse();
        }
        let total = dates.len();
        dates.truncate(limit.unwrap_or(usize::MAX));
        (dates, total, Marker::None)
    } else {
        // Semantic and hybrid search rank every entry, so they need a cutoff.
        let limit = limit.unwrap_or(if matches!(mode, Mode::Text | Mode::Regex) { usize::MAX } else { 20 });
        let sort = if newest { SortOrder::Newest } else { SortOrder::Oldest };
        let (q, total, hits) = find(s, input, mode, range, sort, limit)?;
        out.push_str(&match_summary(s, &q, mode, total, hits.len()));
        if !hits.is_empty() {
            out.push('\n');
        }
        let marker = match mode {
            Mode::Text | Mode::Hybrid => Marker::words(&q.text),
            Mode::Regex => Marker::regex(q.text.trim()),
            Mode::Semantic => Marker::None,
        };
        (hits.iter().map(|h| h.date).collect(), total, marker)
    };
    out.push_str(&render_entries(s, &dates, &marker));
    if dates.is_empty() && input.trim().is_empty() {
        out.push_str(&term::dim("No entries.\n"));
    } else if dates.len() < total {
        let _ = writeln!(out, "\n{}", term::dim(&format!("… {} more (use -n to read more)", total - dates.len())));
    }
    o.close()?;
    term::page(&out)
}

pub fn related(dir: &Path, date: NaiveDate, limit: usize) -> Result<()> {
    let mut o = open(dir, Access::Read)?;
    read_or_explain(&o.session, date)?;
    ensure_embeddings(&mut o.session)?;
    let related = o.session.related(date, limit);
    let width = term::width();
    let mut out = format!("{}\n\n", term::dim(&format!("Entries similar to {}", long_date(date))));
    for (d, score) in &related {
        if let Some(m) = o.session.metas.get(d) {
            let _ = writeln!(out, "{} {}", term::dim(&format!("{:>3.0}%", score * 100.0)), preview_line(m, width.saturating_sub(5)));
        }
    }
    if related.is_empty() {
        out.push_str(&term::dim("Nothing similar found.\n"));
    }
    o.close()?;
    term::page(&out)
}

fn ago(from: NaiveDate, to: NaiveDate) -> String {
    let months = (to.year() - from.year()) * 12 + to.month() as i32 - from.month() as i32;
    match months {
        m if m >= 12 => term::plural((m / 12) as usize, "year ago", "years ago"),
        m if m >= 1 => term::plural(m as usize, "month ago", "months ago"),
        _ => term::plural((to - from).num_days().max(0) as usize, "day ago", "days ago"),
    }
}

pub fn on_this_day(dir: &Path, date: NaiveDate) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let past = insights::on_this_day(&o.session.metas, date);
    let width = term::width();
    let mut out = format!("{}\n", term::bold(&format!("On {} in earlier years", date.format("%-d %B"))));
    for m in &past {
        let _ = writeln!(out, "\n{}  {}", short_date(m.date), term::dim(&ago(m.date, date)));
        let text = o.session.read_entry(m.date).ok().flatten().map(|t| entry::preview(&t, 400)).unwrap_or_else(|| m.preview.clone());
        out.push_str(&term::wrap(&text, &[], width, "    "));
    }
    if past.is_empty() {
        out.push_str(&term::dim("\nNothing written on this day before.\n"));
    } else {
        let _ = writeln!(out, "\n{}", term::dim("Read one with `diary show DATE`."));
    }
    o.close()?;
    term::page(&out)
}

pub fn random(dir: &Path, today: NaiveDate) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let pool: Vec<&EntryMeta> = o
        .session
        .metas
        .values()
        .filter(|m| m.nonempty && m.error.is_none() && m.date < today)
        .collect();
    // Prefer entries old enough to have been forgotten.
    let month_ago = today - chrono::Duration::days(30);
    let older: Vec<&EntryMeta> = pool.iter().copied().filter(|m| m.date < month_ago).collect();
    let pool = if older.is_empty() { pool } else { older };
    if pool.is_empty() {
        bail!("no past entries yet");
    }
    let pick = pool[(getrandom::u64().unwrap_or(0) % pool.len() as u64) as usize].date;
    let text = read_or_explain(&o.session, pick)?;
    let out = format!("{}\n{}", term::dim(&ago(pick, today)), render_entry(&o.session, pick, &text));
    o.close()?;
    term::page(&out)
}

// ----- insights --------------------------------------------------------------

fn bar(value: u64, max: u64, width: usize) -> String {
    if max == 0 || value == 0 {
        return String::new();
    }
    let eighths = (value * width as u64 * 8).div_ceil(max) as usize;
    let mut s = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        s.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8 - 1]);
    }
    term::accent(&s)
}

/// A GitHub-style contribution grid: weekdays down, weeks across.
pub fn heatmap(metas: &Metas, year: i32, today: NaiveDate, width: usize) -> String {
    let cols = insights::heatmap_columns(year);
    let cell = if width >= 4 + cols * 2 { 2 } else { 1 };
    let mut out = String::new();
    // Month labels above the week in which each month starts.
    let mut labels = vec![' '; cols * cell + 3];
    for (i, name) in MONTHS.iter().enumerate() {
        let first = NaiveDate::from_ymd_opt(year, i as u32 + 1, 1).unwrap();
        let col = insights::heatmap_cell(first).0 * cell;
        if labels[col..col + 3].iter().all(|c| *c == ' ') && (col == 0 || labels[col - 1] == ' ') {
            for (j, ch) in name.chars().enumerate() {
                labels[col + j] = ch;
            }
        }
    }
    let _ = writeln!(out, "    {}", term::dim(labels.iter().collect::<String>().trim_end()));
    for row in 0..7 {
        let label = ["Mon", "", "Wed", "", "Fri", "", "Sun"][row];
        let _ = write!(out, "{}", term::dim(&format!("{label:<4}")));
        for col in 0..cols {
            let cellstr = match insights::heatmap_date(year, col, row) {
                Some(d) if d <= today => {
                    let m = metas.get(&d).filter(|m| insights::counts_as_written(m));
                    term::heat(insights::intensity(m.map_or(0, |m| m.words), m.is_some()))
                }
                _ => " ".into(),
            };
            out.push_str(&cellstr);
            if cell == 2 {
                out.push(' ');
            }
        }
        out.push('\n');
    }
    let legend: Vec<String> = (0..5).map(term::heat).collect();
    let _ = writeln!(out, "    {} {} {}", term::dim("less"), legend.join(if cell == 2 { " " } else { "" }), term::dim("more"));
    out
}

pub fn stats(dir: &Path, today: NaiveDate, year: Option<i32>) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let metas = &o.session.metas;
    let width = term::width();
    // Default to this year, or the latest year with entries if this one has none.
    let year = year.unwrap_or_else(|| {
        let latest = metas.keys().next_back().map(|d| d.year());
        if metas.keys().any(|d| d.year() == today.year()) { today.year() } else { latest.unwrap_or(today.year()) }
    });
    let ov = insights::overview(metas, today);
    let mut out = String::new();
    let kv = |k: &str, v: String| format!("{}{v}", term::dim(&format!("{k:<18}")));
    let _ = writeln!(out, "{}", kv("Entries", term::thousands(ov.total_entries as u64)));
    let _ = writeln!(out, "{}", kv("Words", format!("{} (≈{} per entry)", term::thousands(ov.total_words), term::thousands(ov.average_words))));
    let _ = writeln!(out, "{}", kv("Current streak", term::plural(ov.current_streak as usize, "day", "days")));
    let _ = writeln!(out, "{}", kv("Longest streak", term::plural(ov.longest_streak as usize, "day", "days")));
    let _ = writeln!(
        out,
        "{}",
        kv(&format!("This year ({})", today.year()), format!("{} of {} days ({:.0}%)", ov.written_this_year, ov.elapsed_days, ov.percent_this_year))
    );

    let in_year = metas.values().filter(|m| m.date.year() == year && insights::counts_as_written(m)).count();
    let _ = writeln!(out, "\n{}  {}", term::bold(&year.to_string()), term::dim(&term::plural(in_year, "entry", "entries")));
    out.push_str(&heatmap(metas, year, today, width));

    let monthly = insights::monthly(metas, year);
    let max = monthly.iter().map(|m| m.1).max().unwrap_or(0);
    let _ = writeln!(out, "\n{}", term::bold(&format!("Words per month, {year}")));
    for (i, (n, w)) in monthly.iter().enumerate() {
        let _ = writeln!(out, "  {}  {:>3} {}  {:<32} {}", term::dim(MONTHS[i]), n, term::dim(if *n == 1 { "entry  " } else { "entries" }), bar(*w, max, 30), term::dim(&term::thousands(*w)));
    }

    let wd = insights::weekday_counts(metas, today);
    let max = *wd.iter().max().unwrap_or(&0) as u64;
    let _ = writeln!(out, "\n{}", term::bold("Entries by weekday"));
    for (i, n) in wd.iter().enumerate() {
        let _ = writeln!(out, "  {}  {:<22} {}", term::dim(&insights::WEEKDAYS[i].to_string()), bar(*n as u64, max, 20), term::dim(&n.to_string()));
    }

    let years = insights::yearly(metas, today);
    if years.len() > 1 {
        let _ = writeln!(out, "\n{}", term::bold("Years"));
        for (y, n, w) in &years {
            let _ = writeln!(out, "  {y}  {:>4} entries  {:>9} words", n, term::thousands(*w));
        }
    }

    let streaks = insights::streaks(&insights::written_dates(metas), today);
    if !streaks.is_empty() {
        let _ = writeln!(out, "\n{}", term::bold("Longest streaks"));
        for s in streaks.iter().take(3) {
            let _ = writeln!(out, "  {:>4} days  {}", s.len, term::dim(&format!("{} → {}", s.start, s.end)));
        }
    }
    let longest = insights::longest_entries(metas, 5);
    if !longest.is_empty() {
        let _ = writeln!(out, "\n{}", term::bold("Longest entries"));
        for m in longest {
            let _ = writeln!(out, "{}", preview_line(m, width));
        }
    }
    o.close()?;
    term::page(&out)
}

pub fn topics(dir: &Path, show: Option<usize>) -> Result<()> {
    let mut o = open(dir, Access::Read)?;
    ensure_embeddings(&mut o.session)?;
    let topics = o.session.topics();
    let width = term::width();
    let mut out = String::new();
    if topics.is_empty() {
        out.push_str(&term::dim("Not enough entries to find topics yet.\n"));
    }
    match show {
        Some(n) => {
            let t = topics.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("there is no topic {n} (1–{})", topics.len()))?;
            let _ = writeln!(out, "{}  {}\n", term::bold(&t.label), term::dim(&term::plural(t.dates.len(), "entry", "entries")));
            let mut dates = t.dates.clone();
            dates.sort_unstable_by(|a, b| b.cmp(a));
            for d in dates {
                if let Some(m) = o.session.metas.get(&d) {
                    let _ = writeln!(out, "{}", preview_line(m, width));
                }
            }
        }
        None => {
            if !o.session.backend().is_semantic() {
                let _ = writeln!(out, "{}\n", term::dim("Grouped by shared words; `diary semantic on` groups by meaning."));
            }
            for (i, t) in topics.iter().enumerate() {
                let (Some(first), Some(last)) = (t.dates.iter().min(), t.dates.iter().max()) else { continue };
                let _ = writeln!(
                    out,
                    "{}  {}  {}",
                    term::accent(&format!("{:>2}.", i + 1)),
                    term::bold(&t.label),
                    term::dim(&format!("{} · {} → {}", term::plural(t.dates.len(), "entry", "entries"), first.format("%Y-%m"), last.format("%Y-%m")))
                );
                let mut per_year: BTreeMap<i32, usize> = BTreeMap::new();
                for d in &t.dates {
                    *per_year.entry(d.year()).or_default() += 1;
                }
                let years: Vec<String> = per_year.iter().map(|(y, n)| format!("{y}: {n}")).collect();
                let _ = writeln!(out, "    {}", term::dim(&years.join(" · ")));
                if !t.terms.is_empty() {
                    let _ = writeln!(out, "    {}", term::dim(&format!("words: {}", t.terms.iter().take(8).cloned().collect::<Vec<_>>().join(", "))));
                }
            }
            if !topics.is_empty() {
                let _ = writeln!(out, "\n{}", term::dim("List a topic's entries with `diary topics --show N`."));
            }
        }
    }
    o.close()?;
    term::page(&out)
}

// ----- import / export / maintenance ------------------------------------------

pub fn import(dir: &Path, source: &Path, format: &NameFormat, replace: bool, yes: bool) -> Result<()> {
    let mut o = open(dir, Access::Write)?;
    import_into(&mut o, source, format, replace, yes)?;
    o.close()
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn import_into(o: &mut Opened, source: &Path, format: &NameFormat, replace: bool, yes: bool) -> Result<()> {
    if !source.is_dir() {
        bail!("{} is not a directory", source.display());
    }
    let _signals = Interrupts::catch(); // Ctrl-C cancels between files
    let vault = o.session.vault.clone();
    let mut p = Progress::new("Checking");
    let plan = import::plan_with_format(&vault, source, format, &INTERRUPTED, |d, t| p.update(d, t))?;
    p.finish();
    if INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
        bail!("cancelled");
    }
    let (new, same, conflicts) = (plan.new_count(), plan.identical_count(), plan.conflict_count());
    status(format!(
        "Found {} named {format} in {}:",
        term::plural(plan.items.len(), "dated file", "dated files"),
        source.display()
    ));
    if plan.items.is_empty() {
        if let Some(example) = plan.other.first() {
            status(format!(
                "  {} other .md {} — the first is {}.",
                plan.other.len(),
                if plan.other.len() == 1 { "file doesn't match" } else { "files don't match" },
                file_name(example)
            ));
            status("  If the names are dates written another way, say how with --name-format, e.g. --name-format dd-mm-yy");
            status(term::dim("  (see `diary import --help` for the details)"));
        }
        status("Nothing to import.");
        return Ok(());
    }
    // Show how one name was read (preferably one where day and month could be
    // swapped) and the overall range, so a wrong format is easy to spot.
    let example = plan.items.iter().find(|i| i.date.day() <= 12 && i.date.day() != i.date.month()).unwrap_or(&plan.items[0]);
    let first = plan.items.iter().map(|i| i.date).min().unwrap_or(example.date);
    let last = plan.items.iter().map(|i| i.date).max().unwrap_or(example.date);
    status(term::dim(&format!("        e.g. {} → {}", file_name(&example.path), long_date(example.date))));
    status(term::dim(&format!("        dates from {} to {}", long_date(first), long_date(last))));
    status(format!("  {new:>5} new"));
    if same > 0 {
        status(format!("  {same:>5} identical to existing entries (skipped)"));
    }
    if conflicts > 0 {
        let what = if replace { "will be replaced" } else { "will be skipped — use --replace to overwrite" };
        status(format!("  {conflicts:>5} differ from existing entries ({what})"));
        let dates: Vec<String> = plan.items.iter().filter(|i| i.status == PlanStatus::Conflict).take(8).map(|i| i.date.to_string()).collect();
        status(term::dim(&format!("        {}{}", dates.join(", "), if conflicts > 8 { ", …" } else { "" })));
    }
    for item in plan.unreadable().iter().take(10) {
        if let PlanStatus::Unreadable(e) = &item.status {
            status(term::warn(&format!("  ! {}: {e}", file_name(&item.path))));
        }
    }
    for p in plan.invalid.iter().take(10) {
        status(term::warn(&format!("  ! {}: not a real date as {format}, ignored", file_name(p))));
    }
    if plan.invalid.len() > 10 {
        status(term::warn(&format!("  ! … and {} more that aren't real dates", plan.invalid.len() - 10)));
    }
    if !plan.other.is_empty() {
        let names: Vec<String> = plan.other.iter().take(3).map(|p| file_name(p)).collect();
        let more = if plan.other.len() > 3 { ", …" } else { "" };
        status(term::dim(&format!(
            "  {:>5} other .md {} ignored ({}{more})",
            plan.other.len(),
            if plan.other.len() == 1 { "file" } else { "files" },
            names.join(", ")
        )));
    }
    let to_write = new + if replace { conflicts } else { 0 };
    if to_write == 0 {
        status("Nothing to import.");
        return Ok(());
    }
    if !yes {
        if !term::interactive() {
            bail!("refusing to import without confirmation; pass --yes");
        }
        let q = if replace && conflicts > 0 {
            format!("Import {new} new entries and replace {conflicts}?")
        } else {
            format!("Import {}?", term::plural(new, "entry", "entries"))
        };
        if !term::confirm(&q)? {
            status("Cancelled.");
            return Ok(());
        }
    }
    let policy = if replace { ConflictPolicy::Replace } else { ConflictPolicy::Skip };
    let mut p = Progress::new("Importing");
    let summary = import::run(&vault, &plan, policy, &INTERRUPTED, |d, t| p.update(d, t));
    p.finish();
    o.session.refresh_dates(&summary.changed())?;
    let mut line = format!("{} Imported {}", term::good("✓"), term::plural(summary.imported.len(), "entry", "entries"));
    if !summary.replaced.is_empty() {
        line.push_str(&format!(", replaced {}", summary.replaced.len()));
    }
    status(line);
    for (p, e) in summary.failed.iter().take(10) {
        status(term::bad(&format!("  ! {}: {e}", file_name(p))));
    }
    if summary.cancelled {
        status(term::warn("Cancelled — entries imported so far are kept; run the same command again to continue."));
    }
    Ok(())
}

pub fn export(dir: &Path, dest: &Path, flat: bool, date: Option<NaiveDate>, yes: bool) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let dates: Vec<NaiveDate> = match date {
        Some(d) => {
            read_or_explain(&o.session, d)?;
            vec![d]
        }
        None => o.session.metas.values().filter(|m| m.error.is_none()).map(|m| m.date).collect(),
    };
    if dates.is_empty() {
        bail!("there are no entries to export");
    }
    if !yes {
        if !term::interactive() {
            bail!("refusing to write plaintext without confirmation; pass --yes");
        }
        status(term::warn(&format!(
            "This writes {} UNENCRYPTED to {}.",
            term::plural(dates.len(), "entry", "entries"),
            dest.display()
        )));
        if !term::confirm("Continue?")? {
            status("Cancelled.");
            return o.close();
        }
    }
    if let Some(d) = date {
        let path = export::export_one(&o.session.vault, d, dest)?;
        status(format!("{} Wrote {}", term::good("✓"), path.display()));
        return o.close();
    }
    let layout = if flat { Layout::Flat } else { Layout::Hierarchical };
    let mut p = Progress::new("Exporting");
    let s = export::export_all(&o.session.vault, &dates, dest, layout, |d, t| p.update(d, t))?;
    p.finish();
    status(format!("{} Exported {} to {}", term::good("✓"), term::plural(s.written, "entry", "entries"), dest.display()));
    if !s.skipped_existing.is_empty() {
        status(term::warn(&format!("  {} already existed and were left untouched", s.skipped_existing.len())));
    }
    for (d, e) in s.failed.iter().take(10) {
        status(term::bad(&format!("  ! {d}: {e}")));
    }
    o.close()
}

pub fn backup(dir: &Path, dest: &Path) -> Result<()> {
    // Backups copy encrypted files only, so no password is needed.
    let storage = Storage::new(dir);
    if !storage.exists() {
        return Err(missing_diary(dir));
    }
    let (path, n) = export::backup(&storage, dest)?;
    status(format!("{} Backed up {} (encrypted) to {}", term::good("✓"), term::plural(n as usize, "file", "files"), path.display()));
    status(term::dim("  FORMAT.md and recover.py are included, so it can be restored without this app."));
    Ok(())
}

pub fn status_cmd(dir: &Path) -> Result<()> {
    let o = open(dir, Access::Read)?;
    let s = &o.session;
    let kv = |k: &str, v: String| format!("{}{v}\n", term::dim(&format!("{k:<20}")));
    let errors: Vec<&EntryMeta> = s.metas.values().filter(|m| m.error.is_some()).collect();
    let mut out = String::new();
    out.push_str(&kv("Diary", s.vault.storage.root().display().to_string()));
    let span = match (s.metas.keys().next(), s.metas.keys().next_back()) {
        (Some(a), Some(b)) => format!(" ({a} → {b})"),
        _ => String::new(),
    };
    out.push_str(&kv("Entries", format!("{}{span}", term::thousands(s.metas.len() as u64))));
    out.push_str(&kv("Unreadable entries", if errors.is_empty() { "0".into() } else { term::bad(&errors.len().to_string()) }));
    out.push_str(&kv("Misplaced files", s.problems.len().to_string()));
    let size = |name: &str| std::fs::metadata(s.vault.storage.cache_path(name)).map(|m| format!("{} KiB", m.len() / 1024)).unwrap_or("none".into());
    out.push_str(&kv("Search cache", size(crate::storage::SEARCH_CACHE)));
    out.push_str(&kv("Embedding cache", size(crate::storage::EMBEDDINGS_CACHE)));
    let semantic = if s.backend().is_semantic() {
        "on (local model BGE-small-en-v1.5)".to_string()
    } else if Backend::available() {
        "off (built-in word matching; `diary semantic on` to enable)".to_string()
    } else {
        "unavailable in this build".to_string()
    };
    out.push_str(&kv("Semantic search", semantic));
    let stale = s.stale_embeddings();
    out.push_str(&kv("Embedded entries", format!("{}{}", s.embeddings.entries.len(), if stale > 0 { format!(" ({stale} pending — updated on next semantic use)") } else { String::new() })));
    out.push_str(&kv("Editor", editor::editor_command().unwrap_or_else(|| term::bad("not found — set $EDITOR"))));
    let scratch = match std::env::var_os("DIARY_SCRATCH_DIR") {
        Some(d) => format!("{} (DIARY_SCRATCH_DIR)", Path::new(&d).display()),
        None if cfg!(target_os = "macos") => "RAM disk, created for each edit".into(),
        None if cfg!(target_os = "linux") => "/dev/shm".into(),
        None => term::bad("none — set DIARY_SCRATCH_DIR"),
    };
    out.push_str(&kv("Editing scratch", scratch));
    if !o.writable() {
        out.push_str(&kv("In use", term::warn("yes — another diary process holds the lock")));
    }
    for m in &errors {
        let _ = writeln!(out, "{} {}  {}", term::bad("⚠"), m.date, m.error.clone().unwrap_or_default());
    }
    for (p, why) in &s.problems {
        let _ = writeln!(out, "{} {}  {why}", term::warn("?"), p.display());
    }
    if !errors.is_empty() {
        let _ = writeln!(out, "\n{}", term::dim("Unreadable entries are never modified or deleted by diary."));
    }
    o.close()?;
    term::page(&out)
}

pub fn rebuild(dir: &Path) -> Result<()> {
    let mut o = open(dir, Access::Write)?;
    let r = o.session.rebuild_index()?;
    o.session.rebuild_embeddings();
    ensure_embeddings(&mut o.session)?;
    status(format!(
        "{} Rebuilt the search index ({}) and embeddings",
        term::good("✓"),
        term::plural(r.added, "entry", "entries")
    ));
    if !r.errors.is_empty() {
        status(term::warn(&format!("  {} could not be decrypted — see `diary status`", r.errors.len())));
    }
    o.close()
}

const CONSENT: &str = "Semantic search, related entries and topics work best with a small local
sentence-embedding model (Xenova/bge-small-en-v1.5, about 130 MB).

Turning it on downloads the model ONCE from huggingface.co into
<diary>/cache/models. Inference then runs entirely on this computer:
diary text and queries are never sent anywhere.

Without it, a built-in embedder matches shared words rather than meaning.";

pub fn semantic(dir: &Path, state: Option<OnOff>, yes: bool) -> Result<()> {
    let Some(state) = state else {
        let o = open(dir, Access::Read)?;
        let on = o.session.backend().is_semantic();
        o.close()?;
        println!("Semantic search is {}.\n", if on { term::good("on") } else { term::bold("off") });
        if Backend::available() {
            println!("{CONSENT}\n\nChange it with `diary semantic on` or `diary semantic off`.");
        } else {
            println!("This build was compiled without the `semantic` feature; only the built-in embedder is available.");
        }
        return Ok(());
    };
    let enable = state == OnOff::On;
    if enable && !Backend::available() {
        bail!("this build was compiled without the `semantic` feature");
    }
    let mut o = open(dir, Access::Write)?;
    if o.session.settings.semantic_model == enable {
        status(term::dim(&format!("Semantic search is already {}.", if enable { "on" } else { "off" })));
        ensure_embeddings(&mut o.session)?;
        return o.close();
    }
    if enable && !yes {
        status(CONSENT);
        if !term::interactive() {
            bail!("pass --yes to consent to downloading the model");
        }
        if !term::confirm("\nDownload the model and turn semantic search on?")? {
            status("Cancelled.");
            return o.close();
        }
    }
    o.session.set_semantic_model(enable)?;
    if let Err(e) = ensure_embeddings(&mut o.session) {
        if enable {
            // Don't leave the diary pointing at a model that can't be loaded.
            o.session.set_semantic_model(false)?;
            ensure_embeddings(&mut o.session)?;
            o.close()?;
            return Err(e.context("could not load the embedding model; semantic search stays off"));
        }
        return Err(e);
    }
    status(format!("{} Semantic search is {}", term::good("✓"), if enable { "on" } else { "off" }));
    o.close()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(m: &Marker, text: &str) -> Vec<String> {
        m.ranges(text).into_iter().map(|(s, e)| text[s..e].to_string()).collect()
    }

    #[test]
    fn query_words_are_marked_by_root_and_prefix() {
        let m = Marker::words("bake garden*");
        let text = "Baked bread, baking more. The gardener's gardens; a bakery? Bakes.";
        assert_eq!(marked(&m, text), ["Baked", "baking", "gardener's", "gardens", "bakery", "Bakes"]);
        assert!(matches!(Marker::words("AND OR"), Marker::None));
        assert_eq!(marked(&Marker::regex(r"\d+:\d\d"), "Up at 6:45, bed at 23:10."), ["6:45", "23:10"]);
        assert!(matches!(Marker::regex("("), Marker::None));
        // Marks wrap whole words and leave the rest untouched.
        assert_eq!(Marker::words("x").apply("x y"), term::highlight("x") + " y");
    }
}
