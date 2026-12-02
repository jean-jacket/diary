//! End-to-end tests of the `diary` binary. Every test uses its own temporary
//! diary, config directory and scratch directory; the password comes from
//! `DIARY_PASSWORD` and the "editor" is a small shell script.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use diary::storage::Storage;

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("scratch")).unwrap();
        Env { tmp }
    }
    fn dir(&self) -> PathBuf {
        self.tmp.path().join("diary")
    }
    fn path(&self, p: &str) -> PathBuf {
        self.tmp.path().join(p)
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_diary"));
        c.args(args)
            .env("DIARY_DIR", self.dir())
            .env("DIARY_PASSWORD", PASSWORD)
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("DIARY_SCRATCH_DIR", self.path("scratch"))
            .env("NO_COLOR", "1")
            .env("EDITOR", "true")
            .env_remove("VISUAL")
            .stdin(std::process::Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    /// Run and expect success; returns stdout.
    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?} failed: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
    /// Run and expect failure; returns stderr.
    fn fails(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(!o.status.success(), "{args:?} unexpectedly succeeded");
        String::from_utf8(o.stderr).unwrap()
    }
    /// An "editor" that appends `text` to the file it is given.
    fn editor(&self, name: &str, text: &str) -> PathBuf {
        let p = self.path(name);
        std::fs::write(&p, format!("#!/bin/sh\nprintf '%s\\n' '{text}' >> \"$1\"\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }
}

/// An empty diary as `diary init` leaves it: with an encrypted cache, so the
/// password can be verified before any entry exists.
fn new_diary(dir: &Path) -> diary::vault::Vault {
    let mut s = diary::session::Session::open(new_vault(dir)).unwrap();
    s.mark_dirty();
    s.close().unwrap();
    diary::vault::Vault::unlock(Storage::new(dir), PASSWORD).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn scratch_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

#[test]
fn bare_command_edits_today_and_quits_with_the_editor() {
    let env = Env::new();
    new_diary(&env.dir());
    let today = chrono::Local::now().date_naive().to_string();

    // Leaving the template untouched creates nothing.
    let o = env.run(&[]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("no entry created"));
    assert!(env.fails(&["show"]).contains("no entry for"));

    let ed = env.editor("ed.sh", "Rode the ferry to the island.");
    let o = env.cmd(&[]).env("EDITOR", &ed).output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("Saved"), "{}", stderr(&o));
    let shown = env.ok(&["show"]);
    assert!(shown.contains("Rode the ferry"), "{shown}");
    assert!(env.ok(&["show", &today, "--raw"]).starts_with("# "), "template heading kept");
    assert!(scratch_is_empty(&env.path("scratch")), "plaintext removed after editing");

    // Editing a past day by name, then an unchanged re-edit.
    let ed2 = env.editor("ed2.sh", "Yesterday, belatedly.");
    let o = env.cmd(&["edit", "yesterday"]).env("EDITOR", &ed2).output().unwrap();
    assert!(o.status.success());
    assert!(env.ok(&["show", "yesterday"]).contains("belatedly"));
    assert!(stderr(&env.run(&["edit", "yesterday"])).contains("No changes"));
}

#[test]
fn reading_commands_on_sample_diary() {
    let env = Env::new();
    sample_vault(&env.dir());

    let list = env.ok(&["list", "--year", "2024", "-n", "5"]);
    assert!(list.contains("December 2024"), "{list}");
    assert!(list.contains("more (use -n"), "{list}");
    assert_eq!(list.lines().filter(|l| l.starts_with("2024-")).count(), 5);

    let s = env.ok(&["search", "sourdough", "-n", "3", "--sort", "newest"]);
    assert!(s.lines().next().unwrap().contains("entries match “sourdough”"), "{s}");
    assert!(s.to_lowercase().contains("sourdough"));
    let dated: Vec<&str> = s.lines().filter(|l| l.starts_with("20")).collect();
    assert_eq!(dated.len(), 3);
    assert!(dated[0] > dated[1], "newest first");

    let s = env.ok(&["search", "half", "marathon", "--from", "2024", "--to", "2024"]);
    assert!(s.lines().filter(|l| l.starts_with("20")).all(|l| l.starts_with("2024-")), "{s}");
    assert!(env.ok(&["search", "-m", "regex", r"\d+:\d\d"]).contains("match"));
    assert!(env.ok(&["search", "-m", "semantic", "baking bread"]).contains("closest"));
    assert!(env.ok(&["search", "-m", "hybrid", "baking bread"]).contains("closest"));

    let shown = env.ok(&["show", "2024-02-29"]);
    assert!(shown.starts_with("Thursday, 29 February 2024"), "{shown}");

    let rel = env.ok(&["related", "2024-02-29", "-n", "4"]);
    assert_eq!(rel.lines().filter(|l| l.contains('%')).count(), 4, "{rel}");

    let otd = env.ok(&["on-this-day", "2024-11-03"]);
    assert!(otd.contains("2023-11-03") || otd.contains("Nothing written"), "{otd}");

    let stats = env.ok(&["stats", "2024"]);
    for needle in ["Entries", "Longest streak", "Mon", "Words per month, 2024", "Entries by weekday", "Years"] {
        assert!(stats.contains(needle), "missing {needle}: {stats}");
    }
    let topics = env.ok(&["topics"]);
    assert!(topics.contains(" 1.") && topics.contains("entries"), "{topics}");
    assert!(env.ok(&["topics", "--show", "1"]).lines().filter(|l| l.starts_with("20")).count() > 3);
    assert!(env.ok(&["random"]).contains(" ago"));
    let status = env.ok(&["status"]);
    assert!(status.contains("Entries") && status.contains("637"), "{status}");
}

#[test]
fn reading_whole_entries_in_order() {
    let env = Env::new();
    let v = new_diary(&env.dir());
    v.write_entry(d("2025-03-03"), "# Third\n\nThe kite finally flew.\n").unwrap();
    v.write_entry(d("2025-03-01"), "# First\n\nBought a kite.\n").unwrap();
    v.write_entry(d("2025-03-02"), "# Second\n\nNo wind at all.\n").unwrap();
    v.write_entry(d("2025-03-04"), "\n\n").unwrap(); // blank
    v.write_entry(d("2025-04-01"), "---\nmood: windy\n---\n\nAnother kite day.\n").unwrap();
    drop(v);
    let pos = |out: &str, needle: &str| out.find(needle).unwrap_or_else(|| panic!("{needle} missing: {out}"));

    // `read` prints every entry in full, oldest first, skipping empty ones.
    let all = env.ok(&["read"]);
    assert!(pos(&all, "Bought a kite.") < pos(&all, "No wind at all.") && pos(&all, "No wind") < pos(&all, "finally flew"));
    assert!(all.starts_with("Saturday, 1 March 2025"), "{all}");
    assert!(!all.contains("4 March"), "empty entries skipped: {all}");
    assert!(!all.contains("mood: windy"), "front matter hidden: {all}");
    assert_eq!(all.matches('─').count() / 72, 3, "a rule between entries: {all}");

    let newest = env.ok(&["dump", "--to", "2025-03", "--newest", "-n", "2"]);
    assert!(pos(&newest, "finally flew") < pos(&newest, "No wind"), "{newest}");
    assert!(!newest.contains("Bought") && newest.contains("1 more"), "{newest}");

    // `read QUERY` prints whole matching entries, oldest first.
    let found = env.ok(&["read", "kite"]);
    assert!(found.starts_with("3 entries match"), "{found}");
    assert!(pos(&found, "Bought a kite.") < pos(&found, "finally flew") && pos(&found, "flew") < pos(&found, "Another kite"));
    assert!(found.contains("# First") && !found.contains("No wind"), "{found}");
    let newest = env.ok(&["read", "kite", "--newest", "-n", "1"]);
    assert!(newest.contains("Another kite day.") && !newest.contains("Bought") && newest.contains("2 more"), "{newest}");
    let dated = env.ok(&["read", "kite", "--to", "2025-03"]);
    assert!(dated.starts_with("2 entries match") && !dated.contains("Another kite"), "{dated}");
    assert!(env.ok(&["read", "-m", "regex", "fl[eo]w"]).contains("The kite finally flew."));
    assert!(env.ok(&["read", "zeppelin"]).starts_with("0 entries match"));
    assert!(env.ok(&["search", "kite"]).contains("diary read"), "search points to read");
    assert!(!env.fails(&["search", "-f", "kite"]).is_empty(), "no --full on search");
}

#[test]
fn importing_files_with_other_date_formats() {
    let env = Env::new();
    new_diary(&env.dir());
    let src = env.path("old-diary");
    std::fs::create_dir_all(&src).unwrap();
    for (name, text) in [
        ("03-04-21.md", "Planted the tomatoes.\n"),
        ("29-02-24.md", "Leap day walk.\n"),
        ("31-12-99.md", "Party like it's 1999.\n"),
        ("31-02-21.md", "Not a real day.\n"),
        ("shopping.md", "eggs, flour\n"),
    ] {
        std::fs::write(src.join(name), text).unwrap();
    }
    let src_s = src.to_str().unwrap();

    // With the default format nothing matches, and the output says why.
    let o = env.run(&["import", src_s, "--yes"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("Found 0 dated files named yyyy-mm-dd"), "{err}");
    assert!(err.contains("5 other .md files don't match") && err.contains("--name-format"), "{err}");

    let o = env.run(&["import", src_s, "--name-format", "dd-mm-yy", "--yes"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("Found 3 dated files named dd-mm-yy"), "{err}");
    assert!(err.contains("e.g. 03-04-21.md → Saturday, 3 April 2021"), "{err}");
    assert!(err.contains("dates from Friday, 31 December 1999 to Thursday, 29 February 2024"), "{err}");
    assert!(err.contains("31-02-21.md: not a real date"), "{err}");
    assert!(err.contains("1 other .md file ignored (shopping.md)"), "{err}");
    assert!(err.contains("Imported 3 entries"), "{err}");
    assert!(env.ok(&["show", "2021-04-03"]).contains("Planted the tomatoes."));
    assert!(env.ok(&["show", "1999-12-31"]).contains("1999"));
    assert_eq!(std::fs::read_to_string(src.join("03-04-21.md")).unwrap(), "Planted the tomatoes.\n", "sources untouched");

    assert!(env.fails(&["import", src_s, "--name-format", "dd-mon-yy"]).contains("use yyyy or yy, mm and dd"));
    assert!(env.fails(&["init", "--name-format", "dd-mm-yy"]).contains("--import"), "only meaningful with --import");
}

#[test]
fn import_export_and_backup_need_confirmation_and_never_overwrite() {
    let env = Env::new();
    new_diary(&env.dir());
    let fixtures = sample_fixtures();
    let src = fixtures.to_str().unwrap();

    assert!(env.fails(&["import", src]).contains("--yes"), "no silent import");
    let o = env.run(&["import", src, "--yes"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("Imported 637 entries"), "{}", stderr(&o));
    assert!(stderr(&env.run(&["import", src, "--yes"])).contains("Nothing to import"));

    let out = env.path("export");
    let out_s = out.to_str().unwrap();
    assert!(env.fails(&["export", out_s]).contains("--yes"), "plaintext export needs confirmation");
    assert!(!out.exists());
    env.ok(&["export", out_s, "--yes", "--flat"]);
    let n = std::fs::read_dir(&out).unwrap().count();
    assert_eq!(n, 637);
    // A user's edit to an exported file survives a second export.
    let one = out.join("2024-02-29.md");
    std::fs::write(&one, "my own notes").unwrap();
    let o = env.run(&["export", out_s, "--yes", "--flat"]);
    assert!(stderr(&o).contains("already existed"));
    assert_eq!(std::fs::read_to_string(&one).unwrap(), "my own notes");
    // Single entry export into a fresh directory.
    env.ok(&["export", env.path("one").to_str().unwrap(), "--yes", "--date", "2024-02-29"]);
    assert!(env.path("one/2024-02-29.md").exists());

    // Backups need no password and contain only encrypted entries.
    let o = env.cmd(&["backup", env.path("bk").to_str().unwrap()]).env_remove("DIARY_PASSWORD").output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let bk = std::fs::read_dir(env.path("bk")).unwrap().next().unwrap().unwrap().path();
    assert!(bk.join("recover.py").exists() && bk.join("FORMAT.md").exists());
    assert!(bk.join("entries/2024/02/2024-02-29.enc").exists());
}

#[test]
fn errors_are_clear() {
    let env = Env::new();
    assert!(env.fails(&["list"]).contains("diary init"), "missing diary");
    new_diary(&env.dir());
    let o = env.cmd(&["list"]).env("DIARY_PASSWORD", "wrong").output().unwrap();
    assert!(!o.status.success());
    assert!(stderr(&o).contains("incorrect password"));
    let o = env.cmd(&["list"]).env_remove("DIARY_PASSWORD").output().unwrap();
    assert!(stderr(&o).contains("password is needed"), "no terminal, no password: {}", stderr(&o));
    assert!(env.fails(&["show", "2023-02-30"]).contains("not a date"));
    assert!(env.fails(&["init"]).contains("already contains a diary"));
    std::fs::create_dir_all(env.path("busy")).unwrap();
    std::fs::write(env.path("busy/notes.txt"), "x").unwrap();
    assert!(env.fails(&["--dir", env.path("busy").to_str().unwrap(), "init"]).contains("not empty"));
}

#[test]
fn init_creates_a_diary_and_remembers_its_location() {
    let env = Env::new();
    let dir = env.path("elsewhere");
    let o = env.cmd(&["--dir", dir.to_str().unwrap(), "init"]).env_remove("DIARY_DIR").output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(Storage::new(&dir).exists());
    let cfg = std::fs::read_to_string(env.path("config/diary/config.json")).unwrap();
    assert!(cfg.contains("elsewhere"), "{cfg}");
    // Later commands find it without --dir, and the password is verifiable
    // before any entry exists.
    let o = env.cmd(&["list"]).env_remove("DIARY_DIR").output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let o = env.cmd(&["list"]).env_remove("DIARY_DIR").env("DIARY_PASSWORD", "wrong").output().unwrap();
    assert!(!o.status.success());
}

#[test]
fn reading_works_while_another_process_holds_the_diary() {
    let env = Env::new();
    let v = new_diary(&env.dir());
    v.write_entry(d("2025-03-01"), "Busy day.").unwrap();
    let lock = v.storage.lock().unwrap(); // as if an entry were open in an editor
    assert!(env.ok(&["list"]).contains("2025-03-01"));
    assert!(env.fails(&["edit"]).contains("in use"));
    assert!(env.fails(&["rebuild"]).contains("in use"));
    drop(lock);
    env.ok(&["edit"]);
}
