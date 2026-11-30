//! Strict YAML 1.2 (block + flow) parser, validator and key partitioner.
//!
//! Symbols per document (`---` separated): an optional `separator` (the `---` line), one `key`
//! per top-level mapping entry and, under the top-level `jobs` / `services` keys, one `key` per
//! child entry (so two CI jobs or two compose services are separate symbols). A non-mapping
//! document is one `document` symbol. Comment lines directly above a key belong to it.
//!
//! Validation (fail-closed): tabs in indentation, bad indentation, `: ` inside plain scalars,
//! unclosed quotes / flow collections, invalid escapes and block-scalar headers, undefined
//! aliases, and duplicate mapping keys (block and flow, per mapping).
//!
//! GitHub Actions workflows (top-level `on` + `jobs`): [`workflows`] extracts each job's `needs`
//! (scalar, flow or block list) and `run:` steps, and validation also rejects unknown,
//! self-referencing and cyclic job `needs` at the offending entry.

use crate::part::{Issue, line_spans};
use std::collections::{BTreeMap, BTreeSet};

/// One mapping entry (`key: value`) with the entries of its block-mapping value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    /// 0-based line of the key.
    pub line: usize,
    /// Value kind: `object`, `array`, `string`, `number`, `bool`, `null` or `alias`.
    pub value: &'static str,
    pub children: Vec<Entry>,
}

/// One YAML document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// 0-based line of its `---` marker.
    pub marker: Option<usize>,
    /// 0-based first content line.
    pub first: Option<usize>,
    /// Kind of the root node.
    pub root: &'static str,
    /// Root mapping entries (empty unless `root` is `object`).
    pub entries: Vec<Entry>,
    /// 0-based comment-only lines outside scalars.
    pub comments: BTreeSet<usize>,
}

/// Parse `text`: `Ok((documents, semantic issues))` when the syntax is valid (duplicate keys and
/// undefined aliases are semantic), otherwise `Err(every issue)` with the syntax error last.
pub fn parse(text: &str) -> Result<(Vec<Document>, Vec<Issue>), Vec<Issue>> {
    let mut p = Parser::new(text);
    match p.run() {
        Ok(docs) => Ok((docs, p.issues)),
        Err(e) => {
            p.issues.push(e);
            Err(p.issues)
        }
    }
}

/// Recursive-descent YAML parser over lines (positions are `(line, byte column)`).
#[derive(Debug)]
struct Parser<'a> {
    src: &'a str,
    /// `(start, end)` of every line, line break excluded.
    lines: Vec<(usize, usize)>,
    /// One past the last line of the current document.
    end: usize,
    /// Last line consumed by the node being parsed.
    last: usize,
    depth: usize,
    anchors: BTreeSet<String>,
    comments: BTreeSet<usize>,
    issues: Vec<Issue>,
}

impl<'a> Parser<'a> {
    const MAX_DEPTH: usize = 128;

    fn new(src: &'a str) -> Self {
        let lines = line_spans(src)
            .into_iter()
            .map(|(s, e)| {
                let line = &src[s..e];
                let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
                (s, s + trimmed.len())
            })
            .collect();
        Self {
            src,
            lines,
            end: 0,
            last: 0,
            depth: 0,
            anchors: BTreeSet::new(),
            comments: BTreeSet::new(),
            issues: Vec::new(),
        }
    }

    fn text(&self, li: usize) -> &'a str {
        self.lines.get(li).map_or("", |&(s, e)| &self.src[s..e])
    }

    fn off(&self, li: usize, col: usize) -> usize {
        self.lines.get(li).map_or(self.src.len(), |l| l.0 + col)
    }

    /// `(line, column)` of absolute byte `offset`.
    fn pos(&self, offset: usize) -> (usize, usize) {
        let li = self
            .lines
            .partition_point(|l| l.0 <= offset)
            .saturating_sub(1);
        (li, offset - self.lines.get(li).map_or(0, |l| l.0))
    }

    fn blank(t: &str) -> bool {
        t.bytes().all(|b| b == b' ' || b == b'\t')
    }

    fn comment_line(t: &str) -> bool {
        t.trim_start_matches([' ', '\t']).starts_with('#')
    }

    fn seq_item(s: &str) -> bool {
        s.starts_with('-') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t'))
    }

    fn marker(t: &str, m: &str) -> bool {
        t.starts_with(m) && matches!(t.as_bytes().get(3), None | Some(b' ' | b'\t'))
    }

    /// Next non-blank, non-comment line in `from..self.end` (comment lines are recorded).
    fn next_content(&mut self, from: usize) -> Option<usize> {
        for li in from..self.end {
            let t = self.text(li);
            if Self::blank(t) {
                continue;
            }
            if Self::comment_line(t) {
                self.comments.insert(li);
                continue;
            }
            return Some(li);
        }
        None
    }

    /// Indentation (leading spaces) of content line `li`; a tab in it is an error.
    fn indent(&self, li: usize) -> Result<usize, Issue> {
        let t = self.text(li);
        let n = t.bytes().take_while(|b| *b == b' ').count();
        if t.as_bytes().get(n) == Some(&b'\t') {
            return Err(Issue::new(
                self.off(li, n),
                "tab character used for indentation (YAML indentation must be spaces)",
                "replace the tab with spaces",
            ));
        }
        Ok(n)
    }

    fn skip_ws(line: &str, mut i: usize) -> usize {
        while matches!(line.as_bytes().get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    }

    fn rest_is_empty(line: &str, i: usize) -> bool {
        let i = Self::skip_ws(line, i);
        i >= line.len() || line.as_bytes()[i] == b'#'
    }

    /// Split the file into documents and parse each one.
    fn run(&mut self) -> Result<Vec<Document>, Issue> {
        let mut docs = Vec::new();
        let total = self.lines.len();
        let mut start = 0;
        let mut marker: Option<usize> = None;
        let mut li = 0;
        while li <= total {
            let t = self.text(li);
            let boundary = li == total || Self::marker(t, "---") || Self::marker(t, "...");
            if !boundary {
                li += 1;
                continue;
            }
            let has_content = (start..li).any(|k| {
                let t = self.text(k);
                !Self::blank(t) && !Self::comment_line(t) && !t.starts_with('%')
            });
            if marker.is_some() || has_content {
                docs.push(self.document(marker, start, li)?);
            } else if let Some(k) = (start..li).find(|k| self.text(*k).starts_with('%'))
                && !(li < total && Self::marker(t, "---"))
            {
                return Err(Issue::new(
                    self.off(k, 0),
                    "directive without a following `---` document marker",
                    "add `---` after the directives",
                ));
            }
            if li < total && Self::marker(t, "---") {
                marker = Some(li);
            } else {
                marker = None;
            }
            start = li + 1;
            li += 1;
        }
        Ok(docs)
    }

    fn document(
        &mut self,
        marker: Option<usize>,
        start: usize,
        end: usize,
    ) -> Result<Document, Issue> {
        self.end = end;
        self.anchors.clear();
        self.comments.clear();
        let mut root = "null";
        let mut entries = Vec::new();
        let mut first = None;
        let mut scan_from = start;
        if let Some(m) = marker {
            self.end = end.max(m + 1);
            let t = self.text(m);
            if !Self::rest_is_empty(t, 3) {
                let c = Self::skip_ws(t, 3);
                let (kind, _) = self.guarded(|p| p.inline_value(m, c, -1))?;
                root = kind;
                first = Some(m);
                scan_from = self.last + 1;
            }
            self.end = end;
        }
        if first.is_none() {
            let body = (start..end).find(|k| {
                let t = self.text(*k);
                !Self::blank(t) && !Self::comment_line(t)
            });
            for k in start..body.unwrap_or(end) {
                if Self::comment_line(self.text(k)) {
                    self.comments.insert(k);
                }
            }
            if let Some(li) = body {
                let ind = self.indent(li)?;
                let (kind, es) = self.guarded(|p| p.block_node(li, ind, -1))?;
                root = kind;
                entries = es;
                first = Some(li);
                scan_from = self.last + 1;
            }
        }
        if let Some(extra) = self.next_content(scan_from) {
            let col = self.text(extra).bytes().take_while(|b| *b == b' ').count();
            return Err(Issue::new(
                self.off(extra, col),
                "unexpected content after the document's root node (bad indentation?)",
                "align the line with its siblings, or start a new document with `---`",
            ));
        }
        Ok(Document {
            marker,
            first,
            root,
            entries,
            comments: std::mem::take(&mut self.comments),
        })
    }

    /// Run `f` one nesting level deeper (hostile deep nesting is rejected, never recursed into).
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Issue>) -> Result<T, Issue> {
        if self.depth >= Self::MAX_DEPTH {
            return Err(Issue::new(
                self.off(self.last, 0),
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the document",
            ));
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    /// A node starting at `(li, col)` whose parent is indented `parent`.
    fn block_node(
        &mut self,
        li: usize,
        col: usize,
        parent: isize,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        let s = &self.text(li)[col..];
        if Self::seq_item(s) {
            self.guarded(|p| p.block_seq(li, col))?;
            return Ok(("array", Vec::new()));
        }
        if s.starts_with('?') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t')) {
            return Err(Issue::new(
                self.off(li, col),
                "complex mapping keys (`? key`) are not supported",
                "use a plain or quoted key",
            ));
        }
        if self.find_key(li, col).is_some() {
            let entries = self.guarded(|p| p.block_map(li, col))?;
            return Ok(("object", entries));
        }
        self.guarded(|p| p.inline_value(li, col, parent))
    }

    /// `key: value` at `(li, col)`: `(decoded key, key offset, column after the `:`)`.
    fn find_key(&mut self, li: usize, col: usize) -> Option<(String, usize, usize)> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut i = col;
        let mut anchor = None;
        while matches!(bytes.get(i), Some(b'&' | b'!')) {
            let start = i;
            while bytes.get(i).is_some_and(|c| !matches!(c, b' ' | b'\t')) {
                i += 1;
            }
            if bytes[start] == b'&' {
                anchor = Some(line[start + 1..i].to_string());
            }
            i = Self::skip_ws(line, i);
        }
        let key_at = i;
        let found = match bytes.get(i) {
            Some(q @ (b'"' | b'\'')) => {
                let mut j = i + 1;
                let mut closed = None;
                while j < bytes.len() {
                    if bytes[j] == *q {
                        if *q == b'\'' && bytes.get(j + 1) == Some(&b'\'') {
                            j += 2;
                            continue;
                        }
                        closed = Some(j);
                        break;
                    }
                    j += if *q == b'"' && bytes[j] == b'\\' {
                        2
                    } else {
                        1
                    };
                }
                closed.and_then(|close| {
                    let k = Self::skip_ws(line, close + 1);
                    (bytes.get(k) == Some(&b':')
                        && matches!(bytes.get(k + 1), None | Some(b' ' | b'\t')))
                    .then(|| (Self::unquote(&line[i..=close]), k + 1))
                })
            }
            None
            | Some(
                b'[' | b'{' | b'*' | b'|' | b'>' | b'#' | b'@' | b'`' | b'%' | b',' | b']' | b'}',
            ) => None,
            Some(b'-' | b'?' | b':') if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) => {
                None
            }
            Some(_) => {
                let mut j = i;
                let mut hit = None;
                while j < bytes.len() {
                    if bytes[j] == b'#' && matches!(bytes[j - 1], b' ' | b'\t') {
                        break;
                    }
                    if bytes[j] == b':' && matches!(bytes.get(j + 1), None | Some(b' ' | b'\t')) {
                        let key = line[i..j].trim_end();
                        hit = (!key.is_empty()).then(|| (key.to_string(), j + 1));
                        break;
                    }
                    j += 1;
                }
                hit
            }
        };
        found.map(|(key, vcol)| {
            if let Some(a) = anchor {
                self.anchors.insert(a);
            }
            (key, self.off(li, key_at), vcol)
        })
    }

    /// Canonical value of a quoted scalar (for duplicate-key detection).
    fn unquote(raw: &str) -> String {
        let inner = &raw[1..raw.len().saturating_sub(1).max(1)];
        if raw.starts_with('\'') {
            inner.replace("''", "'")
        } else {
            inner.replace("\\\"", "\"").replace("\\\\", "\\")
        }
    }

    /// A block mapping whose entries start at column `n` (the first one at `(li0, n)`).
    fn block_map(&mut self, li0: usize, n: usize) -> Result<Vec<Entry>, Issue> {
        let mut entries = Vec::new();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut li = li0;
        loop {
            let s = &self.text(li)[n..];
            if s.starts_with('?') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t')) {
                return Err(Issue::new(
                    self.off(li, n),
                    "complex mapping keys (`? key`) are not supported",
                    "use a plain or quoted key",
                ));
            }
            let Some((key, koff, vcol)) = self.find_key(li, n) else {
                return Err(Issue::new(
                    self.off(li, n),
                    "expected a `key: value` mapping entry here (bad indentation or a missing `: `)",
                    "align the line with the other keys of this mapping, or add `: ` after the key",
                ));
            };
            if let Some(first) = seen.get(&key) {
                self.issues.push(Issue::duplicate(
                    koff,
                    *first,
                    format!(
                        "duplicate mapping key `{key}` (first defined on line {})",
                        crate::part::line_of(self.src, *first)
                    ),
                    "remove or rename one of the two keys",
                ));
            } else {
                seen.insert(key.clone(), koff);
            }
            self.last = li;
            let line = self.text(li);
            let (value, children) = if Self::rest_is_empty(line, vcol) {
                self.nested(li, Self::signed(n), true)?
            } else {
                let c = Self::skip_ws(line, vcol);
                self.guarded(|p| p.inline_value(li, c, Self::signed(n)))?
            };
            entries.push(Entry {
                key,
                line: li,
                value,
                children,
            });
            let Some(nl) = self.next_content(self.last + 1) else {
                break;
            };
            let ind = self.indent(nl)?;
            if ind < n {
                break;
            }
            if ind > n {
                return Err(Issue::new(
                    self.off(nl, ind),
                    "bad indentation: this line is indented deeper than the mapping it belongs to",
                    "align it with the other keys, or nest it under a key that ends with `:`",
                ));
            }
            if Self::seq_item(&self.text(nl)[n..]) {
                return Err(Issue::new(
                    self.off(nl, n),
                    "a `- ` sequence item cannot follow a mapping entry at the same indentation",
                    "indent the item under its key, or turn the key into a list",
                ));
            }
            li = nl;
        }
        Ok(entries)
    }

    /// The value of an entry / item on line `li` that has nothing after the indicator: a more
    /// indented block node on the following lines (or a same-indent `- ` list for a mapping key).
    fn nested(
        &mut self,
        li: usize,
        n: isize,
        same_indent_seq: bool,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        self.last = li;
        let Some(nl) = self.next_content(li + 1) else {
            return Ok(("null", Vec::new()));
        };
        let ind = self.indent(nl)?;
        if Self::signed(ind) > n {
            return self.block_node(nl, ind, n);
        }
        if same_indent_seq && Self::signed(ind) == n && Self::seq_item(&self.text(nl)[ind..]) {
            self.guarded(|p| p.block_seq(nl, ind))?;
            return Ok(("array", Vec::new()));
        }
        Ok(("null", Vec::new()))
    }

    /// A block sequence whose `-` indicators sit at column `n` (the first one at `(li0, n)`).
    fn block_seq(&mut self, li0: usize, n: usize) -> Result<(), Issue> {
        let mut li = li0;
        loop {
            self.last = li;
            let line = self.text(li);
            let c = Self::skip_ws(line, n + 1);
            if Self::rest_is_empty(line, n + 1) {
                self.nested(li, Self::signed(n), false)?;
            } else if Self::seq_item(&line[c..]) {
                self.guarded(|p| p.block_seq(li, c))?;
            } else if self.find_key(li, c).is_some() {
                self.guarded(|p| p.block_map(li, c))?;
            } else {
                self.guarded(|p| p.inline_value(li, c, Self::signed(n)))?;
            }
            let Some(nl) = self.next_content(self.last + 1) else {
                break;
            };
            let ind = self.indent(nl)?;
            if ind < n || (ind == n && !Self::seq_item(&self.text(nl)[n..])) {
                break;
            }
            if ind > n {
                return Err(Issue::new(
                    self.off(nl, ind),
                    "bad indentation: this line is indented deeper than its sequence item",
                    "align it with the item's content, or start a new `- ` item",
                ));
            }
            li = nl;
        }
        Ok(())
    }

    /// A value starting mid-line at `(li, c)` (after `key: ` or `- `).
    fn inline_value(
        &mut self,
        li: usize,
        c: usize,
        parent: isize,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        self.last = li;
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut i = c;
        while matches!(bytes.get(i), Some(b'&' | b'!')) {
            let start = i;
            if bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'<') {
                match line[i..].find('>') {
                    Some(close) => i += close + 1,
                    None => {
                        return Err(Issue::new(
                            self.off(li, i),
                            "unclosed verbatim tag `!<`",
                            "close it with `>`",
                        ));
                    }
                }
            } else {
                while bytes
                    .get(i)
                    .is_some_and(|c| !matches!(c, b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}'))
                {
                    i += 1;
                }
            }
            if bytes[start] == b'&' {
                let name = &line[start + 1..i];
                if name.is_empty() {
                    return Err(Issue::new(
                        self.off(li, start),
                        "anchor `&` without a name",
                        "write `&name`",
                    ));
                }
                self.anchors.insert(name.to_string());
            }
            i = Self::skip_ws(line, i);
        }
        if Self::rest_is_empty(line, i) {
            return self.nested(li, parent, false);
        }
        match bytes[i] {
            b'*' => {
                let start = i + 1;
                let mut j = start;
                while bytes.get(j).is_some_and(|c| !matches!(c, b' ' | b'\t')) {
                    j += 1;
                }
                let name = &line[start..j];
                if name.is_empty() {
                    return Err(Issue::new(
                        self.off(li, i),
                        "alias `*` without a name",
                        "write `*name`",
                    ));
                }
                if !self.anchors.contains(name) {
                    self.issues.push(Issue::new(self.off(li, i), format!("undefined alias `*{name}` (no `&{name}` anchor before it in this document)"), "define the anchor first, or fix the alias name"));
                }
                self.trailing(li, j, "an alias")?;
                Ok(("alias", Vec::new()))
            }
            b'|' | b'>' => {
                self.block_scalar(li, i, parent)?;
                Ok(("string", Vec::new()))
            }
            b'"' | b'\'' => {
                let (el, ec) = self.quoted(li, i)?;
                self.last = el;
                self.trailing(el, ec, "a quoted scalar")?;
                Ok(("string", Vec::new()))
            }
            b'[' | b'{' => {
                let mut p = self.off(li, i);
                let kind = self.flow_node(&mut p)?;
                let (el, ec) = self.pos(p);
                self.last = el;
                self.trailing(el, ec, "a flow collection")?;
                Ok((kind, Vec::new()))
            }
            _ => self.plain(li, i, parent).map(|k| (k, Vec::new())),
        }
    }

    /// Only spaces and a comment may follow position `(li, col)`.
    fn trailing(&self, li: usize, col: usize, what: &str) -> Result<(), Issue> {
        let line = self.text(li);
        if Self::rest_is_empty(line, col) {
            return Ok(());
        }
        let at = Self::skip_ws(line, col);
        if at == col && line.as_bytes().get(at) == Some(&b'#') {
            return Err(Issue::new(
                self.off(li, at),
                "a comment needs a space before `#`",
                "write ` # comment`",
            ));
        }
        Err(Issue::new(
            self.off(li, at),
            format!("unexpected text after {what}"),
            "quote the whole value, or move the text to its own line",
        ))
    }

    /// A plain (unquoted) scalar, possibly continued on more-indented lines.
    fn plain(&mut self, li: usize, i: usize, parent: isize) -> Result<&'static str, Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        match bytes[i] {
            b'@' | b'`' | b'%' | b',' | b']' | b'}' => {
                return Err(Issue::new(
                    self.off(li, i),
                    format!(
                        "a plain scalar cannot start with `{}`",
                        char::from(bytes[i])
                    ),
                    "quote the value",
                ));
            }
            b'-' | b'?' | b':' if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) => {
                return Err(Issue::new(
                    self.off(li, i),
                    format!(
                        "block `{}` indicator is not allowed here (on the same line as a key)",
                        char::from(bytes[i])
                    ),
                    "move the nested list / key to the next line and indent it, or quote the value",
                ));
            }
            _ => {}
        }
        let end = self.plain_line(li, i)?;
        let value = line[i..end].trim_end();
        let mut multi = false;
        let mut k = li + 1;
        let mut stop_after_comment = Self::rest_is_empty(line, end) && end < line.len();
        while k < self.end && !stop_after_comment {
            let t = self.text(k);
            if Self::blank(t) {
                k += 1;
                continue;
            }
            if Self::comment_line(t) {
                break;
            }
            let ind = self.indent(k)?;
            if Self::signed(ind) <= parent {
                break;
            }
            let e = self.plain_line(k, ind)?;
            stop_after_comment = e < t.len();
            self.last = k;
            multi = true;
            k += 1;
        }
        Ok(if multi {
            "string"
        } else {
            Self::classify(value)
        })
    }

    /// End of the plain-scalar text on line `li` from column `i` (before a ` #` comment);
    /// rejects `: ` (a mapping indicator inside a plain scalar).
    fn plain_line(&self, li: usize, i: usize) -> Result<usize, Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut j = i;
        while j < bytes.len() {
            if bytes[j] == b'#' && j > i && matches!(bytes[j - 1], b' ' | b'\t') {
                return Ok(j);
            }
            if bytes[j] == b':' && matches!(bytes.get(j + 1), None | Some(b' ' | b'\t')) {
                return Err(Issue::new(
                    self.off(li, j),
                    "mapping values are not allowed here (`: ` inside a plain scalar, or a key indented under a scalar)",
                    "quote the value, or fix the indentation",
                ));
            }
            j += 1;
        }
        Ok(bytes.len())
    }

    /// A `"double"` / `'single'` quoted scalar at `(li, i)`, possibly multi-line; returns the
    /// position just after the closing quote.
    fn quoted(&self, li: usize, i: usize) -> Result<(usize, usize), Issue> {
        let open = self.off(li, i);
        let q = self.text(li).as_bytes()[i];
        let limit = self
            .lines
            .get(self.end.saturating_sub(1))
            .map_or(self.src.len(), |l| l.1);
        let s = self.src.as_bytes();
        let mut p = open + 1;
        while p < limit {
            match s[p] {
                b'\'' if q == b'\'' => {
                    if s.get(p + 1) == Some(&b'\'') {
                        p += 2;
                        continue;
                    }
                    return Ok(self.pos(p + 1));
                }
                b'"' if q == b'"' => return Ok(self.pos(p + 1)),
                b'\\' if q == b'"' => {
                    let width = match s.get(p + 1) {
                        Some(
                            b'0' | b'a' | b'b' | b't' | b'\t' | b'n' | b'v' | b'f' | b'r' | b'e'
                            | b' ' | b'"' | b'/' | b'\\' | b'N' | b'_' | b'L' | b'P' | b'\n'
                            | b'\r',
                        ) => 0,
                        Some(b'x') => 2,
                        Some(b'u') => 4,
                        Some(b'U') => 8,
                        _ => {
                            return Err(Issue::new(
                                p,
                                "invalid escape in double-quoted scalar",
                                "valid escapes: \\0 \\a \\b \\t \\n \\v \\f \\r \\e \\\" \\/ \\\\ \\N \\_ \\L \\P \\xXX \\uXXXX \\UXXXXXXXX",
                            ));
                        }
                    };
                    let hex = self
                        .src
                        .get(p + 2..p + 2 + width)
                        .is_some_and(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
                    if !hex {
                        return Err(Issue::new(
                            p,
                            "invalid hex escape in double-quoted scalar",
                            "use exactly the required hex digits",
                        ));
                    }
                    p += 2 + width;
                }
                _ => p += 1,
            }
        }
        Err(Issue::new(
            open,
            "unclosed quoted scalar",
            format!("close it with `{}`", char::from(q)),
        ))
    }

    /// Flow whitespace: spaces, line breaks and ` #` comments.
    fn flow_ws(&self, p: &mut usize, limit: usize) {
        let s = self.src.as_bytes();
        while *p < limit {
            match s[*p] {
                b' ' | b'\t' | b'\n' | b'\r' => *p += 1,
                b'#' if *p == 0 || matches!(s[*p - 1], b' ' | b'\t' | b'\n') => {
                    while *p < limit && s[*p] != b'\n' {
                        *p += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// One flow node at absolute offset `*p`; returns its kind.
    fn flow_node(&mut self, p: &mut usize) -> Result<&'static str, Issue> {
        if self.depth >= Self::MAX_DEPTH {
            return Err(Issue::new(
                *p,
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the document",
            ));
        }
        self.depth += 1;
        let out = self.flow_node_inner(p);
        self.depth -= 1;
        out
    }

    fn flow_node_inner(&mut self, p: &mut usize) -> Result<&'static str, Issue> {
        let limit = self
            .lines
            .get(self.end.saturating_sub(1))
            .map_or(self.src.len(), |l| l.1);
        let s = self.src.as_bytes();
        while *p < limit && matches!(s[*p], b'&' | b'!') {
            let start = *p;
            while *p < limit
                && !matches!(
                    s[*p],
                    b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                )
            {
                *p += 1;
            }
            if s[start] == b'&' {
                self.anchors.insert(self.src[start + 1..*p].to_string());
            }
            self.flow_ws(p, limit);
        }
        if *p >= limit {
            return Ok("null");
        }
        match s[*p] {
            b'[' | b'{' => {
                let open = *p;
                let close = if s[*p] == b'[' { b']' } else { b'}' };
                let mut seen: BTreeMap<String, usize> = BTreeMap::new();
                *p += 1;
                loop {
                    self.flow_ws(p, limit);
                    if *p >= limit {
                        let what = if close == b']' {
                            "flow sequence `[`"
                        } else {
                            "flow mapping `{`"
                        };
                        return Err(Issue::new(
                            open,
                            format!("unclosed {what}"),
                            format!("close it with `{}`", char::from(close)),
                        ));
                    }
                    if s[*p] == close {
                        *p += 1;
                        return Ok(if close == b']' { "array" } else { "object" });
                    }
                    if matches!(s[*p], b']' | b'}') {
                        return Err(Issue::new(
                            *p,
                            format!("mismatched `{}` in flow collection", char::from(s[*p])),
                            format!("close with `{}`", char::from(close)),
                        ));
                    }
                    if s[*p] == b',' {
                        return Err(Issue::new(
                            *p,
                            "empty entry in flow collection (`,,` or leading `,`)",
                            "remove the extra comma",
                        ));
                    }
                    let key_start = *p;
                    self.flow_node(p)?;
                    let key = Self::flow_key(self.src[key_start..*p].trim());
                    self.flow_ws(p, limit);
                    if *p < limit && s[*p] == b':' {
                        *p += 1;
                        self.flow_ws(p, limit);
                        if *p < limit && !matches!(s[*p], b',' | b']' | b'}') {
                            self.flow_node(p)?;
                        }
                        self.flow_ws(p, limit);
                    }
                    if close == b'}' {
                        if let Some(first) = seen.get(&key) {
                            self.issues.push(Issue::duplicate(
                                key_start,
                                *first,
                                format!("duplicate mapping key `{key}` in flow mapping (first defined on line {})", crate::part::line_of(self.src, *first)),
                                "remove or rename one of the two keys",
                            ));
                        } else {
                            seen.insert(key, key_start);
                        }
                    }
                    if *p < limit && s[*p] == b',' {
                        *p += 1;
                    } else if *p < limit && matches!(s[*p], b']' | b'}') && s[*p] != close {
                        return Err(Issue::new(
                            *p,
                            format!("mismatched `{}` in flow collection", char::from(s[*p])),
                            format!("close with `{}`", char::from(close)),
                        ));
                    } else if *p < limit && s[*p] != close {
                        return Err(Issue::new(
                            *p,
                            format!("expected `,` or `{}` in flow collection", char::from(close)),
                            "separate entries with commas",
                        ));
                    }
                }
            }
            b'"' | b'\'' => {
                let (li, col) = self.pos(*p);
                let (el, ec) = self.quoted(li, col)?;
                *p = self.off(el, ec);
                Ok("string")
            }
            b'*' => {
                let start = *p + 1;
                *p = start;
                while *p < limit
                    && !matches!(
                        s[*p],
                        b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                    )
                {
                    *p += 1;
                }
                let name = &self.src[start..*p];
                if !self.anchors.contains(name) {
                    self.issues.push(Issue::new(start - 1, format!("undefined alias `*{name}` (no `&{name}` anchor before it in this document)"), "define the anchor first, or fix the alias name"));
                }
                Ok("alias")
            }
            b',' | b']' | b'}' => Ok("null"),
            b'@' | b'`' => Err(Issue::new(
                *p,
                format!("a plain scalar cannot start with `{}`", char::from(s[*p])),
                "quote the value",
            )),
            _ => {
                let start = *p;
                while *p < limit {
                    match s[*p] {
                        b',' | b'[' | b']' | b'{' | b'}' => break,
                        b'#' if matches!(s[*p - 1], b' ' | b'\t' | b'\n') => break,
                        b':' if *p + 1 >= limit
                            || matches!(
                                s[*p + 1],
                                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                            ) =>
                        {
                            break;
                        }
                        _ => *p += 1,
                    }
                }
                let text = self.src[start..*p].trim_end();
                *p = start + text.len();
                Ok(if text.contains('\n') {
                    "string"
                } else {
                    Self::classify(text)
                })
            }
        }
    }

    /// Canonical key text of a flow-mapping key.
    fn flow_key(raw: &str) -> String {
        if raw.len() >= 2 && (raw.starts_with('"') || raw.starts_with('\'')) {
            Self::unquote(raw)
        } else {
            raw.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }

    /// A `|` / `>` block scalar whose header is at `(li, i)` inside a parent indented `parent`.
    fn block_scalar(&mut self, li: usize, i: usize, parent: isize) -> Result<(), Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut j = i + 1;
        let (mut digit, mut chomp) = (None, false);
        while let Some(&c) = bytes.get(j) {
            match c {
                b'1'..=b'9' if digit.is_none() => digit = Some(usize::from(c - b'0')),
                b'+' | b'-' if !chomp => chomp = true,
                _ => break,
            }
            j += 1;
        }
        if !(j >= bytes.len() || matches!(bytes[j], b' ' | b'\t')) || !Self::rest_is_empty(line, j)
        {
            return Err(Issue::new(
                self.off(li, i),
                "invalid block scalar header",
                "use `|`, `>`, optionally with one of `+`/`-` and an indentation digit 1-9, then a line break",
            ));
        }
        self.last = li;
        let base = usize::try_from(parent.max(0)).unwrap_or(0);
        let content = if let Some(d) = digit {
            base + d
        } else {
            let first = (li + 1..self.end).find(|k| !Self::blank(self.text(*k)));
            let Some(k) = first else {
                return Ok(());
            };
            let ind = self.text(k).bytes().take_while(|c| *c == b' ').count();
            if Self::signed(ind) <= parent {
                return Ok(());
            }
            ind
        };
        for k in li + 1..self.end {
            let t = self.text(k);
            if Self::blank(t) {
                continue;
            }
            if t.bytes().take_while(|c| *c == b' ').count() < content {
                break;
            }
            self.last = k;
        }
        Ok(())
    }

    fn signed(n: usize) -> isize {
        isize::try_from(n).unwrap_or(isize::MAX)
    }

    /// Core-schema kind of a plain scalar.
    fn classify(v: &str) -> &'static str {
        match v {
            "" | "~" | "null" | "Null" | "NULL" => return "null",
            "true" | "True" | "TRUE" | "false" | "False" | "FALSE" => return "bool",
            ".nan" | ".NaN" | ".NAN" => return "number",
            _ => {}
        }
        let u = v.strip_prefix(['+', '-']).unwrap_or(v);
        if matches!(u, ".inf" | ".Inf" | ".INF") {
            return "number";
        }
        let all = |s: &str, f: fn(&u8) -> bool| !s.is_empty() && s.as_bytes().iter().all(f);
        if let Some(h) = v.strip_prefix("0x") {
            return if all(h, u8::is_ascii_hexdigit) {
                "number"
            } else {
                "string"
            };
        }
        if let Some(o) = v.strip_prefix("0o") {
            return if all(o, |c| (b'0'..=b'7').contains(c)) {
                "number"
            } else {
                "string"
            };
        }
        let (mant, exp) = match u.find(['e', 'E']) {
            Some(e) => (&u[..e], Some(&u[e + 1..])),
            None => (u, None),
        };
        let (int, frac) = mant
            .split_once('.')
            .map_or((mant, None), |(a, b)| (a, Some(b)));
        let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        let mant_ok = digits(int)
            && frac.is_none_or(digits)
            && !(int.is_empty() && frac.is_none_or(str::is_empty));
        let exp_ok =
            exp.is_none_or(|e| all(e.strip_prefix(['+', '-']).unwrap_or(e), u8::is_ascii_digit));
        if mant_ok && exp_ok {
            "number"
        } else {
            "string"
        }
    }
}

/// Top-level keys whose block-mapping children are separate symbols (CI jobs, compose services).
pub const NESTED_KEYS: [&str; 2] = ["jobs", "services"];

/// The first syntax error (parsing stops there) plus every duplicate key / undefined alias and,
/// in a GitHub Actions workflow, every unknown, self-referencing or cyclic job `needs`.
pub fn check(text: &str) -> Vec<Issue> {
    let mut out = match parse(text) {
        Ok((docs, mut issues)) => {
            issues.extend(workflow_issues(&WorkflowSrc::new(text).workflows(&docs)));
            issues
        }
        Err(issues) => issues,
    };
    out.sort_by_key(|i| i.offset);
    out
}

/// Lossless partition of `text`, or `None` when it has a YAML syntax error.
pub fn partition(text: &str) -> Option<Vec<crate::part::Part>> {
    use crate::part::{DEFAULT_NAMESPACE, LineChunker, Part};
    let (docs, _) = parse(text).ok()?;
    let mut chunker = LineChunker::new(text);
    let mut comments = BTreeSet::new();
    for (k, doc) in docs.iter().enumerate() {
        comments.extend(doc.comments.iter().copied());
        let ns = if k == 0 {
            DEFAULT_NAMESPACE.to_string()
        } else {
            format!("doc{}", k + 1)
        };
        let scoped = |key: &str| {
            if k == 0 {
                key.to_string()
            } else {
                format!("{ns}.{key}")
            }
        };
        let part = |kind: &'static str,
                    name: &str,
                    value: &'static str,
                    namespace: String,
                    path: String| {
            let mut p = Part::new(kind, name, value, 0, 0);
            p.namespace = namespace;
            p.path = path;
            p
        };
        if let Some(m) = doc.marker {
            chunker.anchor(
                m,
                part("separator", "---", "text", ns.clone(), scoped("---")),
            );
        }
        if doc.root == "object" && !doc.entries.is_empty() {
            for e in &doc.entries {
                chunker.anchor(
                    e.line,
                    part("key", &e.key, e.value, ns.clone(), scoped(&e.key)),
                );
                if NESTED_KEYS.contains(&e.key.as_str()) {
                    for c in &e.children {
                        let path = format!("{}.{}", scoped(&e.key), c.key);
                        chunker.anchor(c.line, part("key", &c.key, c.value, scoped(&e.key), path));
                    }
                }
            }
        } else if let Some(first) = doc.first.filter(|f| Some(*f) != doc.marker) {
            chunker.anchor(
                first,
                part(
                    "document",
                    "(document)",
                    doc.root,
                    ns.clone(),
                    scoped("(document)"),
                ),
            );
        }
    }
    let mut parts = chunker.finish(|idx, _| comments.contains(&idx));
    crate::part::dedupe_names(&mut parts);
    Some(parts)
}

/// One GitHub Actions job: its id, the jobs it `needs` and its `run:` steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Job id (its key under `jobs:`).
    pub id: String,
    /// `(job id, byte offset)` of every entry of its `needs:` (scalar, flow list or block list).
    pub needs: Vec<(String, usize)>,
    /// Every `run:` step, in order.
    pub runs: Vec<RunStep>,
}

/// One `run:` step of a GitHub Actions job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStep {
    /// The shell script (`|` blocks de-indented, `>` blocks and multi-line plain scalars folded
    /// into one line).
    pub script: String,
    /// The step's `working-directory`, else the job's / workflow's `defaults.run` one, else `""`
    /// (the repository root).
    pub dir: String,
}

/// One GitHub Actions workflow document: a top-level `on:` plus a `jobs:` block mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    /// Namespace of its job symbols: `jobs` (first document) or `doc<N>.jobs`.
    pub namespace: String,
    pub jobs: Vec<Job>,
}

/// Every GitHub Actions workflow document of `text` (none when it does not parse).
pub fn workflows(text: &str) -> Vec<Workflow> {
    parse(text).map_or_else(
        |_| Vec::new(),
        |(docs, _)| WorkflowSrc::new(text).workflows(&docs),
    )
}

/// Line access for the workflow extractor; the text has already parsed cleanly.
#[derive(Debug)]
struct WorkflowSrc<'a> {
    text: &'a str,
    /// `(start, end)` of every line, line break included.
    spans: Vec<(usize, usize)>,
}

impl<'a> WorkflowSrc<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            spans: line_spans(text),
        }
    }

    /// The workflow documents among `docs` (documents with top-level `on` and `jobs` keys).
    fn workflows(&self, docs: &[Document]) -> Vec<Workflow> {
        docs.iter()
            .enumerate()
            .filter(|(_, doc)| doc.entries.iter().any(|e| e.key == "on"))
            .filter_map(|(k, doc)| {
                let jobs = Self::child(&doc.entries, "jobs").filter(|e| e.value == "object")?;
                let workflow_dir = self.defaults_dir(&doc.entries);
                Some(Workflow {
                    namespace: if k == 0 {
                        "jobs".to_string()
                    } else {
                        format!("doc{}.jobs", k + 1)
                    },
                    jobs: jobs
                        .children
                        .iter()
                        .map(|job| self.job(job, &workflow_dir))
                        .collect(),
                })
            })
            .collect()
    }

    fn job(&self, entry: &Entry, workflow_dir: &str) -> Job {
        let job_dir = self.defaults_dir(&entry.children);
        let dir = if job_dir.is_empty() {
            workflow_dir
        } else {
            &job_dir
        };
        Job {
            id: entry.key.clone(),
            needs: Self::child(&entry.children, "needs")
                .map(|n| self.needs(n.line))
                .unwrap_or_default()
                .into_iter()
                // An alias (`*deps`) cannot be resolved here: it is neither checked nor linked.
                .filter(|(id, _)| !id.is_empty() && !id.starts_with('*'))
                .collect(),
            runs: Self::child(&entry.children, "steps")
                .map(|s| self.runs(s.line, dir))
                .unwrap_or_default(),
        }
    }

    fn child<'e>(entries: &'e [Entry], key: &str) -> Option<&'e Entry> {
        entries.iter().find(|e| e.key == key)
    }

    /// `defaults.run.working-directory` among `entries`, else `""`.
    fn defaults_dir(&self, entries: &[Entry]) -> String {
        Self::child(entries, "defaults")
            .and_then(|d| Self::child(&d.children, "run"))
            .and_then(|r| Self::child(&r.children, "working-directory"))
            .and_then(|w| {
                let line = self.line(w.line);
                Self::after_colon(line, Self::indent(line)).map(|v| Self::scalar(&line[v..]))
            })
            .unwrap_or_default()
    }

    /// Line `li` without its line break.
    fn line(&self, li: usize) -> &'a str {
        self.spans.get(li).map_or("", |&(s, e)| {
            self.text[s..e]
                .trim_end_matches('\n')
                .trim_end_matches('\r')
        })
    }

    fn offset(&self, li: usize, col: usize) -> usize {
        self.spans.get(li).map_or(self.text.len(), |l| l.0 + col)
    }

    fn indent(line: &str) -> usize {
        line.bytes().take_while(|b| *b == b' ').count()
    }

    /// A blank or comment-only line.
    fn skip(line: &str) -> bool {
        let t = line.trim_start();
        t.is_empty() || t.starts_with('#')
    }

    /// Column just after the `:` of the `key: value` entry whose key starts at `col` of `line`.
    fn after_colon(line: &str, col: usize) -> Option<usize> {
        let b = line.as_bytes();
        let mut i = col;
        if let Some(&q @ (b'"' | b'\'')) = b.get(i) {
            i += 1;
            while i < b.len() && b[i] != q {
                i += if q == b'"' && b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        }
        while i < b.len() {
            if b[i] == b':' && matches!(b.get(i + 1), None | Some(b' ' | b'\t')) {
                return Some(i + 1);
            }
            i += 1;
        }
        None
    }

    /// Decoded single-line scalar `raw`: `&anchor` / `!tag` dropped, quotes removed, a ` #`
    /// comment cut off.
    fn scalar(raw: &str) -> String {
        let mut t = raw.trim();
        while t.starts_with(['&', '!']) {
            t = t
                .split_once([' ', '\t'])
                .map_or("", |(_, r)| r.trim_start());
        }
        let b = t.as_bytes();
        if let Some(&q @ (b'"' | b'\'')) = b.first() {
            let mut i = 1;
            while i < b.len() {
                if b[i] == q {
                    if q == b'\'' && b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    return Parser::unquote(&t[..=i]);
                }
                i += if q == b'"' && b[i] == b'\\' { 2 } else { 1 };
            }
            return t[1..].to_string();
        }
        let end = (1..b.len())
            .find(|&i| b[i] == b'#' && matches!(b[i - 1], b' ' | b'\t'))
            .unwrap_or(b.len());
        t[..end].trim_end().to_string()
    }

    /// `(job id, byte offset)` of every entry of the `needs:` value whose key is on line `li`.
    fn needs(&self, li: usize) -> Vec<(String, usize)> {
        let line = self.line(li);
        let ind = Self::indent(line);
        let Some(vcol) = Self::after_colon(line, ind) else {
            return Vec::new();
        };
        let mut col = Parser::skip_ws(line, vcol);
        while matches!(line.as_bytes().get(col), Some(b'&' | b'!')) {
            col = Parser::skip_ws(
                line,
                col + line[col..].find([' ', '\t']).unwrap_or(line.len() - col),
            );
        }
        let rest = &line[col..];
        if rest.is_empty() || rest.starts_with('#') {
            return self.block_items(li, ind);
        }
        if rest.starts_with('[') {
            return self.flow_items(self.offset(li, col) + 1);
        }
        vec![(Self::scalar(rest), self.offset(li, col))]
    }

    /// Items of the block sequence that is the value of the key indented `ind` on line `li`.
    fn block_items(&self, li: usize, ind: usize) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for k in li + 1..self.spans.len() {
            let line = self.line(k);
            if Self::skip(line) {
                continue;
            }
            let i = Self::indent(line);
            let item = Parser::seq_item(&line[i..]);
            if i < ind || (i == ind && !item) {
                break;
            }
            if item {
                let c = Parser::skip_ws(line, i + 1);
                out.push((Self::scalar(&line[c..]), self.offset(k, c)));
            }
        }
        out
    }

    /// Items of the flow sequence whose first item starts at or after byte `start`.
    fn flow_items(&self, start: usize) -> Vec<(String, usize)> {
        let b = self.text.as_bytes();
        let mut out = Vec::new();
        let mut p = start;
        loop {
            while p < b.len() {
                match b[p] {
                    b' ' | b'\t' | b'\n' | b'\r' => p += 1,
                    b'#' => {
                        while p < b.len() && b[p] != b'\n' {
                            p += 1;
                        }
                    }
                    _ => break,
                }
            }
            let item = p;
            let mut quote = None;
            while p < b.len() {
                match (quote, b[p]) {
                    (Some(b'"'), b'\\') => p += 1,
                    (Some(q), c) if c == q => quote = None,
                    (None, q @ (b'"' | b'\'')) => quote = Some(q),
                    (None, b',' | b']') => break,
                    // A ` #` comment runs to the end of its line (commas in it separate nothing).
                    (None, b'#') if matches!(b[p - 1], b' ' | b'\t') => {
                        while p + 1 < b.len() && b[p + 1] != b'\n' {
                            p += 1;
                        }
                    }
                    _ => {}
                }
                p += 1;
            }
            let raw = self.text.get(item..p.min(b.len())).unwrap_or_default();
            if !raw.trim().is_empty() {
                out.push((Self::scalar(raw), item));
            }
            if p >= b.len() || b[p] == b']' {
                return out;
            }
            p += 1;
        }
    }

    /// Every `run:` step of the `steps:` sequence whose key is on line `li`.
    fn runs(&self, li: usize, default_dir: &str) -> Vec<RunStep> {
        let line = self.line(li);
        let ind = Self::indent(line);
        let inline = Self::after_colon(line, ind).is_none_or(|v| !Parser::rest_is_empty(line, v));
        let mut out = Vec::new();
        if inline {
            return out;
        }
        let mut item_ind: Option<usize> = None;
        let mut key_col: Option<usize> = None;
        let mut step: (Option<String>, Option<String>) = (None, None);
        let mut k = li + 1;
        while k < self.spans.len() {
            let line = self.line(k);
            if Self::skip(line) {
                k += 1;
                continue;
            }
            let i = Self::indent(line);
            let is_item = Parser::seq_item(&line[i..]);
            let n = *item_ind.get_or_insert(i);
            if i < n || i < ind || (i == n && !is_item) {
                break;
            }
            let col = if i == n {
                Self::flush(&mut out, &mut step, default_dir);
                let c = Parser::skip_ws(line, i + 1);
                if Parser::rest_is_empty(line, c) {
                    key_col = None;
                    k += 1;
                    continue;
                }
                key_col = Some(c);
                c
            } else {
                if *key_col.get_or_insert(i) != i {
                    k += 1;
                    continue;
                }
                i
            };
            k = self.step_key(k, col, &mut step);
        }
        Self::flush(&mut out, &mut step, default_dir);
        out
    }

    fn flush(
        out: &mut Vec<RunStep>,
        step: &mut (Option<String>, Option<String>),
        default_dir: &str,
    ) {
        let (run, dir) = std::mem::take(step);
        if let Some(script) = run {
            out.push(RunStep {
                script,
                dir: dir.unwrap_or_else(|| default_dir.to_string()),
            });
        }
    }

    /// Record the step entry whose key is at `(k, col)` when it is `run` or
    /// `working-directory`; returns the first line after its value.
    fn step_key(&self, k: usize, col: usize, step: &mut (Option<String>, Option<String>)) -> usize {
        let line = self.line(k);
        let mut end = k + 1;
        while end < self.spans.len() {
            let l = self.line(end);
            if !l.trim().is_empty() && Self::indent(l) <= col {
                break;
            }
            end += 1;
        }
        let Some(vcol) = Self::after_colon(line, col) else {
            return end;
        };
        let rest = line[vcol..].trim_start();
        match Self::scalar(&line[col..vcol - 1]).as_str() {
            "run" => step.0 = Some(self.value(rest, k + 1, end)),
            "working-directory" => step.1 = Some(Self::scalar(rest)),
            _ => {}
        }
        end
    }

    /// Text of a value whose inline part is `rest` and whose continuation lines are `from..to`.
    fn value(&self, rest: &str, from: usize, to: usize) -> String {
        let lines: Vec<&str> = (from..to).map(|k| self.line(k)).collect();
        if rest.starts_with(['|', '>']) {
            let strip = lines
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| Self::indent(l))
                .min()
                .unwrap_or(0);
            let body: Vec<&str> = lines.iter().map(|l| l.get(strip..).unwrap_or("")).collect();
            return body.join(if rest.starts_with('>') { " " } else { "\n" });
        }
        let mut out = Self::scalar(rest);
        if !rest.starts_with(['"', '\'']) {
            for l in lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                out.push(' ');
                out.push_str(l);
            }
        }
        out
    }
}

/// `needs` defects of every workflow job: unknown job ids, self-dependencies and dependency
/// cycles (each job on a cycle is reported once, at its `needs` entry that leads back to it).
fn workflow_issues(workflows: &[Workflow]) -> Vec<Issue> {
    let mut out = Vec::new();
    for wf in workflows {
        let ids: BTreeSet<&str> = wf.jobs.iter().map(|j| j.id.as_str()).collect();
        let known = ids.iter().copied().collect::<Vec<_>>().join("`, `");
        let mut graph: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
        for job in &wf.jobs {
            for (need, at) in &job.needs {
                if *need == job.id {
                    out.push(Issue::new(
                        *at,
                        format!("job `{}` needs itself", job.id),
                        "remove the job's own id from its `needs`",
                    ));
                } else if !ids.contains(need.as_str()) {
                    out.push(Issue::new(
                        *at,
                        format!(
                            "job `{}` needs unknown job `{need}` (jobs in this workflow: `{known}`)",
                            job.id
                        ),
                        "list only ids of jobs defined under `jobs:` in this workflow",
                    ));
                } else {
                    graph.entry(job.id.as_str()).or_default().push((need, *at));
                }
            }
        }
        // Peel off every job whose `needs` all (transitively) end: only the rest can be on a
        // cycle, so an acyclic workflow is checked in linear time.
        let mut pending: BTreeMap<&str, usize> = graph.iter().map(|(j, n)| (*j, n.len())).collect();
        let mut needed_by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (job, needs) in &graph {
            for (need, _) in needs {
                needed_by.entry(need).or_default().push(job);
            }
        }
        let mut done: BTreeSet<&str> = BTreeSet::new();
        let mut ready: Vec<&str> = ids
            .iter()
            .copied()
            .filter(|j| !pending.contains_key(j))
            .collect();
        while let Some(job) = ready.pop() {
            if !done.insert(job) {
                continue;
            }
            for dependent in needed_by.get(job).into_iter().flatten() {
                if let Some(n) = pending.get_mut(dependent) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        ready.push(dependent);
                    }
                }
            }
        }
        for job in wf.jobs.iter().filter(|j| !done.contains(j.id.as_str())) {
            for (need, at) in graph.get(job.id.as_str()).into_iter().flatten() {
                if let Some(path) = needs_path(&graph, need, &job.id) {
                    out.push(Issue::new(
                        *at,
                        format!(
                            "dependency cycle between jobs: `{}` -> `{}`",
                            job.id,
                            path.join("` -> `")
                        ),
                        "remove one `needs` entry of the cycle",
                    ));
                    break;
                }
            }
        }
    }
    out
}

/// Shortest `needs` path `from` -> ... -> `to` (both included) in `graph`, if any.
fn needs_path<'g>(
    graph: &BTreeMap<&'g str, Vec<(&'g str, usize)>>,
    from: &'g str,
    to: &str,
) -> Option<Vec<&'g str>> {
    let mut parent: BTreeMap<&str, &'g str> = BTreeMap::new();
    let mut seen = BTreeSet::from([from]);
    let mut queue = std::collections::VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        if cur == to {
            let mut path = vec![cur];
            let mut at = cur;
            while let Some(&p) = parent.get(at) {
                path.push(p);
                at = p;
            }
            path.reverse();
            return Some(path);
        }
        for (next, _) in graph.get(cur).into_iter().flatten() {
            if seen.insert(*next) {
                parent.insert(next, cur);
                queue.push_back(next);
            }
        }
    }
    None
}

#[cfg(test)]
mod workflow_tests {
    use super::{Job, RunStep, check, workflows};

    fn jobs(text: &str) -> Vec<Job> {
        let mut wfs = workflows(text);
        assert_eq!(wfs.len(), 1, "{text}");
        assert_eq!(wfs[0].namespace, "jobs");
        wfs.remove(0).jobs
    }

    fn needs(job: &Job) -> Vec<&str> {
        job.needs.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn run(script: &str, dir: &str) -> RunStep {
        RunStep {
            script: script.into(),
            dir: dir.into(),
        }
    }

    #[test]
    fn needs_in_every_yaml_form_and_run_steps_are_extracted() {
        let text = concat!(
            "on: push\n",
            "defaults:\n  run:\n    working-directory: web\n",
            "jobs:\n",
            "  build:\n    runs-on: x\n    steps:\n",
            "      - uses: actions/checkout@v4\n",
            "      - name: Build\n        run: npm run build # comment\n",
            "      - run: |\n          cd sub\n          npm test\n        working-directory: ./api\n",
            "      - run: >-\n          npm run\n          lint\n",
            "      -\n        run: \"yarn e2e\"\n",
            "      - with:\n          run: not-a-step\n",
            "  lint:\n    needs: build\n    defaults:\n      run:\n        working-directory: tools\n    steps:\n    - run: pnpm check\n",
            "  test:\n    needs: [build, 'lint']\n",
            "  e2e:\n    needs: [\n      build,\n      \"test\" ]\n",
            "  deploy:\n    needs:\n      # the gate\n      - build\n      - \"e2e\" # last\n    steps: []\n",
            "  same:\n    needs:\n    - deploy\n",
        );
        assert!(check(text).is_empty(), "{:?}", check(text));
        let jobs = jobs(text);
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, ["build", "lint", "test", "e2e", "deploy", "same"]);
        assert!(needs(&jobs[0]).is_empty());
        assert_eq!(needs(&jobs[1]), ["build"]);
        assert_eq!(needs(&jobs[2]), ["build", "lint"]);
        assert_eq!(needs(&jobs[3]), ["build", "test"]);
        assert_eq!(needs(&jobs[4]), ["build", "e2e"]);
        assert_eq!(needs(&jobs[5]), ["deploy"]);
        for job in &jobs {
            for (need, at) in &job.needs {
                assert!(
                    text[*at..]
                        .trim_start_matches(['"', '\''])
                        .starts_with(need.as_str())
                );
            }
        }
        assert_eq!(
            jobs[0].runs,
            [
                run("npm run build", "web"),
                run("cd sub\nnpm test", "./api"),
                run("npm run lint", "web"),
                run("yarn e2e", "web"),
            ]
        );
        assert_eq!(jobs[1].runs, [run("pnpm check", "tools")]);
        assert!(jobs[4].runs.is_empty());
    }

    #[test]
    fn only_workflow_documents_are_workflows() {
        assert!(workflows("jobs:\n  a:\n    needs: nope\n").is_empty());
        assert!(workflows("on: push\njobs: [a]\n").is_empty());
        assert!(workflows("on: [push\n").is_empty());
        assert!(check("services:\n  a:\n    needs: nope\n").is_empty());
        let multi = workflows("kind: x\n---\non: push\njobs:\n  a:\n    needs: a2\n  a2: {}\n");
        assert_eq!(multi.len(), 1);
        assert_eq!(multi[0].namespace, "doc2.jobs");
    }

    #[test]
    fn unknown_self_and_cyclic_needs_are_rejected_with_lines() {
        let head = "on: push\njobs:\n  build:\n    runs-on: x\n";
        let cases: [(&str, &str, u32); 7] = [
            (
                "  deploy:\n    needs: nonexistent_job\n",
                "job `deploy` needs unknown job `nonexistent_job` (jobs in this workflow: `build`, `deploy`)",
                6,
            ),
            (
                "  deploy:\n    needs: [build, missing]\n",
                "needs unknown job `missing`",
                6,
            ),
            (
                "  deploy:\n    needs:\n      - build\n      - 'missing'\n",
                "needs unknown job `missing`",
                8,
            ),
            (
                "  deploy:\n    needs: deploy\n",
                "job `deploy` needs itself",
                6,
            ),
            (
                "  deploy:\n    needs: [build]\n  a:\n    needs: b\n  b:\n    needs:\n      - a\n",
                "dependency cycle between jobs: `a` -> `b` -> `a`",
                8,
            ),
            (
                "  deploy:\n    needs: [build]\n  a:\n    needs: b\n  b:\n    needs:\n      - a\n",
                "dependency cycle between jobs: `b` -> `a` -> `b`",
                11,
            ),
            (
                "  a:\n    needs: c\n  b:\n    needs: a\n  c:\n    needs: [b]\n",
                "dependency cycle between jobs: `a` -> `c` -> `b` -> `a`",
                6,
            ),
        ];
        for (tail, needle, line) in cases {
            let text = format!("{head}{tail}");
            let issues = check(&text);
            let hit = issues.iter().find(|i| i.message.contains(needle));
            assert!(hit.is_some(), "{text:?}: {issues:?}");
            assert_eq!(
                hit.map(|i| crate::part::line_of(&text, i.offset)),
                Some(line),
                "{text:?}: {issues:?}"
            );
        }
        let ok = format!("{head}  test:\n    needs: build\n  deploy:\n    needs: [build, test]\n");
        assert!(check(&ok).is_empty());
        // Aliases are not resolved (no false positive); flow-list comments are not job ids.
        let tricky = format!(
            "{head}  test:\n    needs: &deps [build]\n  deploy:\n    needs: *deps\n  e2e:\n    needs: [\n      build, # first, really\n      test # then\n    ]\n  last:\n    needs:\n      - *deps\n      - e2e\n"
        );
        assert!(check(&tricky).is_empty(), "{:?}", check(&tricky));
        let jobs = jobs(&tricky);
        assert_eq!(needs(&jobs[2]), Vec::<&str>::new());
        assert_eq!(needs(&jobs[3]), ["build", "test"]);
        assert_eq!(needs(&jobs[4]), ["e2e"]);
    }
}

#[cfg(test)]
mod tests {
    use super::{check, partition};

    fn shown(text: &str) -> Vec<(String, String, String)> {
        partition(text)
            .unwrap()
            .into_iter()
            .map(|p| {
                (
                    format!("{}:{}", p.namespace, p.name),
                    p.value.to_string(),
                    text[p.start..p.end].to_string(),
                )
            })
            .collect()
    }

    fn assert_clean_lossless(name: &str, text: &str) -> Vec<crate::part::Part> {
        let issues = check(text);
        assert!(issues.is_empty(), "{name}: {issues:?}");
        let parts = partition(text).unwrap_or_else(|| panic!("{name} must partition"));
        let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
        assert_eq!(joined, text, "{name}: lossless");
        parts
    }

    #[test]
    fn real_repo_workflows_are_clean_and_jobs_are_symbols() {
        let ci = include_str!("../../../.github/workflows/ci.yml");
        let parts = assert_clean_lossless("ci.yml", ci);
        for f in [
            (
                "bug_report.yml",
                include_str!("../../../.github/ISSUE_TEMPLATE/bug_report.yml"),
            ),
            (
                "feature_request.yml",
                include_str!("../../../.github/ISSUE_TEMPLATE/feature_request.yml"),
            ),
            (
                "config.yml",
                include_str!("../../../.github/ISSUE_TEMPLATE/config.yml"),
            ),
        ] {
            assert_clean_lossless(f.0, f.1);
        }
        let names: Vec<String> = parts
            .iter()
            .map(|p| format!("{}:{}", p.namespace, p.name))
            .collect();
        for want in [
            "config:name",
            "config:on",
            "config:jobs",
            "jobs:changes",
            "jobs:rust",
            "jobs:ts-adapter",
            "jobs:lean4",
            "jobs:quint",
        ] {
            assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
        }
        let changes = parts.iter().find(|p| p.name == "changes").unwrap();
        assert!(
            ci[changes.start..changes.end].starts_with("  # Decide which path-filtered jobs"),
            "leading comment attaches to the job"
        );
        assert_eq!(
            (changes.path.as_str(), changes.value),
            ("jobs.changes", "object")
        );
    }

    #[test]
    fn keys_nested_jobs_and_multi_documents_partition() {
        let text = "# header\n\nname: CI\non: [push]\njobs:\n  # first\n  build:\n    runs-on: x\n\n  test:\n    steps:\n      - run: |\n          echo hi\n          # not a yaml comment\n---\nkind: Service\nservices:\n  web:\n    image: nginx\n...\n--- |\n  literal doc\n---\n- a\n- b\n";
        let s = shown(text);
        let want: Vec<(&str, &str, &str)> = vec![
            ("config:(preamble)", "text", "# header\n\n"),
            ("config:name", "string", "name: CI\n"),
            ("config:on", "array", "on: [push]\n"),
            ("config:jobs", "object", "jobs:\n"),
            (
                "jobs:build",
                "object",
                "  # first\n  build:\n    runs-on: x\n\n",
            ),
            (
                "jobs:test",
                "object",
                "  test:\n    steps:\n      - run: |\n          echo hi\n          # not a yaml comment\n",
            ),
            ("doc2:---", "text", "---\n"),
            ("doc2:kind", "string", "kind: Service\n"),
            ("doc2:services", "object", "services:\n"),
            (
                "doc2.services:web",
                "object",
                "  web:\n    image: nginx\n...\n",
            ),
            ("doc3:---", "text", "--- |\n  literal doc\n"),
            ("doc4:---", "text", "---\n"),
            ("doc4:(document)", "array", "- a\n- b\n"),
        ];
        let got: Vec<(&str, &str, &str)> = s
            .iter()
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
        assert_eq!(got, want);
        assert_clean_lossless("multi", text);
    }

    #[test]
    fn valid_yaml_constructs_pass() {
        let text = concat!(
            "base: &base\n  a: 1\n  b: [x, \"y\", {k: v}]\nderived:\n  <<: *base\n  c: *base\n",
            "list:\n- one\n- two: 2\n  three: 3\n- - nested\n  - seq\n-\n  late: item\n",
            "folded: >-\n  some\n  text\n\nkeep: |+\n  x\n\nindented: |2\n    two extra\n",
            "plain: multi\n  line plain\n  scalar\n",
            "quoted: \"esc \\t \\u00e9 \\\" \\x41\"\nsingle: 'it''s'\nmultiq: \"a\n  b\"\n",
            "url: http://example.com:8080/x\nwin: C:\\path\ntime: 12:30\n",
            "flow: {a: 1, 'b': [1, 2,], c: {d: null}}\nempty: []\nnone:\ntilde: ~\nnum: -1.5e3\nhex: 0x1F\n",
            "\"quoted key\": 1\n'single key': 2\n? not used\n",
        );
        let only_complex_key = check(text);
        assert_eq!(only_complex_key.len(), 1, "{only_complex_key:?}");
        assert!(only_complex_key[0].message.contains("complex mapping keys"));
        let text = text.replace("? not used\n", "");
        let parts = assert_clean_lossless("constructs", &text);
        let kind = |n: &str| parts.iter().find(|p| p.name == n).map(|p| p.value).unwrap();
        assert_eq!(
            (
                kind("base"),
                kind("folded"),
                kind("none"),
                kind("tilde"),
                kind("num"),
                kind("hex")
            ),
            ("object", "string", "null", "null", "number", "number")
        );
        assert_eq!(
            (kind("list"), kind("flow"), kind("url"), kind("time")),
            ("array", "object", "string", "string")
        );
    }

    #[test]
    fn hostile_yaml_is_rejected_with_lines() {
        let cases: [(&str, &str, u32); 18] = [
            (
                "a: 1\na: 2\n",
                "duplicate mapping key `a` (first defined on line 1)",
                2,
            ),
            (
                "jobs:\n  x:\n    a: 1\n  x:\n    b: 2\n",
                "duplicate mapping key `x`",
                4,
            ),
            ("\"a\": 1\na: 2\n", "duplicate mapping key `a`", 2),
            (
                "m: {a: 1, a: 2}\n",
                "duplicate mapping key `a` in flow mapping",
                1,
            ),
            ("a:\n\tb: 1\n", "tab character used for indentation", 2),
            ("a:\n  b: 1\n c: 2\n", "bad indentation", 3),
            (
                "a:\n  b: 1\n    c: 2\n",
                "mapping values are not allowed here",
                3,
            ),
            ("a: b: c\n", "mapping values are not allowed here", 1),
            ("a: \"open\nb: 2\n", "unclosed quoted scalar", 1),
            ("a: 'open\n", "unclosed quoted scalar", 1),
            ("a: [1, 2\nb: 3\n", "unclosed flow sequence", 1),
            ("a: {x: 1\n", "unclosed flow mapping", 1),
            ("a: [1, 2}\n", "mismatched `}`", 1),
            ("a: *nope\n", "undefined alias `*nope`", 1),
            ("a: |x\n  t\n", "invalid block scalar header", 1),
            ("a: \"\\q\"\n", "invalid escape", 1),
            ("a: @x\n", "cannot start with `@`", 1),
            (
                "- a\nb: 1\n",
                "unexpected content after the document's root node",
                2,
            ),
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
        let deep = format!("a: {}{}\n", "[".repeat(5000), "]".repeat(5000));
        assert!(check(&deep)[0].message.contains("nesting deeper"));
        let mut deep_block = String::new();
        for i in 0..300 {
            deep_block.push_str(&" ".repeat(i));
            deep_block.push_str("k:\n");
        }
        assert!(check(&deep_block)[0].message.contains("nesting deeper"));
    }
}
