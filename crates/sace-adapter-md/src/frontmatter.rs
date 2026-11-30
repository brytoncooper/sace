//! Minimal, panic-free YAML frontmatter reader (top-level `key: value` maps, scalar / list
//! values) plus the Cursor rule (`.mdc`) field checks: `description`, `globs`, `alwaysApply`.

use crate::parse::strip_eol;

/// A top-level frontmatter value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum YamlValue {
    /// `key:` with nothing after it (and no list items below).
    Empty,
    /// A scalar, with surrounding quotes removed.
    Scalar { text: String, quoted: bool },
    /// `[a, b]` or a block `- a` list.
    List(Vec<String>),
    /// An indented block that is not a plain list (nested map, multi-line scalar).
    Block,
}

/// One top-level field; `line` is 1-based within the frontmatter symbol (the opening `---` is 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    pub(crate) key: String,
    pub(crate) value: YamlValue,
    pub(crate) line: u32,
}

/// Parsed frontmatter: fields plus syntax errors `(line, message)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FrontMatter {
    pub(crate) fields: Vec<Field>,
    pub(crate) errors: Vec<(u32, String)>,
}

impl FrontMatter {
    pub(crate) fn get(&self, key: &str) -> Option<&YamlValue> {
        self.fields.iter().find(|f| f.key == key).map(|f| &f.value)
    }
}

fn unquote(raw: &str) -> Result<(String, bool), String> {
    let t = raw.trim();
    for q in ['"', '\''] {
        if let Some(rest) = t.strip_prefix(q) {
            return rest
                .strip_suffix(q)
                .map(|inner| (inner.to_string(), true))
                .ok_or_else(|| format!("unterminated {q}-quoted string"));
        }
    }
    // Drop a trailing ` # comment` from a plain scalar.
    let plain = t.find(" #").map_or(t, |i| t[..i].trim_end());
    Ok((plain.to_string(), false))
}

fn parse_flow_list(raw: &str) -> Result<Vec<String>, String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .ok_or_else(|| "unterminated flow list `[...]`".to_string())?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| unquote(item).map(|(s, _)| s))
        .collect()
}

/// Parse the frontmatter symbol `body` (`---` ... `---` plus trailing blank lines).
pub(crate) fn parse(body: &str) -> FrontMatter {
    let mut fm = FrontMatter::default();
    let lines: Vec<&str> = body.split_inclusive('\n').map(strip_eol).collect();
    // Content lines are 2..closing (1-based); the closing delimiter is the first `---`/`...`.
    let close = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| matches!(l.trim_end(), "---" | "..."))
        .map_or(lines.len(), |(i, _)| i);
    let mut i = 1;
    while i < close {
        let line = lines[i];
        let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            fm.errors.push((
                line_no,
                "indented line without a parent `key:` (expected top-level `key: value`)".into(),
            ));
            i += 1;
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            fm.errors
                .push((line_no, format!("expected `key: value`, found `{trimmed}`")));
            i += 1;
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            fm.errors
                .push((line_no, format!("invalid frontmatter key `{key}`")));
            i += 1;
            continue;
        }
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            fm.errors.push((
                line_no,
                format!("missing space after `{key}:` (YAML needs `key: value`)"),
            ));
            i += 1;
            continue;
        }
        if fm.fields.iter().any(|f| f.key == key) {
            fm.errors
                .push((line_no, format!("duplicate frontmatter key `{key}`")));
        }
        let rest_t = rest.trim();
        let value = if rest_t.is_empty() || rest_t.starts_with('#') {
            // Block value: indented list items / nested lines below.
            let mut items = Vec::new();
            let mut plain_list = true;
            let mut any = false;
            while i + 1 < close
                && (lines[i + 1].starts_with([' ', '\t']) || lines[i + 1].trim().is_empty())
            {
                i += 1;
                let t = lines[i].trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                any = true;
                if let Some(item) = t.strip_prefix("- ").or_else(|| (t == "-").then_some("")) {
                    match unquote(item) {
                        Ok((s, _)) => items.push(s),
                        Err(e) => fm
                            .errors
                            .push((u32::try_from(i + 1).unwrap_or(u32::MAX), e)),
                    }
                } else {
                    plain_list = false;
                }
            }
            match (any, plain_list) {
                (false, _) => YamlValue::Empty,
                (true, true) => YamlValue::List(items),
                (true, false) => YamlValue::Block,
            }
        } else if rest_t.starts_with('[') {
            match parse_flow_list(rest_t) {
                Ok(items) => YamlValue::List(items),
                Err(e) => {
                    fm.errors.push((line_no, e));
                    YamlValue::Empty
                }
            }
        } else if rest_t.starts_with('{') && !rest_t.ends_with('}') {
            fm.errors
                .push((line_no, "unterminated flow map `{...}`".into()));
            YamlValue::Empty
        } else {
            match unquote(rest_t) {
                Ok((text, quoted)) => YamlValue::Scalar { text, quoted },
                Err(e) => {
                    fm.errors.push((line_no, e));
                    YamlValue::Empty
                }
            }
        };
        fm.fields.push(Field {
            key: key.to_string(),
            value,
            line: line_no,
        });
        i += 1;
    }
    fm
}

/// Cursor rule field-type errors `(line, message, suggestion)` for a `.mdc` frontmatter.
pub(crate) fn cursor_rule_errors(fm: &FrontMatter) -> Vec<(u32, String, String)> {
    let mut out = Vec::new();
    for f in &fm.fields {
        match (f.key.as_str(), &f.value) {
            (
                "alwaysApply",
                YamlValue::Scalar {
                    text,
                    quoted: false,
                },
            ) if matches!(text.as_str(), "true" | "false" | "True" | "False") => {}
            ("alwaysApply", v) => out.push((
                f.line,
                format!(
                    "`alwaysApply` must be a boolean (`true` / `false`), found {}",
                    describe(v)
                ),
                "write `alwaysApply: true` or `alwaysApply: false`".to_string(),
            )),
            ("globs", YamlValue::Empty | YamlValue::Scalar { .. } | YamlValue::List(_))
            | ("description", YamlValue::Empty | YamlValue::Scalar { .. }) => {}
            ("globs", v) => out.push((
                f.line,
                format!(
                    "`globs` must be a string or a list of strings, found {}",
                    describe(v)
                ),
                "write `globs: \"src/**/*.rs\"` or a `- pattern` list".to_string(),
            )),
            ("description", v) => out.push((
                f.line,
                format!("`description` must be a string, found {}", describe(v)),
                "write `description: <one line saying when the rule applies>`".to_string(),
            )),
            _ => {}
        }
    }
    out
}

fn describe(v: &YamlValue) -> String {
    match v {
        YamlValue::Empty => "nothing".into(),
        YamlValue::Scalar { text, quoted: true } => format!("the quoted string \"{text}\""),
        YamlValue::Scalar { text, .. } => format!("`{text}`"),
        YamlValue::List(_) => "a list".into(),
        YamlValue::Block => "a nested block".into(),
    }
}

/// `globs` patterns (scalar: comma-separated, as Cursor accepts).
pub(crate) fn globs(fm: &FrontMatter) -> Vec<String> {
    match fm.get("globs") {
        Some(YamlValue::Scalar { text, .. }) => text
            .split(',')
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty())
            .collect(),
        Some(YamlValue::List(items)) => items.iter().filter(|g| !g.is_empty()).cloned().collect(),
        _ => Vec::new(),
    }
}

/// Scalar text of `key`, if any.
pub(crate) fn scalar<'a>(fm: &'a FrontMatter, key: &str) -> Option<&'a str> {
    match fm.get(key) {
        Some(YamlValue::Scalar { text, .. }) => Some(text.as_str()),
        _ => None,
    }
}

/// Minimal glob matcher (`*` within a segment, `**` across segments, `?` one char) used to
/// list which snapshot files a Cursor rule applies to. Patterns without `/` match the file
/// name at any depth (Cursor / gitignore behavior).
pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim().trim_start_matches("./");
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('/') {
        let name = path.rsplit('/').next().unwrap_or(path);
        return match_here(pattern.as_bytes(), name.as_bytes());
    }
    match_here(pattern.as_bytes(), path.as_bytes())
}

fn match_here(p: &[u8], s: &[u8]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(b'*') if p.get(1) == Some(&b'*') => {
            // `**/` matches zero or more whole segments; a bare `**` matches anything.
            let rest = if p.get(2) == Some(&b'/') {
                &p[3..]
            } else {
                &p[2..]
            };
            (0..=s.len()).any(|k| {
                (k == 0 || s[k - 1] == b'/' || p.get(2) != Some(&b'/')) && match_here(rest, &s[k..])
            })
        }
        Some(b'*') => (0..=s.len())
            .take_while(|k| *k == 0 || s[k - 1] != b'/')
            .any(|k| match_here(&p[1..], &s[k..])),
        Some(b'?') => !s.is_empty() && s[0] != b'/' && match_here(&p[1..], &s[1..]),
        Some(c) => s.first() == Some(c) && match_here(&p[1..], &s[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cursor_rules() {
        let fm = parse(
            "---\ndescription: \"Rust style\"\nglobs:\n  - \"crates/**/*.rs\"\n  - '*.toml'\nalwaysApply: false # c\n---\n\n",
        );
        assert!(fm.errors.is_empty(), "{:?}", fm.errors);
        assert_eq!(scalar(&fm, "description"), Some("Rust style"));
        assert_eq!(globs(&fm), ["crates/**/*.rs", "*.toml"]);
        assert!(cursor_rule_errors(&fm).is_empty());
        let fm = parse("---\nglobs: src/*.ts, docs/**\nalwaysApply: true\n---\n");
        assert_eq!(globs(&fm), ["src/*.ts", "docs/**"]);
    }

    #[test]
    fn rejects_bad_fields_at_exact_lines() {
        let fm = parse("---\ndescription: ok\nalwaysApply: maybe\nglobs:\n  nested: map\n---\n");
        let errs = cursor_rule_errors(&fm);
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert_eq!(errs[0].0, 3);
        assert!(errs[0].1.contains("boolean"));
        assert_eq!(errs[1].0, 4);
        let fm = parse("---\njust words\n  orphan\nkey:value\ndescription: \"open\n---\n");
        let lines: Vec<u32> = fm.errors.iter().map(|e| e.0).collect();
        assert_eq!(lines, [2, 3, 4, 5], "{:?}", fm.errors);
        let fm = parse("---\ndescription: [a, b]\nalwaysApply: \"true\"\n---\n");
        assert_eq!(cursor_rule_errors(&fm).len(), 2);
    }

    #[test]
    fn globs_match_paths() {
        assert!(glob_matches("crates/**/*.rs", "crates/a/src/lib.rs"));
        assert!(glob_matches("crates/**/*.rs", "crates/lib.rs"));
        assert!(!glob_matches("crates/*.rs", "crates/a/lib.rs"));
        assert!(glob_matches("*.php", "app/Http/Routes.php"));
        assert!(glob_matches("docs/**", "docs/a/b.md"));
        assert!(!glob_matches("src/?.ts", "src/ab.ts"));
    }
}
