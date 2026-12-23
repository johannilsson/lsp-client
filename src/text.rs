//! Small pieces of text handling that more than one module needs.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Whether `c` can be part of an identifier.
pub fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The first `n` characters of `s`, or all of it if it is shorter.
pub fn first_chars(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(end, _)| &s[..end])
}

/// 1-based `line` of `text`; `None` for line 0, or one past the end.
pub fn line_at(text: &str, line: u32) -> Option<&str> {
    text.lines().nth(usize::try_from(line.checked_sub(1)?).ok()?)
}

/// Rewrite the markdown links whose target starts with `scheme`: `replace` gets the
/// text of the link and the rest of its target, and what it returns takes the place of
/// the whole link. `None` leaves that link as it is.
pub fn replace_links(md: &str, scheme: &str, replace: impl Fn(&str, &str) -> Option<String>) -> String {
    let middle = format!("]({scheme}");
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some((before, after)) = rest.split_once(&middle) {
        let (Some((lead, text)), Some((target, tail))) = (before.rsplit_once('['), after.split_once(')')) else {
            break;
        };
        out.push_str(lead);
        if let Some(new) = replace(text, target) {
            out.push_str(&new);
        } else {
            for part in ["[", text, &middle, target, ")"] {
                out.push_str(part);
            }
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// The end of a file.
pub struct Tail {
    pub text: String,
    /// Whether the file is longer than this, so that the first line may be cut off.
    pub is_cut: bool,
}

/// The last `max` bytes of the file at `path`, as text.
pub fn read_tail(path: &Path, max: u64) -> io::Result<Tail> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Tail { text: String::from_utf8_lossy(&bytes).into_owned(), is_cut: len > max })
}

/// The last `n` lines of the file at `path`, reading only its end.
pub fn tail_lines(path: &Path, n: usize) -> io::Result<String> {
    let tail = read_tail(path, 256 * 1024)?;
    let lines: Vec<&str> = tail.text.lines().skip(usize::from(tail.is_cut)).collect();
    let start = lines.len().saturating_sub(n);
    Ok(lines[start..].iter().flat_map(|l| [l, "\n"]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_become_what_replace_says_and_the_others_stay() {
        let md = "[run](command:foo?x), [keep](command:bar) and [docs](https://example.com)";
        let out = replace_links(md, "command:", |text, target| (target == "foo?x").then(|| text.to_uppercase()));
        assert_eq!(out, "RUN, [keep](command:bar) and [docs](https://example.com)");
        // Not a link at all, or an unfinished one: left as it is.
        for md in ["a ](command:x", "[a](command:x"] {
            assert_eq!(replace_links(md, "command:", |_, _| Some(String::new())), md);
        }
    }

    #[test]
    fn lines_count_from_one() {
        assert_eq!(line_at("a\nb\n", 2), Some("b"));
        assert_eq!(line_at("a\nb\n", 0), None);
        assert_eq!(line_at("a\nb\n", 3), None);
    }

    #[test]
    fn characters_are_counted_not_bytes() {
        assert_eq!(first_chars("åäö", 2), "åä");
        assert_eq!(first_chars("åäö", 9), "åäö");
    }

    #[test]
    fn the_tail_of_a_long_file_starts_at_a_whole_line() {
        let path = std::env::temp_dir().join(format!("lsp-client-tail-{}", std::process::id()));
        let lines: Vec<String> = (0..40_000).map(|i| format!("line {i:05}")).collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert_eq!(tail_lines(&path, 2).unwrap(), "line 39998\nline 39999\n");
        assert!(tail_lines(&path, usize::MAX).unwrap().starts_with("line "));
        std::fs::write(&path, "only\n").unwrap();
        assert_eq!(tail_lines(&path, 9).unwrap(), "only\n");
        let _ = std::fs::remove_file(&path);
    }
}
