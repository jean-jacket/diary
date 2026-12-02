# diary

A local-first, encrypted diary for the command line.

One Markdown file per day, each encrypted with AES-256-GCM and stored as
`entries/YYYY/MM/YYYY-MM-DD.enc`. Run `diary` and today's entry opens in your
`$EDITOR`; quit the editor and you're done. Everything else — listing, full-text
and semantic search, related entries, topics, statistics with a contribution
heatmap, import/export — is a subcommand.

**The application is disposable; the diary is not.** Every file is
self-describing, and the diary can be decrypted with a ~150-line Python script
(`scripts/recover.py`) or by hand using [`FORMAT.md`](FORMAT.md).

```text
$ diary search sourdough -n 2
65 entries match “sourdough” · text

2025-11-28 Fri  641w
    …Fed the sourdough starter (her name is Doughlores) and she doubled in four hours…

2025-11-08 Sat  102w
    …Finally a proper ear on the sourdough! Open crumb, crackling crust…

$ diary stats
Entries           556
Current streak    4 days
…
2026  254 entries
    Jan Feb Mar  Apr May  Jun Jul Aug  Sep Oct Nov  Dec
Mon  ░░░▒▒··▒▓····█▓▓▒░··▓░··▓░·▒▓░·▓░▒··░▒░░·░░░░░··
…
```

To try it on fictional data, build a git-ignored sandbox (password `sandbox`):

```sh
python3 scripts/generate_fixtures.py sandbox/source --start 2024-12-01 --end 2026-11-30 --seed 42 --noise
cargo run --release --example sandbox -- sandbox/source sandbox/diary
./target/release/diary --dir sandbox/diary list
```

## Build, run, test

Requirements: Rust ≥ 1.89 (developed with 1.100), a C compiler (SQLite and
oniguruma are compiled from source). macOS on Apple Silicon is the primary
target; Linux works too.

```sh
cargo build --release                      # ./target/release/diary (≈27 MB, includes ONNX Runtime)
cargo build --release --no-default-features   # ≈5 MB, without the neural embedding model
cp target/release/diary ~/.local/bin/       # or anywhere on your PATH
diary init                                  # create ~/diary (asks for a password twice)
diary --dir ~/Documents/journal init --import ~/old-notes   # elsewhere, importing YYYY-MM-DD.md files
diary import ~/old-notes --name-format dd-mm-yy             # files named like 03-04-21.md
```

Running plain `diary` before a diary exists offers to create one. A diary
created with `--dir` is remembered (in `~/.config/diary/config.json`) so later
commands don't need the flag. Nothing is created anywhere without your say-so.

Environment: `EDITOR`/`VISUAL` (editor), `DIARY_DIR` (default directory),
`DIARY_PASSWORD` (non-interactive use and scripts; note that environment
variables are visible to your other processes), `DIARY_PAGER` (default
`less -FRX`; `cat` disables paging), `DIARY_SCRATCH_DIR` (explicit scratch
directory for plaintext while editing — see below), `NO_COLOR`.

### Tests

```sh
cargo test                                         # unit + integration + CLI tests (no network)
python3 -m venv .venv && .venv/bin/pip install cryptography   # enables the Python recovery tests
cargo test --test recovery                         # Python decrypts Rust-written files
cargo test --test indexing -- --ignored model_inference        # optional: real local model (downloads it)
```

All tests use temporary directories and the fictional fixtures in
`tests/fixtures/sample` (≈640 entries, Nov 2022 – Feb 2025, including leap day
and year boundaries). The recovery tests look for `$DIARY_TEST_PYTHON`, then
`.venv/bin/python`, then `python3`, and are skipped with a message if the
`cryptography` package is missing.

### Synthetic data and benchmarks

```sh
python3 scripts/generate_fixtures.py target/fixtures/large            # ≈10 years, fictional
python3 scripts/generate_fixtures.py /tmp/noisy --noise --start 2024-01-01 --end 2024-03-01
cargo run --release --example bench -- target/fixtures/large
DIARY_BENCH_MODEL=1 cargo run --release --example bench -- target/fixtures/large   # + neural model
```

Results on an Apple Silicon laptop, 10 years / 2,843 entries / 515k words:

| Operation | Time |
|---|---|
| scrypt key derivation (N=2¹⁷, r=8, p=1) | 280 ms |
| bulk import (encrypt + atomic write + F_FULLFSYNC) | 6.2 ms/entry (≈18 s total) |
| unlock: scan headers + derive key | 400 ms |
| cold start: decrypt and index everything | 225 ms |
| warm start: unlock + load encrypted caches | 420 ms |
| incremental sync after 10 external edits | 80 ms |
| full-text queries (phrase, prefix, boolean, date filter) | 2–9 ms |
| brute-force cosine search over 4.5k chunks | 2 ms |
| related entries | 1 ms |
| topic clustering (k-means, 14 topics) | 450 ms |
| render the yearly heatmap | < 1 ms |
| caches on disk | 5.3 MB search, 9.4 MB vectors (lexical) |

Everything is in memory with straightforward algorithms; nothing here
justified a vector database, ANN index or async runtime.

## Using it

Every command asks for the password (three attempts), does its job and exits.

| Command | What it does |
|---|---|
| `diary` | write today's entry in `$EDITOR`; returns when the editor quits |
| `diary edit [DATE]` | write or edit another day (`e` for short) |
| `diary show [DATE] [--raw]` | print an entry (`--raw`: exact stored Markdown incl. front matter) |
| `diary list [--year Y] [--from D] [--to D] [-n N] [--oldest]` | entries grouped by month, with word counts and a preview (`ls`) |
| `diary read [QUERY…] [-m MODE] [--year Y] [--from D] [--to D] [--newest] [-n N]` | print whole entries one after another, oldest first; with a query, only the matching entries, search words highlighted (`dump`) |
| `diary search QUERY… [-m text\|semantic\|hybrid\|regex] [--sort newest] [-n N]` | search with highlighted passages (`s`) |
| `diary related [DATE]` | the most similar entries |
| `diary on-this-day [DATE]` | the same day in earlier years (`otd`) |
| `diary random` | a random entry from more than a month ago |
| `diary stats [YEAR]` | totals, streaks, heatmap, words per month, weekdays, years, longest entries |
| `diary topics [--show N]` | recurring topics with per-year counts; `--show` lists a topic's entries |
| `diary import DIR [--name-format dd-mm-yy] [--replace] [-y]` | import dated `.md` files, `YYYY-MM-DD.md` by default (previewed; asks first) |
| `diary export DIR [--flat] [--date D] [-y]` | plaintext Markdown export (asks first; never overwrites) |
| `diary backup DIR` | copy the encrypted entries plus `FORMAT.md`/`recover.py` (no password needed) |
| `diary status` | location, counts, caches, unreadable or misplaced files |
| `diary rebuild` | rebuild the search index and embeddings |
| `diary semantic [on\|off]` | explain / enable the local embedding model (asks before downloading) |

`DATE` is `YYYY-MM-DD`, `MM-DD` (this year), `today`, `yesterday` or a weekday
name (`monday` = the most recent Monday). Long output goes through a pager when
stdout is a terminal, and is plain text when piped.

Text search accepts plain words (stemmed, all must match), `"phrases"`,
`prefix*`, `AND`/`OR`/`NOT`, and inline date filters: `from:2021`, `to:2022-06`,
`year:2023` (or `--from`/`--to`/`--year`). Invalid FTS5 syntax falls back to a
plain-word search instead of showing database errors.

While an entry is open in the editor, other `diary` commands in another terminal
can still read (list, search, show…); commands that change the diary wait their
turn and say so.

## Architecture

```text
src/
├── crypto.rs        container format: header parse/render, scrypt, AES-GCM, key ring
├── storage.rs       the only place that maps dates ↔ paths; discovery; atomic writes; advisory lock
├── vault.rs         unlocked diary = storage + keys; every encrypted read/write goes through here
├── entry.rs         optional front matter, word counts, plain text, paragraph-aware chunking
├── editor.rs        RAM-backed scratch space, $EDITOR launch, directory watcher + sync
├── import.rs        file-name date formats, validate, plan (new/identical/conflict), run (cancellable, resumable)
├── export.rs        Markdown export (never overwrites), encrypted backups
├── insights.rs      streaks, heatmap geometry, statistics (pure functions)
├── session.rs       unlocked state: search index, metadata, embeddings; persistence
├── settings.rs      optional preferences (never needed for recovery)
├── search/
│   ├── fulltext.rs  in-memory SQLite FTS5 (porter + unicode61), serialised into the encrypted cache
│   ├── semantic.rs  embedders, vector cache, cosine search, related entries, k-means topics
│   └── hybrid.rs    reciprocal rank fusion
└── cli/
    ├── mod.rs       argument parsing (clap), date parsing, unlock, locking
    ├── commands.rs  one function per command; output formatting, heatmap
    └── term.rs      ANSI colours, no-echo password prompt, pager, progress, signals
```

The library has no terminal dependency in its core; the CLI is a thin layer
tested end to end by running the binary (`tests/cli.rs`).

### Significant decisions

* **Canonical data is only `entries/`.** The SQLite database and the vector
  cache are derived, encrypted with the same container, and rebuilt automatically
  when missing, damaged or incompatible (the app tells you it did so). This is an
  automatic rebuild rather than a prompt because the rebuild is fast and the
  application cannot show anything meaningful without an index.
* **Change detection without decrypting.** An entry's fingerprint is its header
  nonce plus file size. Every write uses a fresh random nonce, so any rewrite
  changes the fingerprint; unchanged files are never decrypted at startup.
* **One key per session.** Keys are derived once per distinct (salt, scrypt
  parameters) found in the diary; the password is wiped immediately afterwards.
  The first readable file verifies the password. A new diary writes its (empty)
  encrypted search cache immediately so the password can be verified on the next
  launch even before the first entry.
* **Unreadable entries are sacred.** A file that fails authentication is listed
  by `diary status`, shown as unreadable in `diary list`, counted as written
  for streaks, and never overwritten, re-encrypted, imported over or deleted.
* **No metadata outside the text.** Everything about an entry is in its
  Markdown. Optional front matter you write yourself (`mood: tired`) is kept as
  written and searchable, but hidden by `show` and left out of word counts and
  embeddings.
* **Semantic search is layered.** Two embedders implement one trait:
  * built-in *lexical* hashed bag-of-words vectors (no download, deterministic,
    used by the tests) — related entries and topics work out of the box;
  * the local neural model `Xenova/bge-small-en-v1.5` via `fastembed`/ONNX
    Runtime, downloaded once into `cache/models/` **only after** the user opts in
    with `diary semantic on`. Inference is local; text never leaves the machine.
  The cache records model id, dimensionality and chunking strategy (paragraph-
  aware, ≈256 tokens, below the model's 512-token limit) and is rebuilt when any
  of them changes. Only entries with changed fingerprints are re-embedded, and
  only when a command needs vectors (semantic/hybrid search, related, topics),
  so writing an entry never waits for the model.
* **Topics** are spherical k-means over entry vectors (k ≈ √(n/2), 3–14),
  labelled with class-based TF-IDF terms; no LLM involved. Each topic has a
  per-year timeline and a chronological entry list.
* **Editing** decrypts into memory-backed scratch storage. On macOS that is a
  32 MiB RAM disk created without root (`diskutil image attach --noMount
  ram://65536`, falling back to `hdiutil attach -nomount`, then `newfs_hfs` and
  `diskutil mount nobrowse` into the private per-user `$TMPDIR`). It is created
  for each edit and ejected when the editor exits. On Linux `/dev/shm` is used. If neither
  is available, editing fails with an explanation — it never silently falls back
  to persistent storage; `DIARY_SCRATCH_DIR` can name a directory explicitly. The
  scratch *directory* is watched (FSEvents/inotify via `notify`, plus a 0.7 s
  polling fallback) so atomic-rename saves are caught; events are debounced,
  partial/invalid UTF-8 reads are retried, identical content is never rewritten,
  and an untouched new-entry template never creates an entry.
* **Durability.** Writes go to a temporary file in the destination directory,
  are `fsync`ed (`F_FULLFSYNC` on macOS) and renamed into place. On macOS the
  extra directory fsync is skipped because `F_FULLFSYNC` already flushes the
  device; on other platforms the directory is synced too.
* **One writer.** `<diary>/.diary.lock` is an advisory lock held by any command
  that changes the diary (including an open editor session). Read-only commands
  run without it if it is taken, and then don't write the caches back.
* **Signals while editing.** Ctrl-C in the terminal goes to the whole foreground
  process group; `diary` catches SIGINT/SIGQUIT/SIGHUP/SIGTERM during an edit so
  the final save, plaintext scrub and RAM-disk eject always happen. (A handler
  rather than SIG_IGN, so the editor still gets default signal behaviour.) During
  an import, Ctrl-C cancels cleanly after the current file.
* **No async runtime, no daemon, no keychain, no TUI framework.** Each command
  is synchronous; the terminal layer is ANSI escapes plus a few `libc` calls.
* **macOS linking.** ONNX Runtime's prebuilt static library needs
  `___isPlatformVersionAtLeast` from clang's compiler-rt, which rustc doesn't
  link; `build.rs` adds `libclang_rt.osx.a` when the `semantic` feature is on.

### Limitations and known gaps

* Each command zeroizes keys and password buffers before exiting, but memory
  freed by SQLite or the allocator is not scrubbed, and text printed by `show`
  or `search` stays in your terminal's scrollback. The
  scope is practical encryption at rest, not protection from a compromised OS,
  swap, or forensic analysis.
* Editors may keep their own copies (undo files, swap files outside the scratch
  directory, backup directories, GUI editor state). Configure your editor
  accordingly (e.g. `set noundofile` in Vim for this use).
* If the process is killed with SIGKILL (or the machine crashes) while editing, the RAM disk stays mounted until it is
  ejected or the machine restarts (it is in RAM; nothing reaches the disk). The
  canonical entry already contains every save made before the kill.
* The search cache contains derived plaintext (encrypted at rest like
  everything else). File names reveal entry dates and sizes reveal approximate
  lengths — an accepted trade-off.
* Exported Markdown and imports are plaintext on disk by definition; the app
  asks for confirmation before writing plaintext.
* The neural model download size (~130 MB) and ONNX Runtime binary size are
  fixed by upstream. Builds without the `semantic` feature stay fully functional
  with the lexical embedder.
* Typing the password for every command is deliberate (no agent or keychain).
  `DIARY_PASSWORD` exists for scripts, at the cost of exposing the password to
  other processes of the same user.
* An optional LLM-based "ask your diary"/year-in-review feature was not
  implemented (explicitly out of the core scope).

## Recovering without this application

```sh
pip install cryptography
python3 scripts/recover.py ~/diary recovered/          # whole diary, keeps YYYY/MM structure
python3 scripts/recover.py ~/diary/entries/2024/01/2024-01-02.enc   # one file to stdout
```

Backups made with `diary backup` include `FORMAT.md` and
`recover.py` next to the encrypted entries.
