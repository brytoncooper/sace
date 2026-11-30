//! Lossless multi-dialect SQL lexer (`PostgreSQL`, `SQLite`, `MySQL`).
//!
//! Every byte of the input belongs to exactly one [`Token`], so token spans concatenate back to
//! the original text. Handles `--` / `/* */` (and `MySQL` `#`) comments, `'...'` strings (with
//! `E'...'` and `MySQL` backslash escapes), `"..."` and `` `...` `` quoted identifiers, `Postgres`
//! `$tag$...$tag$` dollar quotes and `$1` parameters. Unterminated constructs run to the end of
//! the input and are flagged with [`Token::unclosed`].

/// Lexing rules that differ between dialects, derived once per file ([`detect_dialect`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Dialect {
    /// `MySQL`-style lexing: backslash escapes inside `'...'` / `"..."` and `#` line comments.
    pub mysql: bool,
}

/// Token class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    /// Run of whitespace.
    Space,
    /// `-- ...` or `MySQL` `# ...` up to (not including) the newline.
    LineComment,
    /// `/* ... */`.
    BlockComment,
    /// Unquoted identifier or keyword.
    Word,
    /// `"..."` or `` `...` `` identifier.
    QuotedIdent,
    /// `'...'` string literal (optionally `E` / `N` / `X` / `B` prefixed).
    Str,
    /// `$tag$ ... $tag$` dollar-quoted string.
    DollarStr,
    /// Numeric literal.
    Number,
    /// `$1` positional parameter.
    Param,
    /// Any other single character (punctuation / operator).
    Punct,
}

/// One token: `text[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
    /// The string / quoted identifier / dollar quote / block comment is never closed.
    pub unclosed: bool,
}

/// 1-based line of byte `offset` in `text` (any byte offset, char boundary or not).
pub fn line_of(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    let newlines = text.bytes().take(end).filter(|b| *b == b'\n').count();
    u32::try_from(newlines + 1).unwrap_or(u32::MAX)
}

/// Whether `b` continues an unquoted identifier (`Postgres` allows `$` after the first char).
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// Whether `b` starts an unquoted identifier.
fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

/// Scan a quoted run whose opening quote ends right before `from`: a doubled `quote` (and, with
/// `backslash`, a `\`-escaped char) stays inside. Returns `(end, unclosed)`.
fn scan_quoted(b: &[u8], from: usize, quote: u8, backslash: bool) -> (usize, bool) {
    let mut i = from;
    while i < b.len() {
        if backslash && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == quote {
            if b.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return (i + 1, false);
        }
        i += 1;
    }
    (b.len(), true)
}

/// Lex ONE token of `text` starting at byte `pos` (`pos < text.len()`, on a char boundary).
pub fn next_token(text: &str, pos: usize, dialect: Dialect) -> Token {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let tok = |kind, end: usize, unclosed| Token {
        kind,
        start: pos,
        end: end.min(len),
        unclosed,
    };
    let ch = bytes[pos];
    let next = bytes.get(pos + 1).copied();
    if ch.is_ascii_whitespace() || ch == 0x0b {
        let mut i = pos + 1;
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == 0x0b) {
            i += 1;
        }
        return tok(TokKind::Space, i, false);
    }
    if (ch == b'-' && next == Some(b'-')) || (ch == b'#' && dialect.mysql) {
        let end = text[pos..].find('\n').map_or(len, |k| pos + k);
        return tok(TokKind::LineComment, end, false);
    }
    if ch == b'/' && next == Some(b'*') {
        return match text[pos + 2..].find("*/") {
            Some(k) => tok(TokKind::BlockComment, pos + 2 + k + 2, false),
            None => tok(TokKind::BlockComment, len, true),
        };
    }
    if ch == b'\'' {
        let (end, unclosed) = scan_quoted(bytes, pos + 1, b'\'', dialect.mysql);
        return tok(TokKind::Str, end, unclosed);
    }
    if ch == b'"' || ch == b'`' {
        let backslash = dialect.mysql && ch == b'"';
        let (end, unclosed) = scan_quoted(bytes, pos + 1, ch, backslash);
        return tok(TokKind::QuotedIdent, end, unclosed);
    }
    if ch == b'$' {
        if next.is_some_and(|d| d.is_ascii_digit()) {
            let mut i = pos + 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            return tok(TokKind::Param, i, false);
        }
        let mut i = pos + 1;
        if i < len && is_word_start(bytes[i]) {
            while i < len && is_word_byte(bytes[i]) && bytes[i] != b'$' {
                i += 1;
            }
        }
        if i < len && bytes[i] == b'$' {
            let tag = &text[pos..=i];
            return match text[i + 1..].find(tag) {
                Some(k) => tok(TokKind::DollarStr, i + 1 + k + tag.len(), false),
                None => tok(TokKind::DollarStr, len, true),
            };
        }
        return tok(TokKind::Punct, pos + 1, false);
    }
    if ch.is_ascii_digit() {
        let mut i = pos + 1;
        while i < len
            && (bytes[i].is_ascii_alphanumeric()
                || bytes[i] == b'_'
                || (bytes[i] == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
                || ((bytes[i] == b'+' || bytes[i] == b'-') && matches!(bytes[i - 1], b'e' | b'E')))
        {
            i += 1;
        }
        return tok(TokKind::Number, i, false);
    }
    if is_word_start(ch) {
        // `E'..'` / `N'..'` / `X'..'` / `B'..'` prefixed strings.
        if next == Some(b'\'')
            && matches!(ch, b'E' | b'e' | b'N' | b'n' | b'X' | b'x' | b'B' | b'b')
        {
            let backslash = dialect.mysql || matches!(ch, b'E' | b'e');
            let (end, unclosed) = scan_quoted(bytes, pos + 2, b'\'', backslash);
            return tok(TokKind::Str, end, unclosed);
        }
        let mut i = pos + 1;
        while i < len && is_word_byte(bytes[i]) {
            i += 1;
        }
        return tok(TokKind::Word, i, false);
    }
    let width = text[pos..].chars().next().map_or(1, char::len_utf8);
    tok(TokKind::Punct, pos + width, false)
}

/// Lex all of `text`.
pub fn lex(text: &str, dialect: Dialect) -> Vec<Token> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let t = next_token(text, pos, dialect);
        pos = t.end.max(pos + 1);
        out.push(t);
    }
    out
}

/// Dialect of a whole file: `MySQL` rules when the file shows `MySQL` markers (backticks,
/// `AUTO_INCREMENT`, `ENGINE=`, `DELIMITER`), or when standard lexing leaves a string open
/// that backslash escapes close (`'It\'s'`).
pub fn detect_dialect(text: &str) -> Dialect {
    let mysql = Dialect { mysql: true };
    let upper = text.to_ascii_uppercase();
    if text.contains('`')
        || upper.contains("AUTO_INCREMENT")
        || upper.contains("ENGINE=")
        || upper.contains("ENGINE =")
        || upper
            .lines()
            .any(|l| l.trim_start().starts_with("DELIMITER "))
    {
        return mysql;
    }
    let broken = |d: Dialect| lex(text, d).iter().any(|t| t.unclosed);
    if broken(Dialect::default()) && !broken(mysql) {
        return mysql;
    }
    Dialect::default()
}
