//! Lossless statement splitter: partitions a `.sql` file into contiguous [`Chunk`]s whose
//! concatenation is exactly the input.
//!
//! A statement chunk is its leading trivia (blank lines and comments before it), the statement
//! up to and including its terminator, and the rest of the terminator's line when that is only
//! whitespace and a line comment. Trailing trivia after the last statement (or a comment-only
//! file) is one trivia chunk. Statements end at `;` outside strings / comments / dollar quotes
//! and outside `BEGIN ... END` blocks of `CREATE TRIGGER` / `FUNCTION` / `PROCEDURE` / `EVENT`
//! bodies; after a `MySQL` `DELIMITER xx` line they end at `xx` instead.

use crate::lexer::{Dialect, TokKind, Token, line_of, next_token};

/// Object keywords that can follow `CREATE [modifiers]` (`CREATE TABLE`, `CREATE TRIGGER`, ...).
pub const OBJECT_WORDS: &[&str] = &[
    "table",
    "view",
    "index",
    "function",
    "procedure",
    "trigger",
    "type",
    "domain",
    "policy",
    "sequence",
    "schema",
    "extension",
    "event",
    "role",
    "user",
    "database",
    "rule",
    "operator",
    "aggregate",
    "cast",
    "collation",
    "server",
    "publication",
    "subscription",
    "statistics",
    "tablespace",
    "language",
];

/// Whether `w` is one of [`OBJECT_WORDS`] (case-insensitive).
pub fn is_object_word(w: &str) -> bool {
    OBJECT_WORDS.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// One contiguous piece of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Byte span of the whole chunk (leading trivia included).
    pub start: usize,
    pub end: usize,
    /// Byte span of the statement code (`None` for a trivia-only chunk).
    pub code: Option<(usize, usize)>,
    /// The statement ends with its terminator (`;` or the active `DELIMITER`).
    pub terminated: bool,
    /// Statement delimiter in effect when this chunk starts.
    pub delimiter: String,
    /// A `DELIMITER xx` client directive.
    pub directive: bool,
}

impl Chunk {
    /// 1-based `(first, last)` line of the statement code in `text` (whole chunk for trivia).
    pub fn lines(&self, text: &str) -> (u32, u32) {
        let (s, e) = self.code.unwrap_or((self.start, self.end));
        (line_of(text, s), line_of(text, e.saturating_sub(1).max(s)))
    }
}

/// Result of [`partition`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Partition {
    pub chunks: Vec<Chunk>,
    /// Unclosed strings / quoted identifiers / dollar quotes / block comments.
    pub unclosed: Vec<Token>,
    /// Delimiter in effect at the end of the text.
    pub final_delimiter: String,
}

/// Case-insensitive whole-word match of `word` at `pos`.
fn starts_with_word(text: &str, pos: usize, word: &str) -> bool {
    let b = text.as_bytes();
    let end = pos + word.len();
    end <= b.len()
        && b[pos..end].eq_ignore_ascii_case(word.as_bytes())
        && b.get(end)
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
}

/// End of the terminator's line when the rest of it is only spaces and a line comment
/// (newline included); otherwise `from` itself.
fn line_rest(text: &str, from: usize, dialect: Dialect) -> usize {
    let b = text.as_bytes();
    let mut i = from;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t' || b[i] == b'\r') {
        i += 1;
    }
    if i < b.len() && b[i] != b'\n' {
        let t = next_token(text, i, dialect);
        if t.kind != TokKind::LineComment {
            return from;
        }
        i = t.end;
    }
    if i < b.len() && b[i] == b'\n' {
        i + 1
    } else {
        i
    }
}

/// Scan one statement from `pos` (its first code byte). Returns `(code_end, terminated)`:
/// `code_end` is just past the terminator, or past the last code token at end of input.
fn scan_statement(
    text: &str,
    mut pos: usize,
    dialect: Dialect,
    delim: &str,
    unclosed: &mut Vec<Token>,
) -> (usize, bool) {
    let n = text.len();
    let custom = delim != ";";
    let mut last_code_end = pos;
    let mut words = 0usize;
    let mut first_create = false;
    let mut object_seen = false;
    let mut routine = false;
    let mut depth = 0usize;
    let mut pending_end = false;
    while pos < n {
        if custom && text[pos..].starts_with(delim) {
            return (pos + delim.len(), true);
        }
        let t = next_token(text, pos, dialect);
        if custom
            && matches!(t.kind, TokKind::Word | TokKind::Number | TokKind::Param)
            && let Some(k) = text[t.start..t.end].find(delim)
        {
            // `END$$`: the delimiter glued to a word.
            return (t.start + k + delim.len(), true);
        }
        if t.unclosed {
            unclosed.push(t);
        }
        match t.kind {
            TokKind::Space | TokKind::LineComment | TokKind::BlockComment => {
                pos = t.end;
                continue;
            }
            TokKind::Word => {
                let w = &text[t.start..t.end];
                if pending_end {
                    pending_end = false;
                    let closes_other = ["if", "loop", "while", "repeat"]
                        .iter()
                        .any(|k| w.eq_ignore_ascii_case(k));
                    if !closes_other {
                        depth = depth.saturating_sub(1);
                    }
                }
                if words == 0 {
                    first_create = w.eq_ignore_ascii_case("create");
                } else if first_create && !object_seen && is_object_word(w) {
                    object_seen = true;
                    routine = ["trigger", "function", "procedure", "event"]
                        .iter()
                        .any(|k| w.eq_ignore_ascii_case(k));
                }
                words += 1;
                if routine && !custom {
                    if w.eq_ignore_ascii_case("begin")
                        || (depth > 0 && w.eq_ignore_ascii_case("case"))
                    {
                        depth += 1;
                    } else if depth > 0 && w.eq_ignore_ascii_case("end") {
                        pending_end = true;
                    }
                }
            }
            _ => {
                if t.kind == TokKind::Punct && text.as_bytes()[t.start] == b'(' {
                    object_seen = true;
                }
                if pending_end {
                    pending_end = false;
                    depth = depth.saturating_sub(1);
                }
                if !custom
                    && t.kind == TokKind::Punct
                    && text.as_bytes()[t.start] == b';'
                    && depth == 0
                {
                    return (t.end, true);
                }
            }
        }
        last_code_end = t.end;
        pos = t.end.max(pos + 1);
    }
    (last_code_end, false)
}

/// Partition `text`, starting with statement delimiter `delimiter` (normally `;`).
pub fn partition(text: &str, dialect: Dialect, delimiter: &str) -> Partition {
    let b = text.as_bytes();
    let n = b.len();
    let mut out = Partition::default();
    let mut delim = if delimiter.is_empty() {
        ";".to_string()
    } else {
        delimiter.to_string()
    };
    let mut chunk_start = 0;
    let mut pos = 0;
    loop {
        // Leading trivia.
        while pos < n {
            let t = next_token(text, pos, dialect);
            if !matches!(
                t.kind,
                TokKind::Space | TokKind::LineComment | TokKind::BlockComment
            ) {
                break;
            }
            if t.unclosed {
                out.unclosed.push(t);
            }
            pos = t.end;
        }
        if pos >= n {
            break;
        }
        let code_start = pos;
        // MySQL client `DELIMITER xx` directive (a whole line).
        let line_start = text[..pos].rfind('\n').map_or(0, |k| k + 1);
        if text[line_start..pos].trim().is_empty() && starts_with_word(text, pos, "delimiter") {
            let line_end = text[pos..].find('\n').map_or(n, |k| pos + k);
            let new = text[pos + "delimiter".len()..line_end].trim();
            if !new.is_empty() && !new.contains(char::is_whitespace) {
                let end = (line_end + 1).min(n);
                out.chunks.push(Chunk {
                    start: chunk_start,
                    end,
                    code: Some((code_start, line_end)),
                    terminated: true,
                    delimiter: delim.clone(),
                    directive: true,
                });
                delim = new.to_string();
                chunk_start = end;
                pos = end;
                continue;
            }
        }
        let (code_end, terminated) = scan_statement(text, pos, dialect, &delim, &mut out.unclosed);
        let end = line_rest(text, code_end, dialect);
        out.chunks.push(Chunk {
            start: chunk_start,
            end,
            code: Some((code_start, code_end)),
            terminated,
            delimiter: delim.clone(),
            directive: false,
        });
        chunk_start = end;
        pos = end;
    }
    if chunk_start < n {
        out.chunks.push(Chunk {
            start: chunk_start,
            end: n,
            code: None,
            terminated: false,
            delimiter: delim.clone(),
            directive: false,
        });
    }
    out.final_delimiter = delim;
    out
}
