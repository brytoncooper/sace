//! Strict TOML 1.0 parser, validator and section partitioner.
//!
//! Symbols: each top-level `key = value` before the first header, and each `[table]` /
//! `[[array.of.tables]]` header with everything up to the next one (so `[dependencies]` and
//! `[dev-dependencies]` are separate symbols). Comment lines directly above a statement belong to
//! it. Validation covers the whole TOML 1.0 grammar (strings, numbers, date-times, arrays,
//! inline tables) and the table-definition rules: duplicate keys, duplicate tables, tables
//! redefined across `[header]` / dotted-key / inline forms and arrays of tables.

use crate::part::{Issue, line_of};
use std::collections::BTreeMap;

/// One top-level TOML statement (a header, a `key = value` or a comment-only line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// `key`, `table`, `array_table` or `comment` (a comment-only line).
    pub kind: &'static str,
    /// Normalised display (`name`, `[dependencies]`, `[[bin]]`, `[profile.dev.package."*"]`).
    pub display: String,
    /// Value kind of a `key` (`string`, `number`, `bool`, `datetime`, `array`, `table`).
    pub value: &'static str,
    /// Byte offset of the statement.
    pub at: usize,
}

/// Parse `text`: `Ok((statements, definition conflicts))` when the syntax is valid, otherwise
/// `Err(every issue)` (the syntax error, where parsing stopped, comes last).
pub fn parse(text: &str) -> Result<(Vec<Statement>, Vec<Issue>), Vec<Issue>> {
    let mut p = Parser::new(text);
    match p.run() {
        Ok(()) => Ok((p.statements, p.issues)),
        Err(e) => {
            p.issues.push(e);
            Err(p.issues)
        }
    }
}

/// The first syntax error (parsing stops there) plus every table / key definition conflict.
pub fn check(text: &str) -> Vec<Issue> {
    let mut out = match parse(text) {
        Ok((_, issues)) | Err(issues) => issues,
    };
    out.sort_by_key(|i| i.offset);
    out
}

/// Lossless partition of `text`, or `None` when it has a TOML syntax error.
pub fn partition(text: &str) -> Option<Vec<crate::part::Part>> {
    let (statements, _) = parse(text).ok()?;
    let mut chunker = crate::part::LineChunker::new(text);
    let mut comments = std::collections::BTreeSet::new();
    let mut in_root = true;
    for st in &statements {
        let line = chunker.line_at(st.at);
        match st.kind {
            "comment" => {
                comments.insert(line);
            }
            "key" if in_root => chunker.anchor(
                line,
                crate::part::Part::new("key", &st.display, st.value, 0, 0),
            ),
            "key" => {}
            kind => {
                in_root = false;
                let path = st
                    .display
                    .trim_matches(|c| c == '[' || c == ']')
                    .to_string();
                let value = if kind == "table" { "table" } else { "array" };
                let mut part = crate::part::Part::new(kind, &st.display, value, 0, 0);
                part.path = path;
                chunker.anchor(line, part);
            }
        }
    }
    let mut parts = chunker.finish(|idx, _| comments.contains(&idx));
    crate::part::dedupe_names(&mut parts);
    Some(parts)
}

/// What a key of the TOML document tree is, with the byte offset that defined it.
#[derive(Debug)]
enum Node {
    /// A plain value (also a static array), its kind, and its decoded value.
    Value(usize, &'static str, Value),
    /// A table only created as the prefix of a header (`[a.b]` creates `a`).
    Implicit(usize, BTreeMap<String, Node>),
    /// A table defined by a `[header]`.
    Header(usize, BTreeMap<String, Node>),
    /// A table defined by dotted keys (`a.b = 1` defines `a`).
    Dotted(usize, BTreeMap<String, Node>),
    /// An inline table `{ ... }` (closed for extension).
    Inline(usize, BTreeMap<String, Node>),
    /// An array of tables `[[a]]`.
    Array(usize, Vec<BTreeMap<String, Node>>),
}

/// Strict TOML 1.0 recursive-descent parser over bytes.
#[derive(Debug)]
struct Parser<'a> {
    src: &'a str,
    s: &'a [u8],
    i: usize,
    root: BTreeMap<String, Node>,
    /// Path of the table the following `key = value` lines go to (`None` after a bad header).
    current: Option<Vec<String>>,
    statements: Vec<Statement>,
    issues: Vec<Issue>,
}

impl<'a> Parser<'a> {
    const MAX_DEPTH: usize = 128;

    fn new(src: &'a str) -> Self {
        Self {
            src,
            s: src.as_bytes(),
            i: usize::from(src.starts_with('\u{feff}')) * 3,
            root: BTreeMap::new(),
            current: Some(Vec::new()),
            statements: Vec::new(),
            issues: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn at(&self, k: usize) -> Option<u8> {
        self.s.get(self.i + k).copied()
    }

    fn found(&self) -> String {
        match self.src.get(self.i..).and_then(|r| r.chars().next()) {
            None => "end of file".into(),
            Some('\n') => "end of line".into(),
            Some(c) => format!("`{}`", c.escape_debug()),
        }
    }

    fn spaces(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    /// Consume a comment starting at `#` (control characters are invalid in comments).
    fn comment(&mut self) -> Result<(), Issue> {
        while let Some(b) = self.peek() {
            if b == b'\n' || (b == b'\r' && self.at(1) == Some(b'\n')) {
                break;
            }
            if (b < 0x20 && b != b'\t') || b == 0x7f {
                return Err(Issue::new(
                    self.i,
                    "control character in comment",
                    "remove it",
                ));
            }
            self.i += 1;
        }
        Ok(())
    }

    /// Consume a line break; `false` at end of input.
    fn newline(&mut self) -> bool {
        match (self.peek(), self.at(1)) {
            (Some(b'\n'), _) => {
                self.i += 1;
                true
            }
            (Some(b'\r'), Some(b'\n')) => {
                self.i += 2;
                true
            }
            _ => false,
        }
    }

    /// Spaces, an optional comment, then a line break or the end of input.
    fn end_of_line(&mut self, what: &str) -> Result<(), Issue> {
        self.spaces();
        if self.peek() == Some(b'#') {
            self.comment()?;
        }
        if self.peek().is_none() || self.newline() {
            return Ok(());
        }
        Err(Issue::new(
            self.i,
            format!("expected a line break after {what}, found {}", self.found()),
            "put one statement per line (`key = value`, `[table]` or `[[array]]`)",
        ))
    }

    /// Parse the whole document.
    fn run(&mut self) -> Result<(), Issue> {
        loop {
            self.spaces();
            match self.peek() {
                None => return Ok(()),
                Some(b'#') => {
                    self.statements.push(Statement {
                        kind: "comment",
                        display: String::new(),
                        value: "text",
                        at: self.i,
                    });
                    self.comment()?;
                    if !self.newline() && self.peek().is_some() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` or `\\r\\n` line breaks",
                        ));
                    }
                }
                Some(b'\n' | b'\r') => {
                    if !self.newline() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` or `\\r\\n` line breaks",
                        ));
                    }
                }
                Some(b'[') => self.header()?,
                Some(_) => self.keyval_statement()?,
            }
        }
    }

    fn header(&mut self) -> Result<(), Issue> {
        let at = self.i;
        let array = self.at(1) == Some(b'[');
        self.i += if array { 2 } else { 1 };
        self.spaces();
        let key = self.key()?;
        self.spaces();
        let close: &[u8] = if array { b"]]" } else { b"]" };
        if !self.s[self.i..].starts_with(close) {
            return Err(Issue::new(
                self.i,
                format!(
                    "invalid table header: expected `{}`, found {}",
                    String::from_utf8_lossy(close),
                    self.found()
                ),
                "headers look like `[table]`, `[a.b]` or `[[array.of.tables]]`",
            ));
        }
        self.i += close.len();
        self.end_of_line("a table header")?;
        let name = Self::display_key(&key);
        let display = if array {
            format!("[[{name}]]")
        } else {
            format!("[{name}]")
        };
        self.statements.push(Statement {
            kind: if array { "array_table" } else { "table" },
            display: display.clone(),
            value: "table",
            at,
        });
        match Self::define_header(&mut self.root, &key, array, at, self.src) {
            Ok(()) => self.current = Some(key.into_iter().map(|(k, _)| k).collect()),
            Err(e) => {
                self.issues.push(e);
                self.current = None;
            }
        }
        Ok(())
    }

    fn keyval_statement(&mut self) -> Result<(), Issue> {
        let at = self.i;
        let (key, node) = self.keyval(0)?;
        self.end_of_line("a key/value pair")?;
        self.statements.push(Statement {
            kind: "key",
            display: Self::display_key(&key),
            value: match node {
                Node::Value(_, kind, _) => kind,
                _ => "table",
            },
            at,
        });
        if let Some(path) = self.current.clone()
            && let Some(table) = Self::table_at(&mut self.root, &path)
            && let Err(e) = Self::define_key(table, &key, node, self.src)
        {
            self.issues.push(e);
        }
        Ok(())
    }

    /// `key = value`; returns the key and the value's tree node.
    fn keyval(&mut self, depth: usize) -> Result<(Vec<(String, usize)>, Node), Issue> {
        let key = self.key()?;
        self.spaces();
        if self.peek() != Some(b'=') {
            return Err(Issue::new(
                self.i,
                format!("expected `=` after the key, found {}", self.found()),
                "write `key = value` (keys are bare `A-Za-z0-9_-`, \"quoted\" or 'literal')",
            ));
        }
        self.i += 1;
        self.spaces();
        let vat = self.i;
        let (kind, parsed) = self.value(depth)?;
        let node = match parsed {
            ParsedValue::Inline(table) => Node::Inline(vat, table),
            ParsedValue::Value(value) => Node::Value(vat, kind, value),
        };
        Ok((key, node))
    }

    /// A (possibly dotted) key; every part is returned decoded with its offset.
    fn key(&mut self) -> Result<Vec<(String, usize)>, Issue> {
        let mut parts = Vec::new();
        loop {
            let at = self.i;
            let part = match self.peek() {
                Some(b'"') if self.at(1) == Some(b'"') && self.at(2) == Some(b'"') => {
                    return Err(Issue::new(
                        at,
                        "multi-line strings cannot be keys",
                        "use a \"basic\" string key",
                    ));
                }
                Some(b'"') => self.basic_string()?,
                Some(b'\'') => self.literal_string()?,
                Some(b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => {
                    let start = self.i;
                    while self
                        .peek()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    {
                        self.i += 1;
                    }
                    self.src[start..self.i].to_string()
                }
                _ => {
                    return Err(Issue::new(
                        at,
                        format!(
                            "invalid key: expected a bare, \"quoted\" or 'literal' key, found {}",
                            self.found()
                        ),
                        "bare keys use only A-Za-z0-9_-; quote anything else",
                    ));
                }
            };
            parts.push((part, at));
            self.spaces();
            if self.peek() != Some(b'.') {
                return Ok(parts);
            }
            self.i += 1;
            self.spaces();
        }
    }

    /// One value; returns its kind and decoded representation.
    fn value(&mut self, depth: usize) -> Result<(&'static str, ParsedValue), Issue> {
        if depth > Self::MAX_DEPTH {
            return Err(Issue::new(
                self.i,
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the value",
            ));
        }
        let at = self.i;
        match self.peek() {
            Some(b'"') => {
                let text = if self.at(1) == Some(b'"') && self.at(2) == Some(b'"') {
                    self.multiline_string(b'"')?
                } else {
                    self.basic_string()?
                };
                Ok(("string", ParsedValue::Value(Value::String(text))))
            }
            Some(b'\'') => {
                let text = if self.at(1) == Some(b'\'') && self.at(2) == Some(b'\'') {
                    self.multiline_string(b'\'')?
                } else {
                    self.literal_string()?
                };
                Ok(("string", ParsedValue::Value(Value::String(text))))
            }
            Some(b'[') => self
                .array(depth)
                .map(|items| ("array", ParsedValue::Value(Value::Array(items)))),
            Some(b'{') => self
                .inline_table(depth)
                .map(|table| ("table", ParsedValue::Inline(table))),
            Some(b't' | b'f') => {
                for (word, val) in [("true", true), ("false", false)] {
                    if self.s[self.i..].starts_with(word.as_bytes())
                        && self.delimited(self.i + word.len())
                    {
                        self.i += word.len();
                        return Ok(("bool", ParsedValue::Value(Value::Bool(val))));
                    }
                }
                Err(self.invalid_value(at))
            }
            Some(b'+' | b'-' | b'0'..=b'9' | b'i' | b'n') => self.scalar(),
            None | Some(b'\n' | b'\r' | b'#') => Err(Issue::new(
                at,
                "missing value after `=`",
                "write a value: \"string\", 42, true, [..] or { .. }",
            )),
            Some(_) => Err(self.invalid_value(at)),
        }
    }

    fn invalid_value(&self, at: usize) -> Issue {
        Issue::new(
            at,
            format!("invalid value: found {}", self.found()),
            "strings need quotes; values are \"strings\", numbers, true/false, date-times, [arrays] or { inline = \"tables\" }",
        )
    }

    /// Whether the byte at `pos` ends a scalar token.
    fn delimited(&self, pos: usize) -> bool {
        matches!(
            self.s.get(pos),
            None | Some(b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b'#')
        )
    }

    /// Integers, floats, `inf` / `nan` and date-times.
    fn scalar(&mut self) -> Result<(&'static str, ParsedValue), Issue> {
        let at = self.i;
        let token_char =
            |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.' | b':');
        while self.peek().is_some_and(token_char) {
            self.i += 1;
        }
        // `1979-05-27 07:32:00`: a space may separate the date and the time.
        if self.i - at == 10
            && self.peek() == Some(b' ')
            && self.at(1).is_some_and(|b| b.is_ascii_digit())
            && self.at(2).is_some_and(|b| b.is_ascii_digit())
            && self.at(3) == Some(b':')
        {
            self.i += 1;
            while self.peek().is_some_and(token_char) {
                self.i += 1;
            }
        }
        let tok = &self.src[at..self.i];
        if let Some(kind) = Self::classify_scalar(tok) {
            return Ok((kind, ParsedValue::Value(Value::Scalar(tok.to_string()))));
        }
        Err(Issue::new(
            at,
            format!("invalid number or date-time `{tok}`"),
            "numbers look like 42, -1_000, 0xff, 3.14, 1e9, inf; date-times like 1979-05-27T07:32:00Z (no leading zeros, `_` only between digits)",
        ))
    }

    /// Whitespace, line breaks and comments inside an array.
    fn array_gap(&mut self) -> Result<(), Issue> {
        loop {
            self.spaces();
            match self.peek() {
                Some(b'#') => self.comment()?,
                Some(b'\n' | b'\r') => {
                    if !self.newline() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` line breaks",
                        ));
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Vec<Value>, Issue> {
        let open = self.i;
        self.i += 1;
        let mut items = Vec::new();
        loop {
            self.array_gap()?;
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    return Ok(items);
                }
                None => {
                    return Err(Issue::new(
                        open,
                        "unclosed array `[`",
                        "close the array with `]`",
                    ));
                }
                _ => {}
            }
            let (_, parsed) = self.value(depth + 1)?;
            items.push(match parsed {
                ParsedValue::Inline(table) => Value::Table(nodes_to_table(table)),
                ParsedValue::Value(value) => value,
            });
            self.array_gap()?;
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(items);
                }
                None => {
                    return Err(Issue::new(
                        open,
                        "unclosed array `[`",
                        "close the array with `]`",
                    ));
                }
                _ => {
                    return Err(Issue::new(
                        self.i,
                        format!("expected `,` or `]` in array, found {}", self.found()),
                        "separate array elements with commas",
                    ));
                }
            }
        }
    }

    fn inline_table(&mut self, depth: usize) -> Result<BTreeMap<String, Node>, Issue> {
        let open = self.i;
        self.i += 1;
        let mut table: BTreeMap<String, Node> = BTreeMap::new();
        self.spaces();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(table);
        }
        let unclosed = || {
            Issue::new(
                open,
                "unclosed inline table `{` (inline tables must close on the same line)",
                "close it with `}` on this line, or use a [table] section",
            )
        };
        loop {
            if matches!(self.peek(), None | Some(b'\n' | b'\r')) {
                return Err(unclosed());
            }
            let (key, node) = self.keyval(depth + 1)?;
            if let Err(e) = Self::define_key(&mut table, &key, node, self.src) {
                self.issues.push(e);
            }
            self.spaces();
            match self.peek() {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.spaces();
                    if self.peek() == Some(b'}') {
                        return Err(Issue::new(
                            comma,
                            "trailing comma in inline table",
                            "remove the comma before `}`",
                        ));
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(table);
                }
                None | Some(b'\n' | b'\r') => return Err(unclosed()),
                _ => {
                    return Err(Issue::new(
                        self.i,
                        format!(
                            "expected `,` or `}}` in inline table, found {}",
                            self.found()
                        ),
                        "separate inline-table pairs with commas",
                    ));
                }
            }
        }
    }

    /// A control character that is never allowed inside a string.
    fn bad_control(b: u8) -> bool {
        (b < 0x20 && b != b'\t') || b == 0x7f
    }

    /// `"basic"` string; returns the decoded value.
    fn basic_string(&mut self) -> Result<String, Issue> {
        let open = self.i;
        self.i += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => {
                    return Err(Issue::new(
                        open,
                        "unterminated string",
                        "close the string with `\"` on the same line (or use \"\"\" for multi-line)",
                    ));
                }
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => self.escape(&mut out)?,
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "escape it (e.g. `\\t`)",
                    ));
                }
                Some(_) => {
                    let ch = self.src[self.i..].chars().next().unwrap_or('\u{fffd}');
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }

    /// One escape sequence starting at `\`.
    fn escape(&mut self, out: &mut String) -> Result<(), Issue> {
        let at = self.i;
        self.i += 1;
        let simple = match self.peek() {
            Some(b'b') => Some('\u{8}'),
            Some(b't') => Some('\t'),
            Some(b'n') => Some('\n'),
            Some(b'f') => Some('\u{c}'),
            Some(b'r') => Some('\r'),
            Some(b'"') => Some('"'),
            Some(b'\\') => Some('\\'),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            self.i += 1;
            return Ok(());
        }
        let width = match self.peek() {
            Some(b'u') => 4,
            Some(b'U') => 8,
            _ => {
                return Err(Issue::new(
                    at,
                    format!("invalid escape `\\{}`", self.found().trim_matches('`')),
                    "valid escapes: \\b \\t \\n \\f \\r \\\" \\\\ \\uXXXX \\UXXXXXXXX",
                ));
            }
        };
        self.i += 1;
        let hex = self
            .src
            .get(self.i..self.i + width)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some(c) = hex
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .and_then(char::from_u32)
        else {
            return Err(Issue::new(
                at,
                "invalid unicode escape (needs exact hex digits of a Unicode scalar value)",
                "e.g. `\\u00e9` or `\\U0001F600`",
            ));
        };
        out.push(c);
        self.i += width;
        Ok(())
    }

    /// `'literal'` string.
    fn literal_string(&mut self) -> Result<String, Issue> {
        let open = self.i;
        self.i += 1;
        let start = self.i;
        loop {
            match self.peek() {
                None | Some(b'\n') => {
                    return Err(Issue::new(
                        open,
                        "unterminated literal string",
                        "close the string with `'` on the same line",
                    ));
                }
                Some(b'\'') => {
                    let v = self.src[start..self.i].to_string();
                    self.i += 1;
                    return Ok(v);
                }
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "remove it",
                    ));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    /// Multi-line basic (`"""..."""`) or multi-line literal (`'''...'''`) string.
    fn multiline_string(&mut self, quote: u8) -> Result<String, Issue> {
        let open = self.i;
        self.i += 3;
        // TOML trims one immediate newline right after the opening delimiter.
        let _ = self.newline();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(Issue::new(
                        open,
                        "unterminated multi-line string",
                        "close it with three quotes",
                    ));
                }
                Some(q) if q == quote => {
                    let mut run = 0;
                    while self.at(run) == Some(quote) {
                        run += 1;
                    }
                    if run >= 3 {
                        if run > 5 {
                            return Err(Issue::new(
                                self.i,
                                "too many quotes closing a multi-line string",
                                "escape the extra quotes",
                            ));
                        }
                        for _ in 0..(run - 3) {
                            out.push(char::from(quote));
                        }
                        self.i += run;
                        return Ok(out);
                    }
                    for _ in 0..run {
                        out.push(char::from(quote));
                    }
                    self.i += run;
                }
                Some(b'\\') if quote == b'"' => {
                    // Line-ending backslash: `\` + spaces + line break trims the following
                    // whitespace.
                    let mut j = self.i + 1;
                    while matches!(self.s.get(j), Some(b' ' | b'\t')) {
                        j += 1;
                    }
                    if matches!(self.s.get(j), Some(b'\n'))
                        || (self.s.get(j) == Some(&b'\r') && self.s.get(j + 1) == Some(&b'\n'))
                    {
                        self.i = j;
                        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                            self.i += 1;
                        }
                    } else {
                        self.escape(&mut out)?;
                    }
                }
                Some(b'\r') if self.at(1) == Some(b'\n') => {
                    out.push_str("\r\n");
                    self.i += 2;
                }
                Some(b'\n') => {
                    out.push('\n');
                    self.i += 1;
                }
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "escape it",
                    ));
                }
                Some(_) => {
                    let ch = self.src[self.i..].chars().next().unwrap_or('\u{fffd}');
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }

    /// Display form of a dotted key: bare parts as-is, others double-quoted.
    fn display_key(key: &[(String, usize)]) -> String {
        key.iter()
            .map(|(k, _)| {
                if !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    k.clone()
                } else {
                    format!("{k:?}")
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    }

    fn defined_at(node: &Node) -> usize {
        match node {
            Node::Value(at, _, _)
            | Node::Inline(at, _)
            | Node::Implicit(at, _)
            | Node::Header(at, _)
            | Node::Dotted(at, _)
            | Node::Array(at, _) => *at,
        }
    }

    /// The table that `key = value` lines after header `path` go to.
    fn table_at<'t>(
        root: &'t mut BTreeMap<String, Node>,
        path: &[String],
    ) -> Option<&'t mut BTreeMap<String, Node>> {
        let mut map = root;
        for name in path {
            map = match map.get_mut(name)? {
                Node::Implicit(_, c) | Node::Header(_, c) | Node::Dotted(_, c) => c,
                Node::Array(_, items) => items.last_mut()?,
                Node::Value(..) | Node::Inline(..) => return None,
            };
        }
        Some(map)
    }

    /// Descend from `map` into the table named `name` while walking a header or dotted key.
    fn descend<'t>(
        map: &'t mut BTreeMap<String, Node>,
        name: &str,
        at: usize,
        dotted: bool,
        src: &str,
    ) -> Result<&'t mut BTreeMap<String, Node>, Issue> {
        let node = map.entry(name.to_string()).or_insert_with(|| {
            if dotted {
                Node::Dotted(at, BTreeMap::new())
            } else {
                Node::Implicit(at, BTreeMap::new())
            }
        });
        let first = Self::defined_at(node);
        let line = line_of(src, first);
        match node {
            Node::Dotted(_, c) | Node::Implicit(_, c) => Ok(c),
            Node::Header(_, c) if !dotted => Ok(c),
            Node::Header(..) => Err(Issue::duplicate(
                at,
                first,
                format!(
                    "dotted key `{name}` would extend table `[{name}]` defined by a header on line {line}"
                ),
                "put the key under that [table] header instead",
            )),
            Node::Array(_, items) if !dotted => items
                .last_mut()
                .ok_or_else(|| Issue::new(at, "empty array of tables", "")),
            Node::Array(..) => Err(Issue::duplicate(
                at,
                first,
                format!(
                    "`{name}` is an array of tables (line {line}); dotted keys cannot extend it"
                ),
                "add the key under its [[header]]",
            )),
            Node::Inline(..) => Err(Issue::duplicate(
                at,
                first,
                format!("`{name}` is an inline table (line {line}) and cannot be extended"),
                "add the key inside the `{ ... }` value, or convert it to a [table]",
            )),
            Node::Value(..) => Err(Issue::duplicate(
                at,
                first,
                format!("`{name}` is already a value (line {line}), not a table"),
                "rename one of the keys",
            )),
        }
    }

    /// Define the `[key]` / `[[key]]` header at `at`.
    fn define_header(
        root: &mut BTreeMap<String, Node>,
        key: &[(String, usize)],
        array: bool,
        at: usize,
        src: &str,
    ) -> Result<(), Issue> {
        let Some(((last, _), prefix)) = key.split_last() else {
            return Err(Issue::new(at, "empty table header", "name the table"));
        };
        let mut map = root;
        for (name, kat) in prefix {
            map = Self::descend(map, name, *kat, false, src)?;
        }
        let shown = Self::display_key(key);
        let Some(node) = map.get_mut(last) else {
            map.insert(
                last.clone(),
                if array {
                    Node::Array(at, vec![BTreeMap::new()])
                } else {
                    Node::Header(at, BTreeMap::new())
                },
            );
            return Ok(());
        };
        let first = Self::defined_at(node);
        let line = line_of(src, first);
        let conflict = |msg: String| {
            Err(Issue::duplicate(
                at,
                first,
                msg,
                "merge the two definitions into one",
            ))
        };
        match node {
            Node::Implicit(..) if !array => {
                if let Node::Implicit(_, children) =
                    std::mem::replace(node, Node::Inline(at, BTreeMap::new()))
                {
                    *node = Node::Header(at, children);
                }
                Ok(())
            }
            Node::Array(_, items) if array => {
                items.push(BTreeMap::new());
                Ok(())
            }
            Node::Header(..) if !array => conflict(format!(
                "duplicate table `[{shown}]` (first defined on line {line})"
            )),
            Node::Dotted(..) if !array => conflict(format!(
                "table `[{shown}]` was already defined by dotted keys on line {line}"
            )),
            Node::Array(..) => conflict(format!(
                "`[{shown}]` conflicts with the array of tables `[[{shown}]]` on line {line}"
            )),
            Node::Implicit(..) | Node::Header(..) | Node::Dotted(..) => conflict(format!(
                "`[[{shown}]]` conflicts with the table `{shown}` defined on line {line}"
            )),
            Node::Inline(..) => conflict(format!(
                "`{shown}` is an inline table (line {line}) and cannot be redefined"
            )),
            Node::Value(..) => conflict(format!(
                "`{shown}` is already a value (line {line}), not a table"
            )),
        }
    }

    /// Define `key = value` in `table`.
    fn define_key(
        table: &mut BTreeMap<String, Node>,
        key: &[(String, usize)],
        node: Node,
        src: &str,
    ) -> Result<(), Issue> {
        let Some(((last, at), prefix)) = key.split_last() else {
            return Ok(());
        };
        let mut map = table;
        for (name, kat) in prefix {
            map = Self::descend(map, name, *kat, true, src)?;
        }
        if let Some(prev) = map.get(last) {
            let first = Self::defined_at(prev);
            return Err(Issue::duplicate(
                *at,
                first,
                format!(
                    "duplicate key `{}` (first defined on line {})",
                    Self::display_key(key),
                    line_of(src, first)
                ),
                "remove or rename one of the two keys",
            ));
        }
        map.insert(last.clone(), node);
        Ok(())
    }

    /// Kind of a number / date-time token, or `None` when it is not valid TOML.
    fn classify_scalar(tok: &str) -> Option<&'static str> {
        fn digits(s: &str, ok: fn(u8) -> bool) -> bool {
            !s.is_empty()
                && !s.starts_with('_')
                && !s.ends_with('_')
                && !s.contains("__")
                && s.bytes().all(|b| b == b'_' || ok(b))
        }
        fn fixed(s: &str, n: usize, lo: u32, hi: u32) -> bool {
            s.len() == n
                && s.bytes().all(|b| b.is_ascii_digit())
                && s.parse::<u32>().is_ok_and(|v| (lo..=hi).contains(&v))
        }
        fn time(s: &str) -> bool {
            let (hms, frac) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
            let mut it = hms.split(':');
            let ok = matches!((it.next(), it.next(), it.next(), it.next()), (Some(h), Some(m), Some(sec), None)
                if fixed(h, 2, 0, 23) && fixed(m, 2, 0, 59) && fixed(sec, 2, 0, 60));
            ok && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
        }
        fn date(s: &str) -> bool {
            let mut it = s.split('-');
            matches!((it.next(), it.next(), it.next(), it.next()), (Some(y), Some(m), Some(d), None)
                if fixed(y, 4, 0, 9999) && fixed(m, 2, 1, 12) && fixed(d, 2, 1, 31))
        }
        let dec = |s: &str| digits(s, |b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
        // Date-times.
        if tok.len() >= 10 && tok.as_bytes().get(4) == Some(&b'-') {
            let (d, rest) = tok.split_at(10);
            if !date(d) {
                return None;
            }
            if rest.is_empty() {
                return Some("datetime");
            }
            let rest = rest.strip_prefix(['T', 't', ' '])?;
            let (t, off) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
                (t, None)
            } else if rest.len() > 6 && matches!(rest.as_bytes()[rest.len() - 6], b'+' | b'-') {
                let (t, o) = rest.split_at(rest.len() - 6);
                (t, Some(&o[1..]))
            } else {
                (rest, None)
            };
            let off_ok = off.is_none_or(|o| matches!(o.split_once(':'), Some((h, m)) if fixed(h, 2, 0, 23) && fixed(m, 2, 0, 59)));
            return (time(t) && off_ok).then_some("datetime");
        }
        if tok.len() >= 8 && tok.as_bytes().get(2) == Some(&b':') {
            return time(tok).then_some("datetime");
        }
        let unsigned = tok.strip_prefix(['+', '-']).unwrap_or(tok);
        if matches!(unsigned, "inf" | "nan") {
            return Some("number");
        }
        for prefix in ["0x", "0o", "0b"] {
            if let Some(body) = tok.strip_prefix(prefix) {
                let ok = |b: u8| match prefix {
                    "0x" => b.is_ascii_hexdigit(),
                    "0o" => (b'0'..=b'7').contains(&b),
                    _ => matches!(b, b'0' | b'1'),
                };
                let shape = !body.is_empty()
                    && !body.starts_with('_')
                    && !body.ends_with('_')
                    && !body.contains("__");
                return (shape && body.bytes().all(|b| b == b'_' || ok(b))).then_some("number");
            }
        }
        let (mantissa, exp) = match unsigned.find(['e', 'E']) {
            Some(e) => (&unsigned[..e], Some(&unsigned[e + 1..])),
            None => (unsigned, None),
        };
        let (int, frac) = mantissa
            .split_once('.')
            .map_or((mantissa, None), |(a, b)| (a, Some(b)));
        let int_ok = dec(int);
        let frac_ok = frac.is_none_or(|f| digits(f, |b| b.is_ascii_digit()));
        let exp_ok = exp.is_none_or(|e| {
            digits(e.strip_prefix(['+', '-']).unwrap_or(e), |b| {
                b.is_ascii_digit()
            })
        });
        (int_ok && frac_ok && exp_ok).then_some("number")
    }
}

#[cfg(test)]
mod tests {
    use super::{Value, check, parse_table, partition};

    #[test]
    fn parse_table_decodes_nested_tables_arrays_escapes_and_rejects_invalid() {
        let doc = r#"
[tool.setuptools.package-dir]
"" = "src"

[tool.poetry]
packages = [{ include = "app", from = "lib" }]

[tool.mypy]
"plug\u0069ns" = ["local.py"]
"#;
        let table = parse_table(doc).expect("valid toml");
        let tool = table.get("tool").expect("tool table");
        assert_eq!(
            tool.get("setuptools")
                .and_then(|v| v.get("package-dir"))
                .and_then(|v| v.get(""))
                .and_then(Value::as_str),
            Some("src")
        );
        let pkgs = tool
            .get("poetry")
            .and_then(|v| v.get("packages"))
            .and_then(Value::as_array)
            .expect("poetry packages");
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].get("from").and_then(Value::as_str), Some("lib"));
        assert!(
            tool.get("mypy")
                .and_then(Value::as_table)
                .is_some_and(|m| m.contains_key("plugins"))
        );
        assert!(parse_table("a = 1\na = 2\n").is_err());
    }

    fn names(text: &str) -> Vec<String> {
        partition(text)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect()
    }

    fn assert_clean_fixed_point(name: &str, text: &str) {
        let issues = check(text);
        assert!(issues.is_empty(), "{name}: {issues:?}");
        let parts = partition(text).unwrap_or_else(|| panic!("{name} must partition"));
        let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
        assert_eq!(joined, text, "{name}: lossless");
        let again = partition(&joined).unwrap();
        assert_eq!(again, parts, "{name}: fixed point");
    }

    #[test]
    fn real_repo_toml_files_are_clean_and_lossless() {
        let files: [(&str, &str); 12] = [
            ("Cargo.toml", include_str!("../../../Cargo.toml")),
            ("deny.toml", include_str!("../../../deny.toml")),
            (
                "proofs/lakefile.toml",
                include_str!("../../../proofs/lakefile.toml"),
            ),
            ("clippy.toml", include_str!("../../../clippy.toml")),
            ("rustfmt.toml", include_str!("../../../rustfmt.toml")),
            (
                "rust-toolchain.toml",
                include_str!("../../../rust-toolchain.toml"),
            ),
            ("mutants.toml", include_str!("../../../mutants.toml")),
            (
                ".cargo/config.toml",
                include_str!("../../../.cargo/config.toml"),
            ),
            (
                ".config/nextest.toml",
                include_str!("../../../.config/nextest.toml"),
            ),
            (
                "crates/sace-engine/Cargo.toml",
                include_str!("../../sace-engine/Cargo.toml"),
            ),
            (
                "crates/sace-adapter-config/Cargo.toml",
                include_str!("../Cargo.toml"),
            ),
            (
                "adapters/rs/Cargo.toml",
                include_str!("../../../adapters/rs/Cargo.toml"),
            ),
        ];
        for (name, text) in files {
            assert_clean_fixed_point(name, text);
        }
        let root = names(files[0].1);
        for want in [
            "[workspace]",
            "[workspace.package]",
            "[workspace.dependencies]",
            "[workspace.lints.rust]",
            "[workspace.lints.clippy]",
            "[profile.dev.package.\"*\"]",
        ] {
            assert!(root.iter().any(|n| n == want), "{want} in {root:?}");
        }
        let config = names(files[10].1);
        assert!(
            config.iter().any(|n| n == "[dependencies]") && config.iter().any(|n| n == "[package]"),
            "{config:?}"
        );
    }

    #[test]
    fn sections_keys_and_comments_partition() {
        let text = "# file header\n\nname = \"x\"\n# about deps\nversion.workspace = true\narr = [\n  1, # one\n  2,\n]\n\n# Deps\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n[dev-dependencies]\nfoo = \"1\"\n\n[[bin]]\nname = \"a\"\n[[bin]]\nname = \"b\"\n";
        assert_clean_fixed_point("sample", text);
        let parts = partition(text).unwrap();
        let shown: Vec<(&str, &str, &str)> = parts
            .iter()
            .map(|p| (p.kind, p.name.as_str(), &text[p.start..p.end]))
            .collect();
        assert_eq!(shown[0], ("preamble", "(preamble)", "# file header\n\n"));
        assert_eq!(shown[1], ("key", "name", "name = \"x\"\n"));
        assert_eq!(
            shown[2],
            (
                "key",
                "version.workspace",
                "# about deps\nversion.workspace = true\n"
            )
        );
        assert_eq!(shown[3], ("key", "arr", "arr = [\n  1, # one\n  2,\n]\n\n"));
        assert_eq!(
            shown[4],
            (
                "table",
                "[dependencies]",
                "# Deps\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n"
            )
        );
        assert_eq!(shown[5].1, "[dev-dependencies]");
        assert_eq!(
            shown[6],
            ("array_table", "[[bin]]", "[[bin]]\nname = \"a\"\n")
        );
        assert_eq!(shown[7].1, "[[bin]]#2");
        assert_eq!(parts[3].value, "array");
        assert_eq!(parts[4].path, "dependencies");
    }

    #[test]
    fn valid_toml_edge_cases_pass() {
        let text = concat!(
            "a.\"b c\".'d' = 1\n",
            "s1 = \"\\u00e9\\t\\\"q\\\"\"\n",
            "s2 = 'C:\\path'\n",
            "s3 = \"\"\"\nline \\\n   joined \"\"quotes\"\" \"\"\"\"\n",
            "s4 = '''\nraw ''two'' ''''\n",
            "n = [+1, -0, 0xDEAD_beef, 0o755, 0b1010, 1_000, 3.14, -1e-9, 6.02E+23, inf, -nan]\n",
            "d = [1979-05-27T07:32:00Z, 1979-05-27 00:32:00.999-07:00, 1979-05-27, 07:32:00, 1979-05-27T07:32:00]\n",
            "nested = [[1, 2], [\"a\"], [{ x = 1 }, { x = 2 }],]\n",
            "it = { a.b = 1, a.c = 2 }\n",
            "empty = {}\n",
            "[x.y.z]\n[x]\nw = 1\n[x.y]\nv = 2\n",
            "[fruit]\napple.color = \"red\"\n[fruit.apple.texture]\nsmooth = true\n",
            "[[arr]]\n[arr.sub]\nk = 1\n[[arr]]\n[arr.sub]\nk = 2\n",
        );
        assert_clean_fixed_point("edge cases", text);
    }

    #[test]
    fn duplicates_and_redefinitions_are_rejected() {
        let cases: [(&str, &str, u32); 11] = [
            (
                "a = 1\na = 2\n",
                "duplicate key `a` (first defined on line 1)",
                2,
            ),
            ("\"a\" = 1\na = 2\n", "duplicate key `a`", 2),
            (
                "[t]\nx = 1\n[t]\ny = 2\n",
                "duplicate table `[t]` (first defined on line 1)",
                3,
            ),
            (
                "[dependencies]\nserde = \"1\"\nserde = \"2\"\n",
                "duplicate key `serde`",
                3,
            ),
            ("a.b.c = 1\n[a.b]\n", "already defined by dotted keys", 2),
            ("[a]\nb.c = 1\n[a.b]\n", "already defined by dotted keys", 3),
            ("[a.b]\n[a]\nb.c = 1\n", "would extend table", 3),
            ("[[a]]\n[a]\n", "conflicts with the array of tables", 2),
            ("[a]\n[[a]]\n", "conflicts with the table", 2),
            ("a = { b = 1 }\n[a.c]\n", "inline table", 2),
            ("x = { y = 1, y = 2 }\n", "duplicate key `y`", 1),
        ];
        for (text, needle, line) in cases {
            let issues = check(text);
            assert!(
                issues.iter().any(|i| i.message.contains(needle)),
                "{text:?}: {issues:?}"
            );
            assert_eq!(
                crate::part::line_of(text, issues[0].offset),
                line,
                "{text:?}: {issues:?}"
            );
        }
        assert!(
            check("a = 1\n[b]\na = 1\n[c.a]\n").is_empty(),
            "same names in different tables"
        );
    }

    #[test]
    fn broken_syntax_is_rejected_with_lines() {
        let cases: [(&str, &str, u32); 21] = [
            ("[a\nx = 1\n", "invalid table header", 1),
            ("[]\n", "invalid key", 1),
            ("[a.]\n", "invalid key", 1),
            ("[[a]\n", "expected `]]`", 1),
            (
                "[a] b = 1\n",
                "expected a line break after a table header",
                1,
            ),
            ("ok = 1\na = \n", "missing value", 2),
            ("= 1\n", "invalid key", 1),
            ("a 1\n", "expected `=`", 1),
            ("a = 1 b = 2\n", "expected a line break", 1),
            ("a = \"open\n", "unterminated string", 1),
            ("a = 'open\n", "unterminated literal string", 1),
            (
                "x = 1\na = \"\"\"never\n",
                "unterminated multi-line string",
                2,
            ),
            ("a = [1, 2\nb = 3\n", "expected `,` or `]`", 2),
            ("a = [1,\n", "unclosed array", 1),
            ("a = { b = 1\n", "unclosed inline table", 1),
            ("a = { b = 1, }\n", "trailing comma in inline table", 1),
            ("a = bare\n", "invalid value", 1),
            ("a = 01\n", "invalid number", 1),
            ("a = 1__0\n", "invalid number", 1),
            ("a = 2024-13-01\n", "invalid number or date-time", 1),
            ("a = \"\\x41\"\n", "invalid escape", 1),
        ];
        for (text, needle, line) in cases {
            let issues = check(text);
            assert!(
                issues.iter().any(|i| i.message.contains(needle)),
                "{text:?}: {issues:?}"
            );
            assert_eq!(
                crate::part::line_of(text, issues[0].offset),
                line,
                "{text:?}"
            );
            assert!(partition(text).is_none(), "{text:?} must not partition");
        }
        let deep = format!("a = {}{}\n", "[".repeat(5000), "]".repeat(5000));
        assert!(check(&deep)[0].message.contains("nesting deeper"));
    }
}

/// A TOML table mapping decoded keys to values.
pub type Table = BTreeMap<String, Value>;

/// A decoded TOML 1.0 value produced by [`parse_table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Bool(bool),
    Scalar(String),
    Array(Vec<Self>),
    Table(Table),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(table) => Some(table),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_table().and_then(|table| table.get(key))
    }
}

/// Parse a TOML 1.0 document into a decoded [`Table`], failing closed on any syntax or
/// key/table definition conflict.
pub fn parse_table(text: &str) -> Result<Table, String> {
    let mut p = Parser::new(text);
    if let Err(e) = p.run() {
        return Err(e.message);
    }
    if let Some(issue) = p.issues.first() {
        return Err(issue.message.clone());
    }
    Ok(nodes_to_table(p.root))
}

fn nodes_to_table(nodes: BTreeMap<String, Node>) -> Table {
    nodes
        .into_iter()
        .map(|(k, node)| (k, node_to_value(node)))
        .collect()
}

fn node_to_value(node: Node) -> Value {
    match node {
        Node::Value(_, _, value) => value,
        Node::Implicit(_, map)
        | Node::Header(_, map)
        | Node::Dotted(_, map)
        | Node::Inline(_, map) => Value::Table(nodes_to_table(map)),
        Node::Array(_, items) => Value::Array(
            items
                .into_iter()
                .map(|m| Value::Table(nodes_to_table(m)))
                .collect(),
        ),
    }
}

enum ParsedValue {
    Value(Value),
    Inline(BTreeMap<String, Node>),
}
