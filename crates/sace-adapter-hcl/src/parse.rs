//! Lossless pure-Rust HCL2 lexer and block / attribute parser for `.tf`, `.tfvars` and `.hcl`.
//!
//! - [`lex`] splits the input into [`Token`]s whose spans tile it exactly (every byte belongs to
//!   exactly one token). It handles `#` / `//` / `/* */` comments, quoted templates with nested
//!   `${...}` / `%{...}` sequences (including quotes and braces inside them, plus the `$${` and
//!   `%%{` escapes), `<<EOF` / `<<-EOF` heredocs, numbers, identifiers and punctuation. A string,
//!   heredoc or block comment that never closes runs to the end of its line or of the input and
//!   is flagged with [`Token::unclosed`].
//! - [`parse`] builds the body structure: top-level blocks (`terraform`, `provider`, `variable`,
//!   `locals`, `data`, `resource`, `module`, `output`, `moved`, `import`, ...) and attributes,
//!   with nested blocks, exact byte spans and 1-based line numbers. Attribute values are kept as
//!   raw byte spans: lists, maps, function calls and `for` expressions are bracket-balanced but
//!   not evaluated.
//! - The top-level [`Item::segment`]s plus [`Document::trailing`] partition the input exactly, so
//!   an adapter can store one symbol per top-level item and project the file byte for byte.
//! - Syntax errors come back as [`ParseError`]s with an exact 1-based line and column. Parsing
//!   never panics: block nesting is capped at [`MAX_NESTING`], bracket and template nesting use
//!   explicit heap stacks, and every slice is bounds-checked.
//!
//! Seam contract used by `lib.rs`, `model`, `refs` and `check`:
//! - [`partition`] splits a file into contiguous [`Chunk`]s whose concatenation is exactly the
//!   input. Each chunk holds its leading comments / blank lines, one top-level block or
//!   attribute and the rest of its closing line; trailing comments form one final chunk.
//! - [`first_error`] reports the first syntax error of one chunk body (1-based line).
//! - [`code_mask`] marks which bytes are code (not comment), for scanners in other modules.
//! - [`line_of`] maps a byte offset to its 1-based line.

use std::collections::BTreeMap;
use std::fmt;

/// One top-level chunk of an HCL file: the byte range `start..end` of the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
}

/// A syntax error at an exact position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// Bytes the error points at (possibly empty, e.g. at the end of the input).
    pub span: Span,
    /// 1-based line of `span.start`.
    pub line: u32,
    /// 1-based column (in characters) of `span.start`.
    pub column: u32,
}

/// Which flavour of HCL file is being parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Terraform configuration (`.tf`): known top-level block types must carry the right number
    /// of labels.
    Terraform,
    /// Variable definitions (`.tfvars`): attributes only, blocks are errors.
    Vars,
    /// Any other HCL2 file (`.hcl`, `.pkr.hcl`, ...): no Terraform-specific checks.
    #[default]
    Generic,
}

/// Split `text` into contiguous top-level chunks (see the module docs). Never loses a byte:
/// `chunks[0].start == 0`, `chunks[k].end == chunks[k + 1].start`, last `end == text.len()`.
/// Each chunk is one top-level [`Item::segment`] of [`parse`], plus the non-empty trailing span.
pub fn partition(text: &str) -> Vec<Chunk> {
    parse(text, Mode::Generic)
        .segments()
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| Chunk {
            start: s.start,
            end: s.end,
        })
        .collect()
}

/// First syntax error of one chunk `body` (anything [`parse`] reports), with its 1-based line
/// and column within `body`.
pub fn first_error(body: &str) -> Option<ParseError> {
    parse(body, Mode::Generic).errors.into_iter().next()
}

/// `mask[i]` is `true` when byte `i` of `text` is code or string content (not a comment).
pub fn code_mask(text: &str) -> Vec<bool> {
    let mut mask = vec![true; text.len()];
    for tok in lex(text) {
        if matches!(tok.kind, TokKind::LineComment | TokKind::BlockComment)
            && let Some(bytes) = mask.get_mut(tok.start..tok.end)
        {
            bytes.fill(false);
        }
    }
    mask
}

/// 1-based line of byte offset `at` in `text`.
pub fn line_of(text: &str, at: usize) -> u32 {
    let n = text
        .as_bytes()
        .iter()
        .take(at)
        .filter(|&&b| b == b'\n')
        .count();
    u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1)
}

/// Deepest block nesting the parser descends into. Deeper blocks are reported once and skipped
/// (kept as bodiless blocks), which bounds recursion and the depth of the [`Item`] tree.
pub const MAX_NESTING: usize = 128;

/// Top-level block types of the Terraform language.
pub const TERRAFORM_BLOCK_TYPES: &[&str] = &[
    "terraform",
    "provider",
    "variable",
    "locals",
    "data",
    "resource",
    "module",
    "output",
    "moved",
    "import",
    "check",
    "removed",
];

/// Number of labels a known top-level Terraform block type requires.
pub fn terraform_label_count(block_type: &str) -> Option<usize> {
    match block_type {
        "terraform" | "locals" | "moved" | "import" | "removed" => Some(0),
        "provider" | "variable" | "module" | "output" | "check" => Some(1),
        "data" | "resource" => Some(2),
        _ => None,
    }
}

impl Mode {
    /// The mode for `path` by extension, or `None` when it is not an HCL file.
    pub fn for_path(path: &str) -> Option<Self> {
        let ext = std::path::Path::new(path).extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("tfvars") {
            Some(Self::Vars)
        } else if ext.eq_ignore_ascii_case("tf") {
            Some(Self::Terraform)
        } else if ext.eq_ignore_ascii_case("hcl") {
            Some(Self::Generic)
        } else {
            None
        }
    }
}

/// Whether `path` is a file this parser handles (`.tf`, `.tfvars`, `.hcl`).
pub fn is_hcl_path(path: &str) -> bool {
    Mode::for_path(path).is_some()
}

/// Half-open byte range `[start, end)` of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end: end.max(start),
        }
    }

    pub fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// The covered text, or `""` when the span is out of range or not on char boundaries.
    pub fn text(self, text: &str) -> &str {
        text.get(self.start..self.end).unwrap_or("")
    }
}

/// Token class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    /// Spaces, tabs, carriage returns (and a leading byte-order mark).
    Space,
    /// A single `\n`.
    Newline,
    /// `# ...` or `// ...` up to (not including) the newline.
    LineComment,
    /// `/* ... */`.
    BlockComment,
    /// Identifier or keyword (letters, digits, `_`, `-`; non-ASCII accepted).
    Ident,
    /// Numeric literal (`1`, `1.5`, `2e10`).
    Number,
    /// `"..."` quoted template, including any `${...}` sequences.
    Str,
    /// `<<EOF ... EOF` or `<<-EOF ... EOF`, from `<<` through the closing marker.
    Heredoc,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `[`
    LBrack,
    /// `]`
    RBrack,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// A lone `=` (not `==` / `=>`).
    Equals,
    /// Any other operator or punctuation (`.`, `,`, `==`, `=>`, `&&`, `...`, `?`, `:`, ...).
    Punct,
    /// A character that is never valid HCL outside strings and comments (`'`, `;`, `@`, ...).
    Invalid,
}

/// One token: `text[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
    /// The string, heredoc or block comment is never closed.
    pub unclosed: bool,
}

impl Token {
    pub fn span(self) -> Span {
        Span::new(self.start, self.end)
    }

    fn is_inline_trivia(self) -> bool {
        matches!(
            self.kind,
            TokKind::Space | TokKind::LineComment | TokKind::BlockComment
        )
    }

    fn is_trivia(self) -> bool {
        self.is_inline_trivia() || self.kind == TokKind::Newline
    }
}

/// Byte offset -> 1-based line / column lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset of the first byte of every line.
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self { starts }
    }

    /// 1-based line of byte `offset` (offsets past the end map to the last line).
    pub fn line(&self, offset: usize) -> u32 {
        let idx = self.starts.partition_point(|s| *s <= offset);
        u32::try_from(idx.max(1)).unwrap_or(u32::MAX)
    }

    /// 1-based `(line, column)` of byte `offset`; the column counts characters.
    pub fn line_col(&self, text: &str, offset: usize) -> (u32, u32) {
        let line = self.line(offset);
        let line_start = usize::try_from(line)
            .ok()
            .and_then(|l| self.starts.get(l.saturating_sub(1)))
            .copied()
            .unwrap_or(0);
        let offset = offset.min(text.len());
        let chars = text
            .get(line_start..offset)
            .map_or_else(|| offset.saturating_sub(line_start), |s| s.chars().count());
        (line, u32::try_from(chars + 1).unwrap_or(u32::MAX))
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Whether an [`Item`] is a block or an attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// `type "label" ... { body }`
    Block,
    /// `name = expression`
    Attribute,
}

/// One block label: `"aws_instance"` or a bare identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Decoded value (quotes removed, escapes resolved).
    pub value: String,
    /// Raw bytes of the label token, quotes included.
    pub span: Span,
}

/// A block or attribute of a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub kind: ItemKind,
    /// Block type or attribute name.
    pub name: String,
    pub name_span: Span,
    /// Block labels (always empty for attributes).
    pub labels: Vec<Label>,
    /// From the first byte of the name to the closing `}` / end of the value.
    pub span: Span,
    /// Raw expression bytes of an attribute (`None` for blocks or a missing value).
    pub value: Option<Span>,
    /// Nested blocks and attributes of a block.
    pub body: Vec<Item>,
    /// 1-based line of `span.start`.
    pub start_line: u32,
    /// 1-based line of the last byte of `span`.
    pub end_line: u32,
    /// For top-level items: the lossless slice owning this item, i.e. any leading comments /
    /// blank lines since the previous item, the item itself, and the rest of its last line
    /// including the newline. Equal to `span` for nested items.
    pub segment: Span,
}

impl Item {
    pub fn is_block(&self) -> bool {
        self.kind == ItemKind::Block
    }

    /// `name` followed by every label, dot-joined (`resource.aws_instance.web`).
    pub fn address(&self) -> String {
        let mut out = self.name.clone();
        for label in &self.labels {
            out.push('.');
            out.push_str(&label.value);
        }
        out
    }

    /// The first direct child attribute called `name`.
    pub fn attribute(&self, name: &str) -> Option<&Item> {
        self.body
            .iter()
            .find(|i| i.kind == ItemKind::Attribute && i.name == name)
    }

    /// Direct child blocks of type `block_type`.
    pub fn blocks<'s>(&'s self, block_type: &'s str) -> impl Iterator<Item = &'s Item> + 's {
        self.body
            .iter()
            .filter(move |i| i.kind == ItemKind::Block && i.name == block_type)
    }
}

/// Result of [`parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// Top-level blocks and attributes in source order.
    pub items: Vec<Item>,
    /// Comments / blank lines after the last item (or the whole input when there is none).
    pub trailing: Span,
    /// Syntax errors in source order.
    pub errors: Vec<ParseError>,
}

impl Document {
    /// Top-level blocks of type `block_type`.
    pub fn blocks<'s>(&'s self, block_type: &'s str) -> impl Iterator<Item = &'s Item> + 's {
        self.items
            .iter()
            .filter(move |i| i.kind == ItemKind::Block && i.name == block_type)
    }

    /// Top-level segments followed by the trailing span: always an exact partition of the input.
    pub fn segments(&self) -> Vec<Span> {
        let mut out: Vec<Span> = self.items.iter().map(|i| i.segment).collect();
        out.push(self.trailing);
        out
    }
}

/// Byte offset of the next `\n` at or after `from` (or the input length).
fn line_end(b: &[u8], from: usize) -> usize {
    b.get(from..)
        .and_then(|rest| rest.iter().position(|c| *c == b'\n'))
        .map_or(b.len(), |p| from + p)
}

/// End of a `/* */` comment whose body starts at `from`: `(end, unclosed)`.
fn block_comment_end(b: &[u8], from: usize) -> (usize, bool) {
    b.get(from..)
        .and_then(|rest| rest.windows(2).position(|w| w == b"*/"))
        .map_or((b.len(), true), |p| (from + p + 2, false))
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c >= 0x80
}

/// A frame of the quoted-template scanner.
#[derive(Debug, Clone, Copy)]
enum Frame {
    /// Inside `"..."` literal text.
    Str,
    /// Inside `${ ... }` / `%{ ... }` with this many open braces.
    Interp(usize),
}

/// Scan a quoted template whose opening `"` ends right before `from`: `(end, unclosed)`.
/// A literal newline ends an unclosed string; newlines are allowed inside `${...}`.
fn scan_template(b: &[u8], from: usize) -> (usize, bool) {
    let mut stack = vec![Frame::Str];
    let mut i = from;
    while let Some(top) = stack.last().copied() {
        let Some(&c) = b.get(i) else {
            return (b.len(), true);
        };
        let next = b.get(i + 1).copied();
        match top {
            Frame::Str => match c {
                b'\\' => {
                    i += if matches!(next, None | Some(b'\n')) {
                        1
                    } else {
                        2
                    }
                }
                b'"' => {
                    stack.pop();
                    i += 1;
                }
                b'\n' => return (i, true),
                b'$' | b'%' if next == Some(c) && b.get(i + 2) == Some(&b'{') => i += 3,
                b'$' | b'%' if next == Some(b'{') => {
                    stack.push(Frame::Interp(1));
                    i += 2;
                }
                _ => i += 1,
            },
            Frame::Interp(depth) => match c {
                b'"' => {
                    stack.push(Frame::Str);
                    i += 1;
                }
                b'{' => {
                    stack.pop();
                    stack.push(Frame::Interp(depth + 1));
                    i += 1;
                }
                b'}' => {
                    stack.pop();
                    if depth > 1 {
                        stack.push(Frame::Interp(depth - 1));
                    }
                    i += 1;
                }
                b'#' => i = line_end(b, i),
                b'/' if next == Some(b'/') => i = line_end(b, i),
                b'/' if next == Some(b'*') => {
                    let (end, unclosed) = block_comment_end(b, i + 2);
                    if unclosed {
                        return (end, true);
                    }
                    i = end;
                }
                _ => i += 1,
            },
        }
    }
    (i, false)
}

/// If `<<` at `at` opens a heredoc, return `(end, unclosed)` of the whole heredoc.
fn scan_heredoc(b: &[u8], at: usize) -> Option<(usize, bool)> {
    let mut i = at + 2;
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    let marker_start = i;
    if !b.get(i).is_some_and(|c| is_ident_start(*c)) {
        return None;
    }
    while b.get(i).is_some_and(|c| is_ident_byte(*c)) {
        i += 1;
    }
    let marker = b.get(marker_start..i)?;
    if b.get(i) == Some(&b'\r') {
        i += 1;
    }
    if b.get(i) != Some(&b'\n') {
        return None;
    }
    let mut line_start = i + 1;
    while line_start < b.len() {
        let end = line_end(b, line_start);
        let line = b.get(line_start..end).unwrap_or_default();
        let indent = line
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count();
        let rest = line.get(indent..).unwrap_or_default();
        let trimmed_len = rest
            .iter()
            .rposition(|c| !matches!(c, b' ' | b'\t' | b'\r'))
            .map_or(0, |p| p + 1);
        if rest.get(..trimmed_len) == Some(marker) {
            return Some((line_start + indent + trimmed_len, false));
        }
        line_start = end + 1;
    }
    Some((b.len(), true))
}

/// End of a numeric literal starting with a digit at `from`.
fn scan_number(b: &[u8], from: usize) -> usize {
    let digits = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let mut i = digits(from);
    if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i = digits(i + 1);
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if b.get(j).is_some_and(u8::is_ascii_digit) {
            i = digits(j);
        }
    }
    i
}

/// Split `text` into tokens whose spans tile it exactly.
pub fn lex(text: &str) -> Vec<Token> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    if text.starts_with('\u{feff}') {
        out.push(Token {
            kind: TokKind::Space,
            start: 0,
            end: 3,
            unclosed: false,
        });
        i = 3;
    }
    while let Some(&c) = b.get(i) {
        let next = b.get(i + 1).copied();
        let mut unclosed = false;
        let (kind, end) = match c {
            b'\n' => (TokKind::Newline, i + 1),
            b' ' | b'\t' | b'\r' => {
                let run = b
                    .get(i..)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|c| matches!(c, b' ' | b'\t' | b'\r'))
                    .count();
                (TokKind::Space, i + run)
            }
            b'#' => (TokKind::LineComment, line_end(b, i)),
            b'/' if next == Some(b'/') => (TokKind::LineComment, line_end(b, i)),
            b'/' if next == Some(b'*') => {
                let (end, open) = block_comment_end(b, i + 2);
                unclosed = open;
                (TokKind::BlockComment, end)
            }
            b'"' => {
                let (end, open) = scan_template(b, i + 1);
                unclosed = open;
                (TokKind::Str, end)
            }
            b'<' if next == Some(b'<') => match scan_heredoc(b, i) {
                Some((end, open)) => {
                    unclosed = open;
                    (TokKind::Heredoc, end)
                }
                None => (TokKind::Punct, i + 2),
            },
            b'0'..=b'9' => (TokKind::Number, scan_number(b, i)),
            _ if is_ident_start(c) => {
                let run = b
                    .get(i..)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|c| is_ident_byte(**c))
                    .count();
                (TokKind::Ident, i + run)
            }
            b'{' => (TokKind::LBrace, i + 1),
            b'}' => (TokKind::RBrace, i + 1),
            b'[' => (TokKind::LBrack, i + 1),
            b']' => (TokKind::RBrack, i + 1),
            b'(' => (TokKind::LParen, i + 1),
            b')' => (TokKind::RParen, i + 1),
            b'=' if matches!(next, Some(b'=' | b'>')) => (TokKind::Punct, i + 2),
            b'=' => (TokKind::Equals, i + 1),
            b'!' | b'<' | b'>' if next == Some(b'=') => (TokKind::Punct, i + 2),
            b'&' | b'|' if next == Some(c) => (TokKind::Punct, i + 2),
            b'.' if next == Some(b'.') && b.get(i + 2) == Some(&b'.') => (TokKind::Punct, i + 3),
            b'.' | b',' | b'?' | b':' | b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'<' | b'>' => {
                (TokKind::Punct, i + 1)
            }
            _ => (TokKind::Invalid, i + 1),
        };
        let end = end.clamp(i + 1, b.len());
        out.push(Token {
            kind,
            start: i,
            end,
            unclosed,
        });
        i = end;
    }
    out
}

/// Parse `text` as HCL2 in `mode`. Never fails: problems are reported in [`Document::errors`].
pub fn parse(text: &str, mode: Mode) -> Document {
    let mut parser = Parser {
        text,
        toks: lex(text),
        pos: 0,
        lines: LineIndex::new(text),
        errors: Vec::new(),
        mode,
    };
    parser.lexical_errors();
    let (mut items, _) = parser.body(0);
    let trailing = assign_segments(text, &mut items);
    let mut errors = parser.errors;
    errors.sort_by_key(|e| (e.span.start, e.span.end));
    errors.dedup();
    Document {
        items,
        trailing,
        errors,
    }
}

/// Parse a `.tfvars` file.
pub fn parse_tfvars(text: &str) -> Document {
    parse(text, Mode::Vars)
}

/// Parse a `.tf` file.
pub fn parse_terraform(text: &str) -> Document {
    parse(text, Mode::Terraform)
}

/// Give every top-level item its lossless segment; returns the trailing span.
fn assign_segments(text: &str, items: &mut [Item]) -> Span {
    let b = text.as_bytes();
    let starts: Vec<usize> = items.iter().map(|i| i.span.start).collect();
    let mut prev = 0;
    for (idx, item) in items.iter_mut().enumerate() {
        let next_start = starts.get(idx + 1).copied().unwrap_or(b.len());
        let eol = line_end(b, item.span.end);
        let end = (eol + 1).min(b.len()).min(next_start).max(prev);
        item.segment = Span::new(prev, end);
        prev = end;
    }
    Span::new(prev, b.len())
}

/// Decode a quoted label token (`"..."`), returning `(value, has_interpolation)`.
fn decode_string(raw: &str) -> (String, bool) {
    let inner = raw.strip_prefix('"').unwrap_or(raw);
    let inner = inner.strip_suffix('"').unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut interp = false;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(u @ ('u' | 'U')) => {
                    let width = if u == 'u' { 4 } else { 8 };
                    let hex: String = (0..width).filter_map(|_| chars.next()).collect();
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    } else {
                        out.push('\\');
                        out.push(u);
                        out.push_str(&hex);
                    }
                }
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            '$' | '%' if chars.peek() == Some(&c) => {
                let mut ahead = chars.clone();
                ahead.next();
                if ahead.peek() == Some(&'{') {
                    chars.next();
                }
                out.push(c);
            }
            '$' | '%' if chars.peek() == Some(&'{') => {
                interp = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    (out, interp)
}

/// Closing token kind for an opening bracket.
fn closer_of(kind: TokKind) -> Option<TokKind> {
    match kind {
        TokKind::LBrace => Some(TokKind::RBrace),
        TokKind::LBrack => Some(TokKind::RBrack),
        TokKind::LParen => Some(TokKind::RParen),
        _ => None,
    }
}

/// Infix-only operators: each needs an operand on both sides.
const INFIX_OPS: &[&str] = &[
    "?", ":", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "+", "/", "%", "=>",
];

/// The previous significant token of an expression, for operator / operand checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prev {
    /// Nothing yet.
    Start,
    /// `(`, `[` or `{`.
    Open,
    /// `,`.
    Comma,
    /// An infix operator (see [`INFIX_OPS`]).
    Infix(Token),
    /// An operand, a closing bracket or any other punctuation.
    Other,
}

#[derive(Debug)]
struct Parser<'a> {
    text: &'a str,
    toks: Vec<Token>,
    pos: usize,
    lines: LineIndex,
    errors: Vec<ParseError>,
    mode: Mode,
}

impl Parser<'_> {
    fn error(&mut self, span: Span, message: impl Into<String>) {
        let (line, column) = self.lines.line_col(self.text, span.start);
        self.errors.push(ParseError {
            message: message.into(),
            span,
            line,
            column,
        });
    }

    fn cur(&self) -> Option<Token> {
        self.toks.get(self.pos).copied()
    }

    /// Span at the current token, or an empty span at the end of the input.
    fn here(&self) -> Span {
        self.cur()
            .map_or_else(|| Span::new(self.text.len(), self.text.len()), Token::span)
    }

    fn describe(&self, tok: Option<Token>) -> String {
        let Some(tok) = tok else {
            return "end of file".to_string();
        };
        let text = tok.span().text(self.text);
        match tok.kind {
            TokKind::Newline => "end of line".to_string(),
            TokKind::Str => "string".to_string(),
            TokKind::Heredoc => "heredoc".to_string(),
            TokKind::Number => format!("number {text}"),
            TokKind::Ident => format!("identifier '{text}'"),
            _ => format!("'{text}'"),
        }
    }

    fn skip_inline_trivia(&mut self) {
        while self.cur().is_some_and(Token::is_inline_trivia) {
            self.pos += 1;
        }
    }

    fn skip_trivia(&mut self) {
        while self.cur().is_some_and(Token::is_trivia) {
            self.pos += 1;
        }
    }

    /// Report unterminated strings / heredocs / comments and invalid characters anywhere.
    fn lexical_errors(&mut self) {
        let toks = std::mem::take(&mut self.toks);
        for tok in &toks {
            let text = tok.span().text(self.text);
            if tok.unclosed {
                let what = match tok.kind {
                    TokKind::Str => "unterminated string: missing closing '\"'".to_string(),
                    TokKind::BlockComment => "unterminated block comment: missing '*/'".to_string(),
                    _ => {
                        let marker = text.trim_start_matches("<<").trim_start_matches('-');
                        let marker = marker.lines().next().unwrap_or("").trim_end();
                        format!("unterminated heredoc: missing closing marker '{marker}'")
                    }
                };
                self.error(Span::new(tok.start, tok.start), what);
            } else if tok.kind == TokKind::Invalid {
                let msg = match text {
                    "'" => "invalid character '\\'': strings use double quotes".to_string(),
                    _ => format!("invalid character {text:?}"),
                };
                self.error(tok.span(), msg);
            }
        }
        self.toks = toks;
    }

    /// Parse a body until EOF (depth 0) or an unconsumed `}` (nested).
    /// Returns the items and the index of the closing `}` token, if any.
    fn body(&mut self, depth: usize) -> (Vec<Item>, Option<usize>) {
        let mut items: Vec<Item> = Vec::new();
        let mut close = None;
        loop {
            self.skip_trivia();
            let Some(tok) = self.cur() else { break };
            match tok.kind {
                TokKind::RBrace if depth > 0 => {
                    close = Some(self.pos);
                    break;
                }
                TokKind::RBrace => {
                    self.error(tok.span(), "unexpected '}' with no open block");
                    self.pos += 1;
                }
                TokKind::Ident => {
                    if let Some(item) = self.item(depth) {
                        items.push(item);
                        self.item_end(depth);
                    }
                }
                _ => {
                    let found = self.describe(Some(tok));
                    self.error(
                        tok.span(),
                        format!("expected an attribute or block, found {found}"),
                    );
                    self.recover_line(depth);
                }
            }
        }
        self.check_duplicates(&items);
        (items, close)
    }

    fn check_duplicates(&mut self, items: &[Item]) {
        let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
        for item in items.iter().filter(|i| i.kind == ItemKind::Attribute) {
            if let Some(first) = seen.get(item.name.as_str()) {
                let msg = format!(
                    "duplicate attribute '{}' (first defined on line {first})",
                    item.name
                );
                self.error(item.name_span, msg);
            } else {
                seen.insert(&item.name, item.start_line);
            }
        }
    }

    /// After an item: only trivia may follow on the same line (or the enclosing `}`).
    fn item_end(&mut self, depth: usize) {
        self.skip_inline_trivia();
        match self.cur() {
            None => {}
            Some(t) if t.kind == TokKind::Newline => self.pos += 1,
            Some(t) if t.kind == TokKind::RBrace && depth > 0 => {}
            tok => {
                let found = self.describe(tok);
                self.error(
                    self.here(),
                    format!("unexpected {found}: each attribute or block must end with a newline"),
                );
                self.recover_line(depth);
            }
        }
    }

    /// Skip to the end of the current line, keeping brackets balanced; stops before a `}` that
    /// would close the enclosing block.
    fn recover_line(&mut self, depth: usize) {
        let mut open = 0usize;
        while let Some(tok) = self.cur() {
            match tok.kind {
                TokKind::Newline if open == 0 => return,
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen if open == 0 => {
                    if tok.kind == TokKind::RBrace && depth > 0 {
                        return;
                    }
                }
                TokKind::LBrace | TokKind::LBrack | TokKind::LParen => open += 1,
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen => open -= 1,
                _ => {}
            }
            self.pos += 1;
        }
    }

    /// Parse one attribute or block starting at the current identifier.
    fn item(&mut self, depth: usize) -> Option<Item> {
        let name_tok = self.cur()?;
        let name = name_tok.span().text(self.text).to_string();
        self.pos += 1;
        self.skip_inline_trivia();
        match self.cur().map(|t| t.kind) {
            Some(TokKind::Equals) => {
                self.pos += 1;
                let value = self.expression();
                if value.is_none() {
                    let found = self.describe(self.cur());
                    self.error(
                        self.here(),
                        format!("expected a value for attribute '{name}', found {found}"),
                    );
                }
                let end = value.map_or(name_tok.end, |v| v.end);
                Some(self.make_item(ItemKind::Attribute, name, name_tok, Vec::new(), end, value))
            }
            Some(TokKind::Str | TokKind::Ident | TokKind::LBrace) => {
                self.block(depth, name, name_tok)
            }
            _ => {
                let found = self.describe(self.cur());
                self.error(
                    self.here(),
                    format!("expected '=' or '{{' after '{name}', found {found}"),
                );
                self.recover_line(depth);
                None
            }
        }
    }

    fn make_item(
        &self,
        kind: ItemKind,
        name: String,
        name_tok: Token,
        labels: Vec<Label>,
        end: usize,
        value: Option<Span>,
    ) -> Item {
        let span = Span::new(name_tok.start, end);
        Item {
            kind,
            name,
            name_span: name_tok.span(),
            labels,
            span,
            value,
            body: Vec::new(),
            start_line: self.lines.line(span.start),
            end_line: self.lines.line(span.end.saturating_sub(1).max(span.start)),
            segment: span,
        }
    }

    /// Parse labels and `{ body }` of a block whose type identifier was just consumed.
    fn block(&mut self, depth: usize, name: String, name_tok: Token) -> Option<Item> {
        let mut labels = Vec::new();
        while let Some(tok) = self.cur() {
            let raw = tok.span().text(self.text);
            match tok.kind {
                TokKind::Str => {
                    let (value, interp) = decode_string(raw);
                    if interp {
                        self.error(
                            tok.span(),
                            "block labels must be literal strings, not templates",
                        );
                    }
                    labels.push(Label {
                        value,
                        span: tok.span(),
                    });
                }
                TokKind::Ident => labels.push(Label {
                    value: raw.to_string(),
                    span: tok.span(),
                }),
                _ => break,
            }
            self.pos += 1;
            self.skip_inline_trivia();
        }
        let Some(open) = self.cur().filter(|t| t.kind == TokKind::LBrace) else {
            let found = self.describe(self.cur());
            self.error(
                self.here(),
                format!("expected '{{' to open block '{name}', found {found}"),
            );
            self.recover_line(depth);
            return None;
        };
        self.pos += 1;
        self.check_block_header(depth, &name, name_tok, &labels);
        let (body, close) = if depth + 1 > MAX_NESTING {
            self.error(
                open.span(),
                format!("blocks nested more than {MAX_NESTING} levels deep"),
            );
            (Vec::new(), self.skip_balanced())
        } else {
            self.body(depth + 1)
        };
        let end = if let Some(close_idx) = close {
            self.pos = close_idx + 1;
            self.toks.get(close_idx).map_or(open.end, |t| t.end)
        } else {
            self.error(
                open.span(),
                format!("unclosed block '{name}': missing '}}'"),
            );
            self.toks
                .iter()
                .rev()
                .find(|t| !t.is_trivia())
                .map_or(open.end, |t| t.end.max(open.end))
        };
        let mut item = self.make_item(ItemKind::Block, name, name_tok, labels, end, None);
        item.body = body;
        Some(item)
    }

    fn check_block_header(&mut self, depth: usize, name: &str, name_tok: Token, labels: &[Label]) {
        if depth != 0 {
            return;
        }
        match self.mode {
            Mode::Vars => self.error(
                name_tok.span(),
                format!(
                    "blocks are not allowed in variable definitions files, found block '{name}'"
                ),
            ),
            Mode::Terraform => {
                if let Some(want) = terraform_label_count(name)
                    && want != labels.len()
                {
                    let noun = if want == 1 { "label" } else { "labels" };
                    self.error(
                        name_tok.span(),
                        format!(
                            "'{name}' block requires {want} {noun}, found {}",
                            labels.len()
                        ),
                    );
                }
            }
            Mode::Generic => {}
        }
    }

    /// Skip a too-deeply nested body (the `{` is consumed): returns the index of the matching
    /// `}`, or `None` at end of input.
    fn skip_balanced(&mut self) -> Option<usize> {
        let mut depth = 1usize;
        while let Some(tok) = self.cur() {
            match tok.kind {
                TokKind::LBrace => depth += 1,
                TokKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(self.pos);
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
        None
    }

    /// Report an infix operator with no left operand (`1 ? : 2`, `(== 1)`) or no right operand
    /// (`(1 + )`, `[1 +, 2]`); returns the new [`Prev`] state after `tok`.
    fn check_operand(&mut self, prev: Prev, tok: Token) -> Prev {
        let text = tok.span().text(self.text);
        let infix = tok.kind == TokKind::Punct && INFIX_OPS.contains(&text);
        let closes = matches!(
            tok.kind,
            TokKind::RBrace | TokKind::RBrack | TokKind::RParen
        ) || text == ",";
        if infix
            && matches!(
                prev,
                Prev::Start | Prev::Open | Prev::Comma | Prev::Infix(_)
            )
        {
            self.error(
                tok.span(),
                format!("expected an expression before '{text}'"),
            );
        } else if let (true, Prev::Infix(op)) = (closes, prev) {
            let op_text = op.span().text(self.text);
            self.error(
                op.span(),
                format!("expected an expression after '{op_text}'"),
            );
        }
        match tok.kind {
            _ if infix => Prev::Infix(tok),
            TokKind::LBrace | TokKind::LBrack | TokKind::LParen => Prev::Open,
            _ if text == "," => Prev::Comma,
            _ => Prev::Other,
        }
    }

    /// Consume an expression up to a newline / `}` outside brackets; returns its trimmed span.
    /// Two adjacent operands outside brackets (`a = 1 b = 2`) also end it, so the caller
    /// reports the missing newline.
    fn expression(&mut self) -> Option<Span> {
        let mut stack: Vec<(TokKind, Token)> = Vec::new();
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        let mut after_operand = false;
        let mut prev = Prev::Start;
        let mut too_deep = false;
        while let Some(tok) = self.cur() {
            let starts_operand = matches!(
                tok.kind,
                TokKind::Ident | TokKind::Number | TokKind::Str | TokKind::Heredoc
            );
            if stack.is_empty() && after_operand && starts_operand {
                break;
            }
            match tok.kind {
                TokKind::Newline | TokKind::RBrace if stack.is_empty() => break,
                TokKind::LBrace | TokKind::LBrack | TokKind::LParen => {
                    if stack.len() >= MAX_NESTING && !too_deep {
                        too_deep = true;
                        self.error(
                            tok.span(),
                            format!("expression nested more than {MAX_NESTING} levels deep"),
                        );
                    }
                    if let Some(closer) = closer_of(tok.kind) {
                        stack.push((closer, tok));
                    }
                }
                TokKind::RBrack | TokKind::RParen if stack.is_empty() => {
                    let found = self.describe(Some(tok));
                    self.error(
                        tok.span(),
                        format!("unexpected {found} with no opening bracket"),
                    );
                }
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen => {
                    if let Some((want, opener)) = stack.pop()
                        && want != tok.kind
                    {
                        let found = self.describe(Some(tok));
                        let opened = self.describe(Some(opener));
                        self.error(
                            tok.span(),
                            format!(
                                "mismatched {found}: {opened} on line {} is not closed by it",
                                self.lines.line(opener.start)
                            ),
                        );
                    }
                }
                _ => {}
            }
            if stack.is_empty() && !tok.is_trivia() {
                after_operand = starts_operand
                    || matches!(
                        tok.kind,
                        TokKind::RBrace | TokKind::RBrack | TokKind::RParen
                    );
            }
            if !tok.is_trivia() {
                prev = self.check_operand(prev, tok);
                first.get_or_insert(tok.start);
                last = tok.end;
            }
            self.pos += 1;
        }
        if let Prev::Infix(op) = prev {
            let text = op.span().text(self.text);
            self.error(op.span(), format!("expected an expression after '{text}'"));
        }
        for (_, opener) in stack {
            let found = self.describe(Some(opener));
            self.error(opener.span(), format!("unclosed {found}"));
        }
        first.map(|start| Span::new(start, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<TokKind> {
        lex(text)
            .into_iter()
            .filter(|t| !t.is_trivia())
            .map(|t| t.kind)
            .collect()
    }

    /// Structural invariants that must hold for ANY input.
    fn check_invariants(text: &str, mode: Mode) -> Document {
        let toks = lex(text);
        let mut at = 0;
        for t in &toks {
            assert_eq!(t.start, at, "tokens must tile the input");
            assert!(t.end > t.start, "tokens are never empty");
            assert!(text.get(t.start..t.end).is_some(), "token on char boundary");
            at = t.end;
        }
        assert_eq!(at, text.len());
        let doc = parse(text, mode);
        let mut rebuilt = String::new();
        let mut at = 0;
        for seg in doc.segments() {
            assert_eq!(seg.start, at, "segments must be contiguous");
            rebuilt.push_str(seg.text(text));
            at = seg.end;
        }
        assert_eq!(rebuilt, text, "segments must reproduce the input");
        for item in &doc.items {
            assert!(item.segment.start <= item.span.start && item.span.end <= item.segment.end);
            assert!(item.start_line <= item.end_line);
        }
        for e in &doc.errors {
            assert!(e.line >= 1 && e.column >= 1);
            assert!(e.span.end <= text.len());
        }
        doc
    }

    fn messages(doc: &Document) -> Vec<String> {
        doc.errors.iter().map(ToString::to_string).collect()
    }

    const SAMPLE: &str = r#"# Main configuration
terraform {
  required_version = ">= 1.5"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
}

provider "aws" {
  region = var.region // inline comment
}

/* multi
   line */
variable "region" {
  type    = string
  default = "us-east-1"
}

locals {
  name = "${var.prefix}-${lookup(var.m, "}", "x")}"
  tags = { Env = "prod", "Team" = "core" }
  list = [
    1,
    2.5e3,
  ]
}

data "aws_ami" "ubuntu" {
  most_recent = true
  filter {
    name   = "name"
    values = ["ubuntu-*"]
  }
}

resource "aws_instance" "web" {
  ami           = data.aws_ami.ubuntu.id
  user_data     = <<-EOT
    #!/bin/bash
    echo "${local.name}" }
  EOT
  count = length(var.x) > 0 ? 1 : 0
}

module "vpc" {
  source = "./vpc"
}

output "ip" {
  value = aws_instance.web[0].public_ip
}

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

import {
  to = aws_instance.web
  id = "i-123"
}
# trailing comment
"#;

    #[test]
    fn sample_parses_cleanly_with_exact_lines() {
        let doc = check_invariants(SAMPLE, Mode::Terraform);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        let got: Vec<(String, u32, u32)> = doc
            .items
            .iter()
            .map(|i| (i.address(), i.start_line, i.end_line))
            .collect();
        let want = [
            ("terraform", 2, 10),
            ("provider.aws", 12, 14),
            ("variable.region", 18, 21),
            ("locals", 23, 30),
            ("data.aws_ami.ubuntu", 32, 38),
            ("resource.aws_instance.web", 40, 47),
            ("module.vpc", 49, 51),
            ("output.ip", 53, 55),
            ("moved", 57, 60),
            ("import", 62, 65),
        ];
        let want: Vec<(String, u32, u32)> = want
            .iter()
            .map(|(a, s, e)| ((*a).to_string(), *s, *e))
            .collect();
        assert_eq!(got, want);
        for item in &doc.items {
            assert!(item.span.text(SAMPLE).starts_with(&item.name));
            assert!(item.span.text(SAMPLE).ends_with('}'));
        }
        // Leading comments belong to the following item's segment.
        let var = &doc.items[2];
        assert!(var.segment.text(SAMPLE).contains("/* multi"));
        assert_eq!(doc.trailing.text(SAMPLE), "# trailing comment\n");
    }

    #[test]
    fn nested_blocks_and_attribute_values() {
        let doc = parse(SAMPLE, Mode::Terraform);
        let tf = &doc.items[0];
        let providers: Vec<&Item> = tf.blocks("required_providers").collect();
        assert_eq!(providers.len(), 1);
        let aws = providers[0].attribute("aws").unwrap();
        assert!(aws.value.unwrap().text(SAMPLE).starts_with('{'));
        assert!(aws.value.unwrap().text(SAMPLE).ends_with('}'));
        assert_eq!((aws.start_line, aws.end_line), (5, 8));

        let locals = &doc.items[3];
        let name = locals.attribute("name").unwrap();
        assert_eq!(
            name.value.unwrap().text(SAMPLE),
            r#""${var.prefix}-${lookup(var.m, "}", "x")}""#
        );
        let list = locals.attribute("list").unwrap();
        assert_eq!(
            list.value.unwrap().text(SAMPLE),
            "[\n    1,\n    2.5e3,\n  ]"
        );

        let data = &doc.items[4];
        assert_eq!(data.labels[0].value, "aws_ami");
        assert_eq!(data.labels[0].span.text(SAMPLE), "\"aws_ami\"");
        let filter = data.blocks("filter").next().unwrap();
        assert_eq!((filter.start_line, filter.end_line), (34, 37));

        let web = &doc.items[5];
        let user_data = web.attribute("user_data").unwrap();
        let v = user_data.value.unwrap().text(SAMPLE);
        assert!(v.starts_with("<<-EOT\n") && v.ends_with("EOT"));
        assert_eq!((user_data.start_line, user_data.end_line), (42, 45));
        assert!(web.attribute("count").is_some());
        let provider = &doc.items[1];
        assert_eq!(
            provider
                .attribute("region")
                .unwrap()
                .value
                .unwrap()
                .text(SAMPLE),
            "var.region"
        );
    }

    #[test]
    fn comments_of_every_style() {
        let text = "# hash\n// slashes\n/* block\n */ a = 1 # after\nb = 2 /* x */\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        assert_eq!(doc.items.len(), 2);
        assert_eq!(doc.items[0].name, "a");
        assert_eq!(doc.items[0].start_line, 4);
        assert_eq!(doc.items[0].value.unwrap().text(text), "1");
        assert_eq!(
            doc.items[0].segment.text(text),
            "# hash\n// slashes\n/* block\n */ a = 1 # after\n"
        );
        assert_eq!(doc.items[1].value.unwrap().text(text), "2");
        assert_eq!(
            kinds("a // c\nb # d\n/* e */"),
            vec![TokKind::Ident, TokKind::Ident]
        );
    }

    #[test]
    fn template_strings_lex_as_one_token() {
        let cases = [
            r#""plain""#,
            r#""esc \" quote \\""#,
            r#""${a}""#,
            r#""${ {a = "}"}["a"] }""#,
            r#""%{ if x }yes%{ else }no%{ endif }""#,
            r#""$${not_interp} %%{nope}""#,
            "\"${a +\n b}\"",
            r#""${"nested ${"deep"}"}""#,
            r#""${a # c }
}""#,
        ];
        for case in cases {
            let toks = lex(case);
            assert_eq!(toks.len(), 1, "{case}: {toks:?}");
            assert_eq!(toks[0].kind, TokKind::Str);
            assert!(!toks[0].unclosed, "{case}");
        }
    }

    #[test]
    fn heredocs_plain_and_indented() {
        let text = "a = <<EOF\nline ${x}\n  }\nEOF\nb = <<-EOT\n    indented\n    EOT\nc = 1\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        let names: Vec<_> = doc
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.start_line, i.end_line))
            .collect();
        assert_eq!(names, vec![("a", 1, 4), ("b", 5, 7), ("c", 8, 8)]);
        assert_eq!(
            doc.items[1].value.unwrap().text(text),
            "<<-EOT\n    indented\n    EOT"
        );
        // Marker text inside the body that is not alone on its line does not close it.
        let text = "a = <<EOF\nEOFX\n x EOF\nEOF\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty());
        assert_eq!(doc.items[0].end_line, 4);
        // CRLF line endings.
        let text = "a = <<EOF\r\nbody\r\nEOF\r\nb = 2\r\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        assert_eq!(doc.items.len(), 2);
        // `<<` not followed by a marker + newline is not a heredoc.
        assert_eq!(
            kinds("a << b"),
            vec![TokKind::Ident, TokKind::Punct, TokKind::Ident]
        );
    }

    #[test]
    fn tfvars_attributes() {
        let text = "region = \"us-east-1\"\ncounts = {\n  a = 1\n  b = [1, 2]\n}\nenabled = true\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        let got: Vec<_> = doc
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.start_line, i.end_line))
            .collect();
        assert_eq!(
            got,
            vec![("region", 1, 1), ("counts", 2, 5), ("enabled", 6, 6)]
        );
        assert!(doc.items.iter().all(|i| i.kind == ItemKind::Attribute));
        assert_eq!(doc.items[0].segment.text(text), "region = \"us-east-1\"\n");
    }

    #[test]
    fn one_line_blocks_and_ident_labels() {
        let text =
            "variable \"x\" { default = 1 }\nlocals {}\nblock ident_label \"two\" { a = [1] }\n";
        let doc = check_invariants(text, Mode::Generic);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        assert_eq!(doc.items.len(), 3);
        assert_eq!(
            doc.items[0]
                .attribute("default")
                .unwrap()
                .value
                .unwrap()
                .text(text),
            "1"
        );
        assert!(doc.items[1].body.is_empty());
        assert_eq!(doc.items[2].address(), "block.ident_label.two");
    }

    #[test]
    fn label_decoding() {
        assert_eq!(
            decode_string(r#""a\"b\\c\n""#),
            ("a\"b\\c\n".to_string(), false)
        );
        // Built at runtime so the source holds no literal unicode-escape sequence.
        let escaped = ["\"", "\\", "u00e9", "\\", "U0001F600", "\""].concat();
        assert_eq!(decode_string(&escaped), ("é😀".to_string(), false));
        assert_eq!(decode_string(r#""$${x}""#), ("${x}".to_string(), false));
        assert!(decode_string(r#""${x}""#).1);
        assert_eq!(decode_string(r#""\uZZ""#).0, "\\uZZ");
        let doc = parse("resource \"${x}\" \"y\" {}\n", Mode::Terraform);
        assert_eq!(
            messages(&doc),
            vec!["1:10: block labels must be literal strings, not templates"]
        );
    }

    #[test]
    fn syntax_errors_have_exact_positions() {
        let cases: &[(&str, Mode, &[&str])] = &[
            (
                "a = \"open\nb = 1\n",
                Mode::Vars,
                &["1:5: unterminated string: missing closing '\"'"],
            ),
            (
                "a = 1\n/* never\n",
                Mode::Vars,
                &["2:1: unterminated block comment: missing '*/'"],
            ),
            (
                "a = <<EOF\nbody\n",
                Mode::Vars,
                &["1:5: unterminated heredoc: missing closing marker 'EOF'"],
            ),
            (
                "resource \"a\" \"b\" {\n  x = 1\n",
                Mode::Terraform,
                &["1:18: unclosed block 'resource': missing '}'"],
            ),
            (
                "a = 1\n}\n",
                Mode::Vars,
                &["2:1: unexpected '}' with no open block"],
            ),
            (
                "foo bar\n",
                Mode::Generic,
                &["1:8: expected '{' to open block 'foo', found end of line"],
            ),
            (
                "foo\n",
                Mode::Generic,
                &["1:4: expected '=' or '{' after 'foo', found end of line"],
            ),
            (
                "a =\n",
                Mode::Vars,
                &["1:4: expected a value for attribute 'a', found end of line"],
            ),
            (
                "a = 'x'\n",
                Mode::Vars,
                &[
                    "1:5: invalid character '\\'': strings use double quotes",
                    "1:7: invalid character '\\'': strings use double quotes",
                ],
            ),
            (
                "a = [1, 2)\n",
                Mode::Vars,
                &["1:10: mismatched ')': '[' on line 1 is not closed by it"],
            ),
            ("a = (1\n", Mode::Vars, &["1:5: unclosed '('"]),
            (
                "a = 1)\n",
                Mode::Vars,
                &["1:6: unexpected ')' with no opening bracket"],
            ),
            (
                "a = 1 b = 2\n",
                Mode::Vars,
                &[
                    "1:7: unexpected identifier 'b': each attribute or block must end with a newline",
                ],
            ),
            (
                "a = f(x) b\n",
                Mode::Vars,
                &[
                    "1:10: unexpected identifier 'b': each attribute or block must end with a newline",
                ],
            ),
            (
                "a = { k = 1 } \"s\"\n",
                Mode::Vars,
                &["1:15: unexpected string: each attribute or block must end with a newline"],
            ),
            (
                "x = 1 ? : 2\n",
                Mode::Vars,
                &["1:9: expected an expression before ':'"],
            ),
            (
                "x = (1 + )\n",
                Mode::Vars,
                &["1:8: expected an expression after '+'"],
            ),
            (
                "r \"a\" { x = 1 + }\n",
                Mode::Generic,
                &["1:15: expected an expression after '+'"],
            ),
            (
                "x = [== 1, 2]\n",
                Mode::Vars,
                &["1:6: expected an expression before '=='"],
            ),
            (
                "= 1\n",
                Mode::Vars,
                &["1:1: expected an attribute or block, found '='"],
            ),
            (
                "a = 1\na = 2\n",
                Mode::Vars,
                &["2:1: duplicate attribute 'a' (first defined on line 1)"],
            ),
            (
                "x {\n}\n",
                Mode::Vars,
                &["1:1: blocks are not allowed in variable definitions files, found block 'x'"],
            ),
            (
                "resource \"only_type\" {}\n",
                Mode::Terraform,
                &["1:1: 'resource' block requires 2 labels, found 1"],
            ),
            (
                "variable {}\n",
                Mode::Terraform,
                &["1:1: 'variable' block requires 1 label, found 0"],
            ),
            ("  é = ;\n", Mode::Vars, &["1:7: invalid character \";\""]),
        ];
        for (text, mode, want) in cases {
            let doc = check_invariants(text, *mode);
            assert_eq!(messages(&doc), *want, "input {text:?}");
        }
    }

    #[test]
    fn valid_expressions_are_not_flagged() {
        let text = r#"locals {
  a = var.x ? -1 : !var.y
  b = [for s in var.list : upper(s) if s != ""]
  c = { for k, v in var.m : k => v... }
  d = aws_instance.web[*].id
  e = var.obj.*.name
  f = merge(var.a, var.b...)
  g = { "k" : 1, k2 = 2 }
  h = (1 + 2) * 3 / 4 % 5 - -6
  i = a == b && c != d || e <= f && g >= h && i < j && k > l
  j = [1, 2,]
  k = templatefile("${path.module}/x.tpl", { a = 1 })
  l = <<-EOT
    ${a} + ? :
  EOT
}
"#;
        let doc = check_invariants(text, Mode::Generic);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        assert_eq!(doc.items[0].body.len(), 12);
    }

    #[test]
    fn recovery_keeps_later_items() {
        let text = "a = \nb = = 2\nblock {\n  ??? junk\n  ok = 1\n}\nc = 3\n";
        let doc = check_invariants(text, Mode::Generic);
        let names: Vec<_> = doc.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "block", "c"]);
        assert!(doc.items[2].attribute("ok").is_some());
        assert_eq!(doc.errors.len(), 2, "{:?}", messages(&doc));
    }

    #[test]
    fn bom_crlf_and_unicode() {
        let text = "\u{feff}név = \"ünï\"\r\nb = 1\r\n";
        let doc = check_invariants(text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
        assert_eq!(doc.items[0].name, "név");
        assert_eq!(doc.items[1].start_line, 2);
        let lines = LineIndex::new("ab\néé x");
        assert_eq!(lines.line_col("ab\néé x", 8), (2, 4));
        assert_eq!(lines.line(1_000), 2);
    }

    #[test]
    fn mode_for_path() {
        assert_eq!(Mode::for_path("main.tf"), Some(Mode::Terraform));
        assert_eq!(Mode::for_path("env/prod.TFVARS"), Some(Mode::Vars));
        assert_eq!(Mode::for_path("build.pkr.hcl"), Some(Mode::Generic));
        assert_eq!(Mode::for_path("main.rs"), None);
        assert!(is_hcl_path("a.tf") && !is_hcl_path("a.tf.json"));
    }

    #[test]
    fn hostile_deep_block_nesting() {
        let depth = 20_000;
        let mut text = "a {\n".repeat(depth);
        text.push_str(&"}\n".repeat(depth));
        let doc = check_invariants(&text, Mode::Generic);
        assert_eq!(doc.items.len(), 1);
        assert_eq!(
            messages(&doc),
            vec![format!(
                "{}:3: blocks nested more than {MAX_NESTING} levels deep",
                MAX_NESTING + 1
            )]
        );
        // Truncated: never closed.
        let doc = check_invariants(&"a {\n".repeat(depth), Mode::Generic);
        assert!(!doc.errors.is_empty());
    }

    #[test]
    fn hostile_deep_brackets_and_templates() {
        let n = 100_000;
        let text = format!("a = {}{}\n", "[".repeat(n), "]".repeat(n));
        let doc = check_invariants(&text, Mode::Vars);
        assert_eq!(
            messages(&doc),
            vec![format!(
                "1:{}: expression nested more than {MAX_NESTING} levels deep",
                MAX_NESTING + 5
            )]
        );
        let ok = format!(
            "a = {}{}\n",
            "[".repeat(MAX_NESTING),
            "]".repeat(MAX_NESTING)
        );
        assert!(check_invariants(&ok, Mode::Vars).errors.is_empty());
        let text = format!("a = {}\n", "(".repeat(n));
        let doc = check_invariants(&text, Mode::Vars);
        assert_eq!(doc.errors.len(), n + 1);
        let text = format!("a = {}\n", "\"${".repeat(n));
        let doc = check_invariants(&text, Mode::Vars);
        assert!(!doc.errors.is_empty());
        let text = format!("a = \"{}{}\"\n", "${\"".repeat(n), "\"}".repeat(n));
        let doc = check_invariants(&text, Mode::Vars);
        assert!(doc.errors.is_empty(), "{:?}", &messages(&doc)[..1]);
        let text = format!("a = \"${{{}}}\"\n", "{".repeat(n));
        check_invariants(&text, Mode::Vars);
    }

    #[test]
    fn every_truncation_of_the_sample_is_safe() {
        for (cut, _) in SAMPLE.char_indices() {
            let prefix = &SAMPLE[..cut];
            check_invariants(prefix, Mode::Terraform);
            check_invariants(prefix, Mode::Vars);
        }
    }

    #[test]
    fn pseudo_random_inputs_never_panic() {
        const ALPHABET: &[&str] = &[
            "a", "b", "=", "{", "}", "[", "]", "(", ")", "\"", "${", "%{", "$${", "\\", "\n", " ",
            "#", "//", "/*", "*/", "<<", "<<-", "EOF", "\nEOF\n", "1", ".", ",", "'", ";", "é",
            "\r", "\u{feff}", "-", "resource", "\"x\"",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..3_000 {
            let mut text = String::new();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = usize::try_from(state % 64).unwrap();
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let idx = usize::try_from(state % (ALPHABET.len() as u64)).unwrap();
                text.push_str(ALPHABET[idx]);
            }
            for mode in [Mode::Terraform, Mode::Vars, Mode::Generic] {
                check_invariants(&text, mode);
            }
        }
    }

    #[test]
    fn empty_and_trivia_only_inputs() {
        for text in ["", "\n\n", "# only\n", "/* c */", "\u{feff}"] {
            let doc = check_invariants(text, Mode::Terraform);
            assert!(doc.items.is_empty());
            assert!(doc.errors.is_empty(), "{text:?}");
            assert_eq!(doc.trailing, Span::new(0, text.len()));
        }
    }

    #[test]
    fn segments_without_trailing_newline() {
        let text = "a = 1\n\n# lead\nb = 2";
        let doc = check_invariants(text, Mode::Vars);
        assert_eq!(doc.items[0].segment.text(text), "a = 1\n");
        assert_eq!(doc.items[1].segment.text(text), "\n# lead\nb = 2");
        assert!(doc.trailing.is_empty());
    }

    #[test]
    fn seam_partition_first_error_code_mask() {
        let text = "# lead\nvariable \"a\" {\n  default = <<EOF\n}\nEOF\n}\nb = 1 # c\n\n# tail\n";
        let chunks = partition(text);
        let parts: Vec<&str> = chunks.iter().map(|c| &text[c.start..c.end]).collect();
        assert_eq!(
            parts,
            vec![
                "# lead\nvariable \"a\" {\n  default = <<EOF\n}\nEOF\n}\n",
                "b = 1 # c\n",
                "\n# tail\n",
            ]
        );
        assert!(partition("").is_empty());
        assert_eq!(partition("\n"), vec![Chunk { start: 0, end: 1 }]);
        assert_eq!(partition("a = 1"), vec![Chunk { start: 0, end: 5 }]);

        assert_eq!(first_error(parts[0]), None);
        let err = first_error("x {\n  y = \"open\n}\n").unwrap();
        assert_eq!((err.line, err.column), (2, 7));
        assert!(err.message.contains("unterminated string"), "{err}");
        let err = first_error("x = [1,\n 2\n").unwrap();
        assert_eq!(err.line, 1);

        let mask = code_mask("a = \"#x\" # c\n/* d */b");
        let code: String = "a = \"#x\" # c\n/* d */b"
            .bytes()
            .zip(&mask)
            .filter(|(_, m)| **m)
            .map(|(b, _)| char::from(b))
            .collect();
        assert_eq!(code, "a = \"#x\" \nb");
        assert_eq!(line_of("a\nb\nc", 4), 3);
        assert_eq!(line_of("a", 99), 1);
    }
}
