//! Strict JSON (RFC 8259) and JSONC (`//` / `/* */` comments, trailing commas) parser,
//! validator and top-level member partitioner.
//!
//! A top-level object becomes a `preamble` (`{` and the rest of its line), one `key` part per
//! member (leading whitespace / comments, `"key": value`, the separating comma and a same-line
//! trailing comment) and an `epilogue` (`}` and everything after it). Any other document is one
//! `document` part. Commas between members are normalised at projection ([`fix_commas`]).

use crate::part::{Issue, Part};
use std::collections::BTreeMap;

/// Lossless partition of `text`, or `None` when it is not valid JSON(C) syntax.
pub fn partition(text: &str, jsonc: bool) -> Option<Vec<Part>> {
    let mut p = Parser::new(text, jsonc);
    p.ws().ok()?;
    if p.peek() != Some(b'{') {
        let kind = p.value(0).ok()?;
        p.ws().ok()?;
        if p.i != p.s.len() {
            return None;
        }
        return Some(vec![Part::new(
            "document",
            "(document)",
            kind,
            0,
            text.len(),
        )]);
    }
    p.i += 1;
    let open = p.i;
    let mut parts = vec![Part::new("preamble", "(preamble)", "text", 0, 0)];
    let mut cursor = p.trail(open, false);
    parts[0].end = cursor;
    let mut members = 0usize;
    loop {
        p.ws().ok()?;
        if p.peek() == Some(b'}') {
            if members > 0 && !jsonc {
                return None;
            }
            break;
        }
        if p.peek() != Some(b'"') {
            return None;
        }
        let key = p.string().ok()?;
        p.ws().ok()?;
        p.expect(b':', "").ok()?;
        p.ws().ok()?;
        let kind = p.value(1).ok()?;
        let value_end = p.i;
        p.ws().ok()?;
        let comma = p.peek() == Some(b',');
        if comma {
            p.i += 1;
        }
        let start = cursor;
        cursor = p.trail(value_end, true).max(start);
        parts.push(Part::new("key", &key, kind, start, cursor));
        members += 1;
        p.i = p.i.max(cursor);
        if !comma {
            p.ws().ok()?;
            if p.peek() != Some(b'}') {
                return None;
            }
            break;
        }
    }
    if members == 0 {
        let mut q = Parser::new(text, jsonc);
        q.ws().ok()?;
        q.value(0).ok()?;
        q.ws().ok()?;
        if q.i != q.s.len() {
            return None;
        }
        return Some(vec![Part::new(
            "document",
            "(document)",
            "object",
            0,
            text.len(),
        )]);
    }
    p.i += 1;
    p.ws().ok()?;
    if p.i != p.s.len() {
        return None;
    }
    parts.push(Part::new(
        "epilogue",
        "(epilogue)",
        "text",
        cursor,
        text.len(),
    ));
    crate::part::dedupe_names(&mut parts);
    Some(parts)
}

/// Every syntax error (the first one stops parsing) and every duplicate object key of `text`.
pub fn check(text: &str, jsonc: bool) -> Vec<Issue> {
    let mut p = Parser::new(text, jsonc);
    let res = p.ws().and_then(|()| {
        if p.peek().is_none() {
            return Err(Issue::new(p.i, "empty JSON document", "write one JSON value (usually an object `{}`)"));
        }
        p.value(0)?;
        p.ws()?;
        if p.i == p.s.len() {
            Ok(())
        } else {
            Err(Issue::new(
                p.i,
                "unexpected content after the top-level JSON value",
                "a JSON document holds exactly one value: remove the extra text or wrap the values in an array",
            ))
        }
    });
    let mut out = p.dups;
    if let Err(e) = res {
        out.push(e);
    }
    out.sort_by_key(|i| i.offset);
    out
}

/// Comma-normalised member bodies: a separating comma is inserted after the value of every
/// member that is followed by another member, and (strict JSON only) a trailing comma is removed
/// from the last member. Bodies that are not one `"key": value` member are returned unchanged.
pub fn fix_commas(bodies: &[&str], jsonc: bool) -> Vec<String> {
    let shapes: Vec<Option<(usize, Option<usize>)>> =
        bodies.iter().map(|b| member_shape(b)).collect();
    let last_member = shapes.iter().rposition(Option::is_some);
    bodies
        .iter()
        .zip(&shapes)
        .enumerate()
        .map(|(i, (body, shape))| {
            let Some((value_end, comma)) = *shape else {
                return (*body).to_string();
            };
            let is_last = Some(i) == last_member;
            match comma {
                None if !is_last => format!("{},{}", &body[..value_end], &body[value_end..]),
                Some(c) if is_last && !jsonc => format!("{}{}", &body[..c], &body[c + 1..]),
                _ => (*body).to_string(),
            }
        })
        .collect()
}

/// `(value_end, comma_offset)` when `body` is exactly one object member (comments allowed).
fn member_shape(body: &str) -> Option<(usize, Option<usize>)> {
    let mut p = Parser::new(body, true);
    p.ws().ok()?;
    if p.peek() != Some(b'"') {
        return None;
    }
    p.string().ok()?;
    p.ws().ok()?;
    p.expect(b':', "").ok()?;
    p.ws().ok()?;
    p.value(1).ok()?;
    let value_end = p.i;
    p.ws().ok()?;
    let comma = if p.peek() == Some(b',') {
        let at = p.i;
        p.i += 1;
        p.ws().ok()?;
        Some(at)
    } else {
        None
    };
    if p.i != p.s.len() {
        return None;
    }
    Some((value_end, comma))
}

/// Strict recursive-descent JSON(C) parser over bytes (positions are byte offsets).
#[derive(Debug)]
struct Parser<'a> {
    src: &'a str,
    s: &'a [u8],
    i: usize,
    jsonc: bool,
    dups: Vec<Issue>,
}

impl<'a> Parser<'a> {
    /// Maximum nesting depth of arrays / objects (deeper input is rejected, never recursed into).
    const MAX_DEPTH: usize = 256;

    fn new(src: &'a str, jsonc: bool) -> Self {
        let mut p = Self {
            src,
            s: src.as_bytes(),
            i: 0,
            jsonc,
            dups: Vec::new(),
        };
        if src.starts_with('\u{feff}') {
            p.i = 3;
        }
        p
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn expect(&mut self, b: u8, what: &str) -> Result<(), Issue> {
        if self.peek() == Some(b) {
            self.i += 1;
            return Ok(());
        }
        let found = self.found();
        Err(Issue::new(
            self.i,
            format!("expected `{}`{what}, found {found}", char::from(b)),
            "fix the JSON syntax at this position",
        ))
    }

    fn found(&self) -> String {
        match self.src.get(self.i..).and_then(|r| r.chars().next()) {
            None => "end of file".to_string(),
            Some(c) => format!("`{}`", c.escape_debug()),
        }
    }

    /// Skip whitespace and (JSONC) comments.
    fn ws(&mut self) -> Result<(), Issue> {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\n' | b'\r' => self.i += 1,
                b'/' => {
                    if !self.jsonc {
                        return Err(Issue::new(
                            self.i,
                            "comments are not allowed in strict JSON",
                            "remove the comment, or rename the file to `.jsonc`",
                        ));
                    }
                    match self.s.get(self.i + 1) {
                        Some(b'/') => {
                            while self.peek().is_some_and(|c| c != b'\n') {
                                self.i += 1;
                            }
                        }
                        Some(b'*') => {
                            let open = self.i;
                            let rest = &self.src[self.i + 2..];
                            let Some(close) = rest.find("*/") else {
                                return Err(Issue::new(
                                    open,
                                    "unterminated `/* */` comment",
                                    "close the comment with `*/`",
                                ));
                            };
                            self.i += 2 + close + 2;
                        }
                        _ => {
                            return Err(Issue::new(
                                self.i,
                                "stray `/` (not a comment)",
                                "comments are `// ...` or `/* ... */`",
                            ));
                        }
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// End of a member that ends at `value_end`: spaces, an optional comma, spaces, same-line
    /// comments and the line break. Stops before anything else (e.g. the next member of a
    /// minified object) or a block comment that spans lines.
    fn trail(&self, value_end: usize, allow_comma: bool) -> usize {
        let mut i = value_end;
        let mut comma = !allow_comma;
        loop {
            match self.s.get(i) {
                Some(b' ' | b'\t' | b'\r') => i += 1,
                Some(b',') if !comma => {
                    comma = true;
                    i += 1;
                }
                Some(b'\n') => return i + 1,
                Some(b'/') if self.jsonc && self.s.get(i + 1) == Some(&b'/') => {
                    while self.s.get(i).is_some_and(|c| *c != b'\n') {
                        i += 1;
                    }
                }
                Some(b'/') if self.jsonc && self.s.get(i + 1) == Some(&b'*') => {
                    let rest = &self.src[i + 2..];
                    match rest.find("*/") {
                        Some(close) if !rest[..close].contains('\n') => i += 2 + close + 2,
                        _ => return i,
                    }
                }
                _ => return i,
            }
        }
    }

    /// Parse one value; returns its kind.
    fn value(&mut self, depth: usize) -> Result<&'static str, Issue> {
        if depth > Self::MAX_DEPTH {
            return Err(Issue::new(
                self.i,
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the document",
            ));
        }
        match self.peek() {
            Some(b'{') => self.object(depth).map(|()| "object"),
            Some(b'[') => self.array(depth).map(|()| "array"),
            Some(b'"') => self.string().map(|_| "string"),
            Some(b'-' | b'0'..=b'9') => self.number().map(|()| "number"),
            Some(b't') => self.literal("true").map(|()| "bool"),
            Some(b'f') => self.literal("false").map(|()| "bool"),
            Some(b'n') => self.literal("null").map(|()| "null"),
            _ => Err(Issue::new(
                self.i,
                format!("expected a JSON value, found {}", self.found()),
                "values are objects, arrays, \"strings\", numbers, true, false or null",
            )),
        }
    }

    fn object(&mut self, depth: usize) -> Result<(), Issue> {
        let open = self.i;
        self.i += 1;
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        self.ws()?;
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            if self.peek().is_none() {
                return Err(Issue::new(
                    open,
                    "unclosed object `{`",
                    "close the object with `}`",
                ));
            }
            if self.peek() != Some(b'"') {
                return Err(Issue::new(
                    self.i,
                    format!("expected a \"quoted\" object key, found {}", self.found()),
                    "object keys are double-quoted strings",
                ));
            }
            let at = self.i;
            let key = self.string()?;
            if let Some(first) = seen.get(&key) {
                self.dups.push(Issue::duplicate(
                    at,
                    *first,
                    format!(
                        "duplicate object key `{key}` (first defined on line {})",
                        crate::part::line_of(self.src, *first)
                    ),
                    "remove or rename one of the two members",
                ));
            } else {
                seen.insert(key, at);
            }
            self.ws()?;
            self.expect(b':', " after the object key")?;
            self.ws()?;
            self.value(depth + 1)?;
            self.ws()?;
            match self.peek() {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.ws()?;
                    if self.peek() == Some(b'}') {
                        if self.jsonc {
                            self.i += 1;
                            return Ok(());
                        }
                        return Err(Issue::new(
                            comma,
                            "trailing comma before `}` (not allowed in strict JSON)",
                            "remove the comma",
                        ));
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                None => {
                    return Err(Issue::new(
                        open,
                        "unclosed object `{`",
                        "close the object with `}`",
                    ));
                }
                _ => {
                    return Err(Issue::new(
                        self.i,
                        format!(
                            "expected `,` or `}}` after an object member, found {}",
                            self.found()
                        ),
                        "separate members with commas",
                    ));
                }
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<(), Issue> {
        let open = self.i;
        self.i += 1;
        self.ws()?;
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            if self.peek().is_none() {
                return Err(Issue::new(
                    open,
                    "unclosed array `[`",
                    "close the array with `]`",
                ));
            }
            self.value(depth + 1)?;
            self.ws()?;
            match self.peek() {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.ws()?;
                    if self.peek() == Some(b']') {
                        if self.jsonc {
                            self.i += 1;
                            return Ok(());
                        }
                        return Err(Issue::new(
                            comma,
                            "trailing comma before `]` (not allowed in strict JSON)",
                            "remove the comma",
                        ));
                    }
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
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
                        format!(
                            "expected `,` or `]` after an array element, found {}",
                            self.found()
                        ),
                        "separate elements with commas",
                    ));
                }
            }
        }
    }

    /// Parse a string literal and return its decoded value.
    fn string(&mut self) -> Result<String, Issue> {
        let open = self.i;
        self.i += 1;
        let mut out = String::new();
        let mut run = self.i;
        loop {
            match self.peek() {
                None | Some(b'\n') => {
                    return Err(Issue::new(
                        open,
                        "unterminated string",
                        "close the string with `\"`",
                    ));
                }
                Some(b'"') => {
                    out.push_str(&self.src[run..self.i]);
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    out.push_str(&self.src[run..self.i]);
                    let esc = self.i;
                    self.i += 1;
                    match self.peek() {
                        Some(b'"') => out.push('"'),
                        Some(b'\\') => out.push('\\'),
                        Some(b'/') => out.push('/'),
                        Some(b'b') => out.push('\u{8}'),
                        Some(b'f') => out.push('\u{c}'),
                        Some(b'n') => out.push('\n'),
                        Some(b'r') => out.push('\r'),
                        Some(b't') => out.push('\t'),
                        Some(b'u') => {
                            self.i += 1;
                            let hi = self.hex4(esc)?;
                            let c = if (0xD800..0xDC00).contains(&hi) {
                                if self.s.get(self.i) != Some(&b'\\')
                                    || self.s.get(self.i + 1) != Some(&b'u')
                                {
                                    return Err(Issue::new(
                                        esc,
                                        "unpaired UTF-16 high surrogate escape",
                                        "follow it with a `\\uDC00`-`\\uDFFF` low surrogate",
                                    ));
                                }
                                self.i += 2;
                                let lo = self.hex4(esc)?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(Issue::new(
                                        esc,
                                        "invalid UTF-16 surrogate pair escape",
                                        "use a valid low surrogate",
                                    ));
                                }
                                char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
                            } else {
                                char::from_u32(hi)
                            };
                            let Some(c) = c else {
                                return Err(Issue::new(
                                    esc,
                                    "unpaired UTF-16 low surrogate escape",
                                    "remove the lone surrogate",
                                ));
                            };
                            out.push(c);
                            run = self.i;
                            continue;
                        }
                        _ => {
                            return Err(Issue::new(
                                esc,
                                format!("invalid escape `\\{}`", self.found().trim_matches('`')),
                                "valid escapes are \\\" \\\\ \\/ \\b \\f \\n \\r \\t \\uXXXX",
                            ));
                        }
                    }
                    self.i += 1;
                    run = self.i;
                }
                Some(b) if b < 0x20 => {
                    return Err(Issue::new(
                        self.i,
                        "unescaped control character in string",
                        "escape it (e.g. `\\t`)",
                    ));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    fn hex4(&mut self, esc: usize) -> Result<u32, Issue> {
        let digits = self
            .src
            .get(self.i..self.i + 4)
            .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some(v) = digits.and_then(|d| u32::from_str_radix(d, 16).ok()) else {
            return Err(Issue::new(
                esc,
                "`\\u` escape needs exactly 4 hex digits",
                "write `\\u00e9`-style escapes",
            ));
        };
        self.i += 4;
        Ok(v)
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<(), Issue> {
        let start = self.i;
        let bad = |at: usize, why: &str| {
            Issue::new(
                at,
                format!("invalid number: {why}"),
                "JSON numbers look like `-12`, `0.5` or `1e9`",
            )
        };
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.i += 1;
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(bad(start, "leading zeros are not allowed"));
                }
            }
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(bad(start, "expected a digit")),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return Err(bad(start, "expected digits after `.`"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(bad(start, "expected digits in the exponent"));
            }
        }
        if self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'.')
        {
            return Err(bad(start, "unexpected character after the number"));
        }
        Ok(())
    }

    fn literal(&mut self, word: &str) -> Result<(), Issue> {
        let ok = self.src.get(self.i..self.i + word.len()) == Some(word)
            && !self
                .s
                .get(self.i + word.len())
                .is_some_and(u8::is_ascii_alphanumeric);
        if ok {
            self.i += word.len();
            Ok(())
        } else {
            Err(Issue::new(
                self.i,
                format!("expected a JSON value, found {}", self.found()),
                "literals are lower-case `true`, `false` and `null`; strings need double quotes",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{check, fix_commas, partition};

    fn bodies(text: &str, jsonc: bool) -> Vec<(String, String, &'static str)> {
        partition(text, jsonc)
            .unwrap()
            .into_iter()
            .map(|p| (p.name, text[p.start..p.end].to_string(), p.value))
            .collect()
    }

    fn assert_fixed_point(text: &str, jsonc: bool) {
        let parts = partition(text, jsonc).unwrap();
        let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
        assert_eq!(joined, text);
        let raw: Vec<&str> = parts.iter().map(|p| &text[p.start..p.end]).collect();
        assert_eq!(
            fix_commas(&raw, jsonc).concat(),
            text,
            "fix_commas is the identity on valid input"
        );
    }

    #[test]
    fn partitions_top_level_members_losslessly() {
        let text = "{\n  \"name\": \"sace\",\n  \"scripts\": {\n    \"a\": \"b\"\n  },\n  \"n\": [1, 2.5e3, -0, true, null]\n}\n";
        let b = bodies(text, false);
        assert_eq!(b.len(), 5);
        assert_eq!(b[0], ("(preamble)".into(), "{\n".into(), "text"));
        assert_eq!(
            b[1],
            ("name".into(), "  \"name\": \"sace\",\n".into(), "string")
        );
        assert_eq!(b[2].0, "scripts");
        assert_eq!(b[2].2, "object");
        assert_eq!(
            b[3],
            (
                "n".into(),
                "  \"n\": [1, 2.5e3, -0, true, null]\n".into(),
                "array"
            )
        );
        assert_eq!(b[4], ("(epilogue)".into(), "}\n".into(), "text"));
        assert_fixed_point(text, false);
        assert!(check(text, false).is_empty());
    }

    #[test]
    fn jsonc_comments_and_trailing_commas() {
        let text = "// tsconfig\n{\n  // compiler\n  \"compilerOptions\": { \"strict\": true, }, // inline\n  /* block */ \"include\": [\"src\",],\n}\n";
        assert!(check(text, true).is_empty(), "{:?}", check(text, true));
        let b = bodies(text, true);
        assert_eq!(b[0].1, "// tsconfig\n{\n");
        assert_eq!(
            b[1].1,
            "  // compiler\n  \"compilerOptions\": { \"strict\": true, }, // inline\n"
        );
        assert_eq!(b[2].1, "  /* block */ \"include\": [\"src\",],\n");
        assert_fixed_point(text, true);
        let strict = check(text, false);
        assert!(
            strict[0].message.contains("comments are not allowed"),
            "{strict:?}"
        );
    }

    #[test]
    fn minified_and_scalar_documents() {
        let text = "{\"a\":1,\"b\":{\"c\":[]}}";
        let b = bodies(text, false);
        let names: Vec<&str> = b.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(names, ["(preamble)", "a", "b", "(epilogue)"]);
        assert_eq!(b[1].1, "\"a\":1,");
        assert_fixed_point(text, false);
        for doc in ["[1, 2]\n", "\"x\"", "42", "{}\n", "  null  "] {
            let p = partition(doc, false).unwrap();
            assert_eq!(p.len(), 1, "{doc}");
            assert_eq!(p[0].kind, "document");
        }
    }

    #[test]
    fn duplicate_keys_at_every_level() {
        let text = "{\n  \"a\": 1,\n  \"b\": {\"x\": 1, \"x\": 2},\n  \"a\": 3\n}\n";
        let issues = check(text, false);
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].message.contains("duplicate object key `x`"));
        assert!(
            issues[1]
                .message
                .contains("duplicate object key `a` (first defined on line 2)")
        );
        assert_eq!(crate::part::line_of(text, issues[1].offset), 4);
        assert_eq!(
            issues[1].related.map(|r| crate::part::line_of(text, r)),
            Some(2)
        );
        let names: Vec<String> = bodies(text, false).into_iter().map(|b| b.0).collect();
        assert_eq!(names, ["(preamble)", "a", "b", "a#2", "(epilogue)"]);
        // Escaped and literal spellings of one key are the same key.
        assert_eq!(check("{\"\\u0061\": 1, \"a\": 2}", false).len(), 1);
    }

    #[test]
    fn hostile_syntax_is_rejected_with_positions() {
        let cases: [(&str, &str, u32); 14] = [
            ("{\"a\": 1,}", "trailing comma", 1),
            ("{\"a\": 1\n\"b\": 2}", "expected `,` or `}`", 2),
            ("{\"a\": \"x}", "unterminated string", 1),
            ("{\"a\": [1, 2}", "expected `,` or `]`", 1),
            ("{\n\"a\": {\n", "unclosed object", 2),
            ("{\"a\": 01}", "leading zeros", 1),
            ("{\"a\": 'x'}", "expected a JSON value", 1),
            ("{a: 1}", "quoted", 1),
            ("{\"a\": True}", "expected a JSON value", 1),
            ("{\"a\": \"\\q\"}", "invalid escape", 1),
            ("{\"a\": \"\\ud800\"}", "surrogate", 1),
            ("{} {}", "unexpected content", 1),
            ("", "empty JSON document", 1),
            ("{\"a\": 1 /* x", "comments are not allowed", 1),
        ];
        for (text, needle, line) in cases {
            let issues = check(text, false);
            assert!(
                issues.iter().any(|i| i.message.contains(needle)),
                "{text:?}: {issues:?}"
            );
            assert_eq!(
                crate::part::line_of(text, issues[0].offset),
                line,
                "{text:?}"
            );
            assert!(
                partition(text, false).is_none_or(|p| p.len() == 1),
                "{text:?}"
            );
        }
        assert!(
            check("{\"a\": 1 /* x", true)[0]
                .message
                .contains("unterminated `/* */`")
        );
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(check(&deep, false)[0].message.contains("nesting deeper"));
    }

    #[test]
    fn commas_are_normalised_after_delete_and_append() {
        let text = "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}\n";
        let p = partition(text, false).unwrap();
        let raw: Vec<&str> = p.iter().map(|x| &text[x.start..x.end]).collect();
        // Delete the last member: `b` loses its (now trailing) comma.
        let del_last = fix_commas(&[raw[0], raw[1], raw[2], raw[4]], false).concat();
        assert_eq!(del_last, "{\n  \"a\": 1,\n  \"b\": 2\n}\n");
        assert!(check(&del_last, false).is_empty());
        // Delete a middle member.
        let del_mid = fix_commas(&[raw[0], raw[1], raw[3], raw[4]], false).concat();
        assert_eq!(del_mid, "{\n  \"a\": 1,\n  \"c\": 3\n}\n");
        assert!(check(&del_mid, false).is_empty());
        // Append after the last member: the old last member gains a comma.
        let add = fix_commas(
            &[raw[0], raw[1], raw[2], raw[3], "  \"d\": [4]\n", raw[4]],
            false,
        )
        .concat();
        assert_eq!(
            add,
            "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3,\n  \"d\": [4]\n}\n"
        );
        assert!(check(&add, false).is_empty());
        assert_fixed_point(&add, false);
        // JSONC: comments stay put and a (legal) trailing comma is kept.
        let jtext = "{\n  \"a\": 1, // one\n  \"b\": 2 /* two */\n}\n";
        let jp = partition(jtext, true).unwrap();
        let jraw: Vec<&str> = jp.iter().map(|x| &jtext[x.start..x.end]).collect();
        assert_eq!(jraw[1], "  \"a\": 1, // one\n");
        let jdel = fix_commas(&[jraw[0], jraw[1], jraw[3]], true).concat();
        assert_eq!(jdel, "{\n  \"a\": 1, // one\n}\n");
        assert!(check(&jdel, true).is_empty());
        let jadd = fix_commas(&[jraw[0], jraw[1], jraw[2], "  \"c\": 3\n", jraw[3]], true).concat();
        assert_eq!(
            jadd,
            "{\n  \"a\": 1, // one\n  \"b\": 2, /* two */\n  \"c\": 3\n}\n"
        );
        assert!(check(&jadd, true).is_empty());
    }
}
