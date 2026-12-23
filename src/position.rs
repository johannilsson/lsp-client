//! Explains an empty answer to a position query: says what is at the position,
//! so a column that landed on whitespace is not mistaken for "no definition".

use crate::text::{is_ident, line_at};

/// An identifier on a line.
pub struct Identifier {
    /// 0-based index of its first character on the line.
    pub start: usize,
    pub text: String,
}

impl Identifier {
    /// How many characters the one at `index` is from this identifier; 0 is inside it.
    fn distance(&self, index: usize) -> usize {
        let last = self.start + self.text.chars().count() - 1;
        self.start.saturating_sub(index).max(index.saturating_sub(last))
    }
}

/// The identifiers on a line, in order.
pub fn identifiers(line: &str) -> Vec<Identifier> {
    let mut found: Vec<Identifier> = Vec::new();
    let mut inside = false;
    for (index, c) in line.chars().enumerate() {
        if is_ident(c) {
            match found.last_mut() {
                Some(word) if inside => word.text.push(c),
                _ => found.push(Identifier { start: index, text: c.into() }),
            }
        }
        inside = is_ident(c);
    }
    found
}

/// What is at 1-based `line`:`col` of `text`, for a query that found nothing.
/// Columns count characters.
pub fn describe(text: &str, line: u32, col: u32) -> String {
    let Some(src) = line_at(text, line) else {
        return format!("line {line} is past the end of the file ({} lines)", text.lines().count());
    };
    let index = (col as usize).wrapping_sub(1); // column 0 is no column: past every end
    let Some(at) = src.chars().nth(index) else {
        return format!("column {col} is past the end of line {line} ({} characters)", src.chars().count());
    };
    let nearest = identifiers(src).into_iter().min_by_key(|word| word.distance(index));
    let what = if at.is_whitespace() { "whitespace".to_owned() } else { format!("`{at}`") };
    match nearest {
        Some(Identifier { start, text }) if is_ident(at) => {
            format!("{line}:{col} is inside `{text}` (starts at column {}); the server has no answer for it", start + 1)
        }
        Some(Identifier { start, text }) => {
            format!("no symbol at {line}:{col} ({what}); nearest identifier: `{text}` at {line}:{}", start + 1)
        }
        None => format!("no symbol at {line}:{col} ({what}); there is no identifier on that line"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "fn main() {\n    let quality = 1;\n}\n";

    #[test]
    fn inside_a_name() {
        let d = describe(SRC, 2, 11);
        assert!(d.contains("inside `quality`") && d.contains("column 9"), "{d}");
    }

    #[test]
    fn whitespace_names_the_nearest_identifier() {
        let d = describe(SRC, 2, 2);
        assert!(d.contains("whitespace") && d.contains("`let` at 2:5"), "{d}");
    }

    #[test]
    fn punctuation_is_named() {
        let d = describe(SRC, 1, 8);
        assert!(d.contains("`(`") && d.contains("`main`"), "{d}");
    }

    #[test]
    fn out_of_range() {
        assert!(describe(SRC, 9, 1).contains("past the end of the file (3 lines)"));
        assert!(describe(SRC, 1, 99).contains("past the end of line 1"));
        assert!(describe(SRC, 1, 0).contains("past the end of line 1"));
    }
}
