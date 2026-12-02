//! Diary entry text model: optional front matter, word counts and the plain
//! text used for indexing.
//!
//! An entry may start with YAML-style front matter (`---` fenced `key: value`
//! lines, e.g. `mood: tired`). The application never writes it, but if you
//! do, it is kept as written, searchable, hidden by `diary show` and left out
//! of word counts and previews.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed<'a> {
    /// Front matter lines (without the `---` fences), if present.
    pub front_matter: Option<Vec<&'a str>>,
    /// The Markdown body after the front matter.
    pub body: &'a str,
}

pub fn split_front_matter(text: &str) -> Parsed<'_> {
    let rest = text.strip_prefix("\u{feff}").unwrap_or(text);
    let after_open = rest.strip_prefix("---\n").or_else(|| rest.strip_prefix("---\r\n"));
    if let Some(after) = after_open {
        // Find a closing fence on its own line.
        let mut offset = 0;
        for line in after.split_inclusive('\n') {
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if trimmed == "---" || trimmed == "..." {
                let fm: Vec<&str> = after[..offset].lines().collect();
                let body = &after[offset + line.len()..];
                let body = body.strip_prefix('\n').or_else(|| body.strip_prefix("\r\n")).unwrap_or(body);
                return Parsed { front_matter: Some(fm), body };
            }
            offset += line.len();
        }
    }
    Parsed { front_matter: None, body: text }
}

/// The front-matter lines (without fences), joined by newlines.
pub fn front_matter_text(text: &str) -> String {
    split_front_matter(text).front_matter.map(|fm| fm.join("\n")).unwrap_or_default()
}

/// The body without front matter.
pub fn body(text: &str) -> &str {
    split_front_matter(text).body
}

/// Count words: whitespace-separated tokens that contain a letter or digit,
/// after removing Markdown syntax.
pub fn word_count(text: &str) -> usize {
    count_words(&plain_text(body(text)))
}

pub fn count_words(plain: &str) -> usize {
    plain.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

/// Whether the entry counts as written (any non-whitespace body text).
pub fn is_nonempty(text: &str) -> bool {
    !body(text).trim().is_empty()
}

/// Markdown -> plain text (paragraphs separated by blank lines). Code blocks
/// keep their content; markup characters are dropped.
pub fn plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    for ev in Parser::new(markdown) {
        match ev {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak | Event::HardBreak => out.push(' '),
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock | TagEnd::Item | TagEnd::BlockQuote(_)) => {
                out.push_str("\n\n")
            }
            Event::Start(Tag::Item) => {}
            Event::Html(h) | Event::InlineHtml(h) => out.push_str(&h),
            _ => {}
        }
    }
    // Collapse runs of blank lines.
    let mut cleaned = String::with_capacity(out.len());
    let mut blank = 0;
    for line in out.lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank == 1 && !cleaned.is_empty() {
                cleaned.push('\n');
            }
        } else {
            blank = 0;
            if !cleaned.is_empty() && !cleaned.ends_with("\n\n") && !cleaned.ends_with('\n') {
                cleaned.push('\n');
            }
            cleaned.push_str(line.trim_end());
            cleaned.push('\n');
        }
    }
    cleaned.trim().to_string()
}

/// Text that is indexed for full-text search: plain body plus front matter.
pub fn index_text(text: &str) -> String {
    let fm = front_matter_text(text);
    let plain = plain_text(body(text));
    if fm.is_empty() { plain } else { format!("{fm}\n\n{plain}") }
}

/// A one-line preview: first heading or the first non-heading sentence.
pub fn preview(text: &str, max_chars: usize) -> String {
    let plain = plain_text(body(text));
    let mut lines = plain.lines().map(str::trim).filter(|l| !l.is_empty());
    // Skip a leading heading that merely restates the date.
    let first = lines.next().unwrap_or("");
    let pick = if looks_like_date_heading(first) { lines.next().unwrap_or(first) } else { first };
    truncate(pick, max_chars)
}

fn looks_like_date_heading(s: &str) -> bool {
    let lower = s.to_lowercase();
    let days = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    s.len() < 48 && (days.iter().any(|d| lower.starts_with(d)) || s.chars().filter(|c| c.is_ascii_digit()).count() >= 6)
}

pub fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

/// A chunk of an entry used for embeddings.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub text: String,
    /// Byte range of the chunk within the entry's plain text.
    pub start: usize,
    pub end: usize,
}

/// Paragraph-aware chunking. Tokens are estimated as `words * 4 / 3`; the
/// target size stays well inside the model's token limit. Paragraphs are
/// packed together until the target is reached; oversized paragraphs are split
/// at word boundaries.
pub fn chunk_plain_text(plain: &str, target_tokens: usize) -> Vec<Chunk> {
    let target_words = (target_tokens * 3 / 4).max(16);
    let mut chunks = Vec::new();
    // Paragraph spans.
    let mut paras: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    for part in plain.split("\n\n") {
        let start = pos;
        let end = pos + part.len();
        pos = end + 2;
        if !part.trim().is_empty() {
            paras.push((start, end));
        }
    }
    let words_in = |s: &str| s.split_whitespace().count();
    let mut cur: Option<(usize, usize, usize)> = None; // start, end, words
    let flush = |c: &mut Option<(usize, usize, usize)>, chunks: &mut Vec<Chunk>| {
        if let Some((s, e, _)) = c.take() {
            chunks.push(Chunk { text: plain[s..e].to_string(), start: s, end: e });
        }
    };
    for (s, e) in paras {
        let w = words_in(&plain[s..e]);
        if w > target_words {
            flush(&mut cur, &mut chunks);
            // Split a long paragraph at word boundaries.
            let mut count = 0;
            let mut seg_start = s;
            let mut last_end = s;
            for (i, word) in plain[s..e].split_whitespace().map(|w| (w.as_ptr() as usize - plain.as_ptr() as usize, w)) {
                if count == target_words {
                    chunks.push(Chunk { text: plain[seg_start..last_end].to_string(), start: seg_start, end: last_end });
                    seg_start = i;
                    count = 0;
                }
                count += 1;
                last_end = i + word.len();
            }
            if last_end > seg_start {
                chunks.push(Chunk { text: plain[seg_start..last_end].to_string(), start: seg_start, end: last_end });
            }
            continue;
        }
        match &mut cur {
            Some((_, ce, cw)) if *cw + w <= target_words => {
                *ce = e;
                *cw += w;
            }
            _ => {
                flush(&mut cur, &mut chunks);
                cur = Some((s, e, w));
            }
        }
    }
    flush(&mut cur, &mut chunks);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_split() {
        let t = "---\nmood: tired\ntags: travel\n---\n\n# Hello\n\nWorld\n";
        assert_eq!(body(t), "# Hello\n\nWorld\n");
        assert_eq!(word_count(t), 2);
        assert_eq!(front_matter_text(t), "mood: tired\ntags: travel");
        assert_eq!(front_matter_text("Just text\n"), "");
    }

    #[test]
    fn no_front_matter_when_dashes_are_a_rule() {
        let t = "Some text\n\n---\n\nmore";
        assert!(split_front_matter(t).front_matter.is_none());
        let unterminated = "---\nfoo: bar\nno closing";
        assert!(split_front_matter(unterminated).front_matter.is_none());
    }

    #[test]
    fn word_counts_ignore_markup() {
        assert_eq!(word_count(""), 0);
        assert_eq!(word_count("\n\n  \n"), 0);
        assert_eq!(word_count("# Title\n\n- one\n- **two** three\n\n> quote — here"), 6);
        assert_eq!(word_count("Café naïve 東京 🌧️"), 3);
        assert!(!is_nonempty("---\nmood: tired\n---\n\n   \n"));
    }

    #[test]
    fn chunking_respects_paragraphs() {
        let p1 = "alpha ".repeat(50);
        let p2 = "beta ".repeat(50);
        let p3 = "gamma ".repeat(500);
        let plain = format!("{}\n\n{}\n\n{}", p1.trim(), p2.trim(), p3.trim());
        let chunks = chunk_plain_text(&plain, 256);
        assert_eq!(chunks[0].text.split_whitespace().count(), 100, "small paragraphs are packed");
        assert!(chunks.iter().all(|c| c.text.split_whitespace().count() <= 192));
        assert!(chunks.len() >= 4);
        for c in &chunks {
            assert_eq!(&plain[c.start..c.end], c.text);
        }
    }
}
