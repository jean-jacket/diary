//! Small terminal helpers: colours, prompts, progress, paging and signals.
//! Deliberately minimal — plain ANSI escapes and libc, no TUI framework.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use zeroize::Zeroizing;

// ----- colours ---------------------------------------------------------------

static COLOR: OnceLock<bool> = OnceLock::new();

/// Colour is used when stdout is a terminal and `NO_COLOR` is unset.
pub fn color() -> bool {
    *COLOR.get_or_init(|| io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()))
}

fn paint(code: &str, s: &str) -> String {
    if color() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

pub fn bold(s: &str) -> String {
    paint("1", s)
}
pub fn dim(s: &str) -> String {
    paint("2", s)
}
pub fn accent(s: &str) -> String {
    paint("36", s)
}
pub fn date(s: &str) -> String {
    paint("33", s)
}
pub fn good(s: &str) -> String {
    paint("32", s)
}
pub fn warn(s: &str) -> String {
    paint("33", s)
}
pub fn bad(s: &str) -> String {
    paint("31", s)
}
pub fn highlight(s: &str) -> String {
    paint("1;4;36", s)
}

/// One heatmap cell for an intensity level 0..=4.
pub fn heat(level: u8) -> String {
    if color() {
        // A GitHub-like green ramp from the 256-colour palette.
        const RAMP: [u8; 5] = [238, 22, 28, 34, 46];
        format!("\x1b[38;5;{}m■\x1b[0m", RAMP[level.min(4) as usize])
    } else {
        ["·", "░", "▒", "▓", "█"][level.min(4) as usize].to_string()
    }
}

/// Terminal width of stdout (or 100 when not a terminal).
pub fn width() -> usize {
    // SAFETY: TIOCGWINSZ only writes into the provided winsize struct.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    100
}

/// Visible width of a string, ignoring ANSI escapes.
pub fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        match (esc, c) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            (false, _) => n += 1,
        }
    }
    n
}

/// Word-wrap `text` to `width` columns, prefixing every line with `indent`.
/// Byte ranges in `highlights` are emphasised (word granularity).
pub fn wrap(text: &str, highlights: &[(usize, usize)], width: usize, indent: &str) -> String {
    let avail = width.saturating_sub(indent.chars().count()).max(20);
    let mut out = String::new();
    let mut line = String::new();
    let mut line_len = 0;
    let mut words = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                words.push((s, i));
                start = None;
            }
            _ => {}
        }
    }
    for (s, e) in words {
        let word = &text[s..e];
        let len = word.chars().count();
        if line_len > 0 && line_len + 1 + len > avail {
            let _ = writeln!(out, "{indent}{line}");
            line.clear();
            line_len = 0;
        }
        if line_len > 0 {
            line.push(' ');
            line_len += 1;
        }
        let hl = highlights.iter().any(|&(hs, he)| hs < e && he > s);
        line.push_str(&if hl { highlight(word) } else { word.to_string() });
        line_len += len;
    }
    if line_len > 0 {
        let _ = writeln!(out, "{indent}{line}");
    }
    out
}

pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n as u64), if n == 1 { one } else { many })
}

// ----- output ----------------------------------------------------------------

/// Show `text` on stdout, through a pager when stdout is a terminal.
/// `$DIARY_PAGER` overrides the default `less -FRX` (set it to `cat` to disable).
/// The text is piped to the pager, never written to a file.
pub fn page(text: &str) -> Result<()> {
    let mut stdout = io::stdout();
    if !stdout.is_terminal() {
        return write_ignoring_pipe(&mut stdout, text);
    }
    let cmd = std::env::var("DIARY_PAGER").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "less -FRX".into());
    let child = Command::new("sh").arg("-c").arg(&cmd).stdin(Stdio::piped()).spawn();
    match child {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes()); // the user may quit the pager early
            }
            let status = child.wait()?;
            if status.code() == Some(127) {
                // Pager not found: fall back to printing.
                write_ignoring_pipe(&mut stdout, text)?;
            }
            Ok(())
        }
        Err(_) => write_ignoring_pipe(&mut stdout, text),
    }
}

fn write_ignoring_pipe(w: &mut impl Write, text: &str) -> Result<()> {
    match w.write_all(text.as_bytes()).and_then(|_| w.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => Ok(r?),
    }
}

/// Transient progress on stderr (only when stderr is a terminal).
pub struct Progress {
    label: String,
    enabled: bool,
    last: std::time::Instant,
    shown: bool,
}

impl Progress {
    pub fn new(label: impl Into<String>) -> Self {
        Progress { label: label.into(), enabled: io::stderr().is_terminal(), last: std::time::Instant::now(), shown: false }
    }

    pub fn update(&mut self, done: usize, total: usize) {
        if !self.enabled || total == 0 {
            return;
        }
        // Only show progress for operations that take a noticeable time.
        if !self.shown && self.last.elapsed().as_millis() < 300 && done < total {
            return;
        }
        if self.shown && self.last.elapsed().as_millis() < 50 && done < total {
            return;
        }
        self.last = std::time::Instant::now();
        self.shown = true;
        let width = 30;
        let filled = done * width / total;
        eprint!("\r\x1b[2K{} [{}{}] {done}/{total}", self.label, "█".repeat(filled), "·".repeat(width - filled));
        let _ = io::stderr().flush();
    }

    pub fn finish(&mut self) {
        if self.shown {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
            self.shown = false;
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

// ----- prompts ---------------------------------------------------------------

fn tty() -> Result<(File, BufReader<File>)> {
    let f = OpenOptions::new().read(true).write(true).open("/dev/tty").context("no terminal available for prompting")?;
    let r = BufReader::new(f.try_clone()?);
    Ok((f, r))
}

pub fn interactive() -> bool {
    io::stdin().is_terminal() && File::open("/dev/tty").is_ok()
}

/// Ask a yes/no question on the terminal. Defaults to "no".
pub fn confirm(question: &str) -> Result<bool> {
    let (mut out, mut input) = tty()?;
    write!(out, "{question} [y/N] ")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Read a password from the terminal without echo. Ctrl-C aborts cleanly
/// (echo is always restored).
pub fn password(prompt: &str) -> Result<Zeroizing<String>> {
    let (mut out, _) = tty()?;
    write!(out, "{prompt}")?;
    out.flush()?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&out);
    // SAFETY: plain termios calls on a terminal file descriptor we own.
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            bail!("could not configure the terminal");
        }
        let saved = t;
        t.c_lflag &= !(libc::ECHO | libc::ISIG | libc::ICANON);
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        libc::tcsetattr(fd, libc::TCSAFLUSH, &t);
        saved
    };
    let mut pw = Zeroizing::new(String::new());
    let mut buf = Zeroizing::new(Vec::<u8>::new());
    let mut byte = [0u8; 1];
    let mut aborted = false;
    loop {
        // SAFETY: reading one byte into a valid buffer.
        let n = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        if n <= 0 {
            break;
        }
        match byte[0] {
            b'\n' | b'\r' => break,
            3 | 4 if buf.is_empty() || byte[0] == 3 => {
                aborted = true; // Ctrl-C, or Ctrl-D on an empty line
                break;
            }
            0x7f | 8 => {
                // Backspace: drop one UTF-8 character.
                while let Some(b) = buf.pop() {
                    if b & 0xC0 != 0x80 {
                        break;
                    }
                }
            }
            0x15 => buf.clear(), // Ctrl-U
            b => buf.push(b),
        }
    }
    // SAFETY: restoring the attributes saved above.
    unsafe {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &saved);
    }
    writeln!(out)?;
    if aborted {
        std::process::exit(130);
    }
    pw.push_str(std::str::from_utf8(&buf).context("password is not valid UTF-8")?);
    Ok(pw)
}

/// Read a line of input from the terminal.
pub fn ask(prompt: &str) -> Result<String> {
    let (mut out, mut input) = tty()?;
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim().to_string())
}

// ----- signals ---------------------------------------------------------------

/// Set by SIGINT while an [`Interrupts`] guard is active.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// While alive, SIGINT/SIGQUIT/SIGHUP/SIGTERM only set [`INTERRUPTED`]
/// instead of killing the process. Used around the editor (so the entry is
/// always synchronised and the RAM disk ejected) and around long imports (so
/// Ctrl-C cancels cleanly). A handler, unlike SIG_IGN, is reset on exec, so
/// child processes such as the editor still get default signal behaviour.
pub struct Interrupts {
    previous: Vec<(libc::c_int, libc::sighandler_t)>,
}

impl Interrupts {
    pub fn catch() -> Self {
        INTERRUPTED.store(false, Ordering::SeqCst);
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let previous = [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM]
            .into_iter()
            // SAFETY: installing an async-signal-safe handler (a single atomic store).
            .map(|s| (s, unsafe { libc::signal(s, handler) }))
            .collect();
        Interrupts { previous }
    }
}

impl Drop for Interrupts {
    fn drop(&mut self) {
        for &(s, h) in &self.previous {
            // SAFETY: restoring the previous disposition.
            unsafe {
                libc::signal(s, h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_and_numbers() {
        let w = wrap("one two three four five six seven eight nine ten eleven twelve", &[], 30, "  ");
        assert!(w.lines().all(|l| l.chars().count() <= 30), "{w}");
        assert_eq!(w.split_whitespace().count(), 12);
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(plural(1, "entry", "entries"), "1 entry");
        assert_eq!(visible_len("\x1b[1mab\x1b[0mc"), 3);
    }
}
