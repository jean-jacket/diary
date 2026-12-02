//! The command-line interface. `diary` with no command opens today's entry in
//! `$EDITOR`; everything else is a subcommand. Each invocation unlocks the
//! diary, does one thing, writes the encrypted caches back and exits.

mod commands;
pub use commands::heatmap;
pub mod term;

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use chrono::{Datelike, Local, NaiveDate, Weekday};
use clap::{Args, Parser, Subcommand, ValueEnum};
use zeroize::Zeroizing;

use crate::import::NameFormat;
use crate::session::Session;
use crate::storage::{DirLock, Storage};
use crate::vault::{UnlockError, Vault};

#[derive(Parser, Debug)]
#[command(
    name = "diary",
    version,
    about = "A local-first, encrypted diary for the command line",
    long_about = "A local-first, encrypted diary.\n\nRun `diary` on its own to write today's entry in $EDITOR. \
                  Entries are encrypted Markdown files; plaintext only ever lives in memory-backed storage while you edit.",
    after_help = "DATES: YYYY-MM-DD, MM-DD (this year), today, yesterday, or a weekday name (the most recent one).\n\n\
                  ENVIRONMENT:\n  EDITOR / VISUAL     editor used for writing entries\n  \
                  DIARY_DIR           default diary directory\n  \
                  DIARY_PASSWORD      password for non-interactive use (visible to your other processes)\n  \
                  DIARY_PAGER         pager for long output (default: less -FRX; set to `cat` to disable)\n  \
                  DIARY_SCRATCH_DIR   explicit memory-backed directory for plaintext while editing\n  \
                  NO_COLOR            disable colours"
)]
pub struct Cli {
    /// Diary directory [default: $DIARY_DIR, the directory chosen at `init`, or ~/diary]
    #[arg(short, long, global = true, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Create a new encrypted diary
    Init {
        /// Import a folder of dated .md files after creating the diary
        #[arg(long, value_name = "DIR")]
        import: Option<PathBuf>,
        /// How dates are written in the imported file names (see `diary import --help`)
        #[arg(long, value_name = "FORMAT", requires = "import", value_parser = name_format, default_value = "yyyy-mm-dd")]
        name_format: NameFormat,
    },
    /// Write or edit an entry in $EDITOR (default: today)
    #[command(visible_alias = "e")]
    Edit { date: Option<String> },
    /// Print an entry (default: today)
    Show {
        date: Option<String>,
        /// Print the stored Markdown exactly, including front matter
        #[arg(long)]
        raw: bool,
    },
    /// List entries, newest first
    #[command(visible_alias = "ls")]
    List {
        #[command(flatten)]
        range: Range,
        /// Oldest first
        #[arg(long)]
        oldest: bool,
        /// Show at most N entries
        #[arg(short = 'n', long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Print complete entries one after another, oldest first; give a query
    /// to read only the entries that match it
    #[command(visible_alias = "dump", after_help = READ_HELP)]
    Read {
        /// Only entries matching this search (same syntax as `diary search`)
        #[arg(num_args = 0..)]
        query: Vec<String>,
        /// Matching strategy for the query
        #[arg(short, long, value_enum, default_value_t = Mode::Text)]
        mode: Mode,
        #[command(flatten)]
        range: Range,
        /// Newest first
        #[arg(long)]
        newest: bool,
        /// Print at most N entries [default: all; 20 for semantic or hybrid queries]
        #[arg(short = 'n', long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Search entries
    #[command(visible_alias = "s", after_help = SEARCH_HELP)]
    Search {
        /// Search terms (inline filters such as from:2023 or year:2024 are allowed)
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// Matching strategy
        #[arg(short, long, value_enum, default_value_t = Mode::Text)]
        mode: Mode,
        #[command(flatten)]
        range: Range,
        /// Result order
        #[arg(long, value_enum, default_value_t = Sort::Relevance)]
        sort: Sort,
        /// Show at most N entries
        #[arg(short = 'n', long, value_name = "N", default_value_t = 20)]
        limit: usize,
    },
    /// Entries similar to the given one (default: today)
    Related {
        date: Option<String>,
        #[arg(short = 'n', long, value_name = "N", default_value_t = 10)]
        limit: usize,
    },
    /// Entries written on this day in earlier years
    #[command(name = "on-this-day", visible_alias = "otd")]
    OnThisDay { date: Option<String> },
    /// Print a random past entry
    Random,
    /// Writing statistics, streaks and a yearly heatmap
    Stats {
        /// Year for the heatmap and monthly breakdown [default: this year]
        year: Option<i32>,
    },
    /// Recurring topics found across entries
    Topics {
        /// List every entry of topic N (as numbered in the overview)
        #[arg(long, value_name = "N")]
        show: Option<usize>,
    },
    /// Import a folder of dated .md files (YYYY-MM-DD.md unless --name-format says otherwise)
    #[command(after_help = IMPORT_HELP)]
    Import {
        source: PathBuf,
        /// How dates are written in the file names, e.g. dd-mm-yy or mm.dd.yyyy
        #[arg(long, value_name = "FORMAT", value_parser = name_format, default_value = "yyyy-mm-dd")]
        name_format: NameFormat,
        /// Replace existing entries whose content differs (default: skip them)
        #[arg(long)]
        replace: bool,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Export entries as plaintext Markdown (existing files are never overwritten)
    Export {
        dest: PathBuf,
        /// Write YYYY-MM-DD.md files side by side instead of YYYY/MM/ folders
        #[arg(long)]
        flat: bool,
        /// Export only this entry
        #[arg(long, value_name = "DATE")]
        date: Option<String>,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Copy the encrypted entries plus recovery tools into DEST/diary-backup-<time>
    Backup { dest: PathBuf },
    /// Diary location, entry counts, cache and problem report
    Status,
    /// Rebuild the search index and embeddings from the entries
    Rebuild,
    /// Show or change semantic search (the optional local embedding model)
    Semantic {
        #[arg(value_enum)]
        state: Option<OnOff>,
        /// Don't ask for confirmation before downloading the model
        #[arg(short, long)]
        yes: bool,
    },
}

const IMPORT_HELP: &str = "Imports the .md files directly inside SOURCE (not subfolders) whose names are dates.\n\
    Files are only read, never changed. You see what will happen and confirm before anything is written.\n\n\
    NAME FORMAT: yyyy or yy, mm and dd with any separators; each number must have exactly that many digits.\n  \
    yyyy-mm-dd   2021-04-03.md (default)\n  \
    dd-mm-yy     03-04-21.md\n  \
    mm.dd.yyyy   04.03.2021.md\n  \
    yyyymmdd     20210403.md\n\
    Two-digit years 00-69 mean 2000-2069; 70-99 mean 1970-1999.";

fn name_format(s: &str) -> Result<NameFormat, String> {
    NameFormat::parse(s).map_err(|e| format!("{e:#}"))
}

const SEARCH_HELP: &str = "QUERY SYNTAX (text mode):\n  \
    words          entries containing all words (stemmed: walk ~ walking)\n  \
    \"a phrase\"     exact phrase\n  \
    garden*        prefix\n  \
    a OR b, NOT c  boolean operators\n  \
    from:2023 to:2024-06 year:2022   date filters (also --from/--to/--year)\n\n\
    Modes: text (default), semantic (by meaning), hybrid (both), regex.\n\n\
    To read every matching entry in full, in date order: diary read QUERY";

const READ_HELP: &str = "EXAMPLES:\n  \
    diary read                          every entry, oldest first\n  \
    diary read --year 2025 --newest     one year, newest first\n  \
    diary read sourdough                every entry mentioning sourdough, words highlighted\n  \
    diary read -m regex '\\d+:\\d\\d'      entries matching a regular expression";

#[derive(Args, Debug, Default, Clone)]
pub struct Range {
    /// Only entries on or after this date (YYYY, YYYY-MM or YYYY-MM-DD)
    #[arg(long, value_name = "DATE")]
    pub from: Option<String>,
    /// Only entries on or before this date (YYYY, YYYY-MM or YYYY-MM-DD)
    #[arg(long, value_name = "DATE")]
    pub to: Option<String>,
    /// Only entries from this year
    #[arg(long, value_name = "YEAR")]
    pub year: Option<i32>,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Text,
    Semantic,
    Hybrid,
    Regex,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Relevance,
    Newest,
    Oldest,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnOff {
    On,
    Off,
}

/// Entry point used by `main`.
pub fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("{} {e:#}", term::bad("diary:"));
        std::process::exit(1);
    }
}

pub fn run(cli: Cli) -> Result<()> {
    let explicit_dir = cli.dir.is_some();
    let dir = crate::settings::resolve_diary_dir(cli.dir);
    let today = Local::now().date_naive();
    let day = |s: &Option<String>| -> Result<NaiveDate> {
        match s {
            None => Ok(today),
            Some(s) => parse_day(s, today),
        }
    };
    use commands as c;
    match cli.command {
        None => c::default_edit(&dir, explicit_dir, today),
        Some(Cmd::Init { import, name_format }) => {
            c::init(&dir, explicit_dir, import.as_deref().map(|p| (p, &name_format))).map(drop)
        }
        Some(Cmd::Edit { date }) => c::edit(&dir, day(&date)?),
        Some(Cmd::Show { date, raw }) => c::show(&dir, day(&date)?, raw),
        Some(Cmd::List { range, oldest, limit }) => c::list(&dir, &range, oldest, limit),
        Some(Cmd::Read { query, mode, range, newest, limit }) => c::read(&dir, &query.join(" "), mode, &range, newest, limit),
        Some(Cmd::Search { query, mode, range, sort, limit }) => c::search(&dir, &query.join(" "), mode, &range, sort, limit),
        Some(Cmd::Related { date, limit }) => c::related(&dir, day(&date)?, limit),
        Some(Cmd::OnThisDay { date }) => c::on_this_day(&dir, day(&date)?),
        Some(Cmd::Random) => c::random(&dir, today),
        Some(Cmd::Stats { year }) => c::stats(&dir, today, year),
        Some(Cmd::Topics { show }) => c::topics(&dir, show),
        Some(Cmd::Import { source, name_format, replace, yes }) => c::import(&dir, &source, &name_format, replace, yes),
        Some(Cmd::Export { dest, flat, date, yes }) => {
            let date = date.map(|d| parse_day(&d, today)).transpose()?;
            c::export(&dir, &dest, flat, date, yes)
        }
        Some(Cmd::Backup { dest }) => c::backup(&dir, &dest),
        Some(Cmd::Status) => c::status_cmd(&dir),
        Some(Cmd::Rebuild) => c::rebuild(&dir),
        Some(Cmd::Semantic { state, yes }) => c::semantic(&dir, state, yes),
    }
}

/// Parse a day: `YYYY-MM-DD`, `MM-DD` (this year), `today`, `yesterday`, or a
/// weekday name (the most recent such day before today).
pub fn parse_day(s: &str, today: NaiveDate) -> Result<NaiveDate> {
    let t = s.trim().to_lowercase();
    match t.as_str() {
        "today" | "now" => return Ok(today),
        "yesterday" => return Ok(today.pred_opt().unwrap_or(today)),
        _ => {}
    }
    if let Ok(d) = NaiveDate::parse_from_str(&t, "%Y-%m-%d") {
        return Ok(d);
    }
    if let Ok(d) = NaiveDate::parse_from_str(&format!("{}-{t}", today.year()), "%Y-%m-%d") {
        return Ok(d);
    }
    if let Ok(wd) = t.parse::<Weekday>() {
        let mut d = today.pred_opt().unwrap_or(today);
        while d.weekday() != wd {
            d = d.pred_opt().unwrap_or(d);
        }
        return Ok(d);
    }
    bail!("'{s}' is not a date (use YYYY-MM-DD, MM-DD, today, yesterday or a weekday)")
}

// ----- opening the diary -----------------------------------------------------

/// An unlocked diary for the duration of one command.
pub struct Opened {
    pub session: Session,
    /// Held while we may write; `None` when another process (e.g. an open
    /// editor) holds the lock and this command only reads.
    lock: Option<DirLock>,
}

impl Opened {
    pub fn writable(&self) -> bool {
        self.lock.is_some()
    }

    /// Write back changed caches (if we hold the lock) and forget all keys.
    pub fn close(self) -> Result<()> {
        let Opened { mut session, lock } = self;
        if lock.is_none() {
            // Read-only: discard cache changes; the writer will reconcile.
            session.mark_clean();
        }
        let r = session.close();
        drop(lock);
        r
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

pub fn missing_diary(dir: &Path) -> anyhow::Error {
    anyhow::anyhow!("no diary at {} — create one with `diary init` (or pass --dir)", dir.display())
}

/// The password from `$DIARY_PASSWORD`, or prompted on the terminal.
fn password_source() -> Option<Zeroizing<String>> {
    std::env::var("DIARY_PASSWORD").ok().filter(|p| !p.is_empty()).map(Zeroizing::new)
}

pub fn open(dir: &Path, access: Access) -> Result<Opened> {
    let storage = Storage::new(dir);
    if !storage.exists() {
        return Err(missing_diary(dir));
    }
    let lock = match storage.lock() {
        Ok(l) => Some(l),
        Err(_) if access == Access::Write => {
            bail!("the diary is in use by another diary process (is an entry open in another terminal?)")
        }
        Err(_) => None,
    };
    let vault = unlock(&storage)?;
    let session = Session::open(vault)?;
    for n in &session.notices {
        eprintln!("{} {n}", term::warn("note:"));
    }
    Ok(Opened { session, lock })
}

fn unlock(storage: &Storage) -> Result<Vault> {
    if let Some(pw) = password_source() {
        return match Vault::unlock(storage.clone(), &pw) {
            Ok(v) => Ok(v),
            Err(UnlockError::WrongPassword) => bail!("incorrect password (from DIARY_PASSWORD)"),
            Err(e) => Err(e.into()),
        };
    }
    if !term::interactive() {
        bail!("a password is needed: run in a terminal or set DIARY_PASSWORD");
    }
    for attempt in 1..=3 {
        let pw = term::password("Password: ")?;
        match Vault::unlock(storage.clone(), &pw) {
            Ok(v) => return Ok(v),
            Err(UnlockError::WrongPassword) if attempt < 3 => eprintln!("{}", term::bad("Incorrect password, try again.")),
            Err(UnlockError::WrongPassword) => bail!("incorrect password"),
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!()
}

/// Ask for a new password twice (or take `$DIARY_PASSWORD`).
fn new_password() -> Result<Zeroizing<String>> {
    if let Some(pw) = password_source() {
        return Ok(pw);
    }
    if !term::interactive() {
        bail!("a password is needed: run in a terminal or set DIARY_PASSWORD");
    }
    eprintln!("Choose a password. It encrypts every entry and {}.", term::bold("cannot be recovered if forgotten"));
    loop {
        let a = term::password("New password: ")?;
        if a.is_empty() {
            eprintln!("{}", term::bad("The password can't be empty."));
            continue;
        }
        if a.chars().count() < 8 {
            eprintln!("{}", term::warn("That is short; a long passphrase is much stronger."));
        }
        let b = term::password("Repeat password: ")?;
        if a == b {
            return Ok(a);
        }
        eprintln!("{}", term::bad("The passwords didn't match, try again."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_parsing() {
        let today: NaiveDate = "2026-12-03".parse().unwrap(); // a Thursday
        assert_eq!(parse_day("today", today).unwrap(), today);
        assert_eq!(parse_day("Yesterday", today).unwrap().to_string(), "2026-12-02");
        assert_eq!(parse_day("2024-02-29", today).unwrap().to_string(), "2024-02-29");
        assert_eq!(parse_day("06-14", today).unwrap().to_string(), "2026-06-14");
        assert_eq!(parse_day("monday", today).unwrap().to_string(), "2026-11-30");
        assert_eq!(parse_day("thu", today).unwrap().to_string(), "2026-11-26", "a week ago, not today");
        assert!(parse_day("2023-02-29", today).is_err());
        assert!(parse_day("soon", today).is_err());
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
