//! GitHub-compatible heading anchors (`github-slugger`) and SACE id slugs.

use std::collections::BTreeMap;

/// Plain text of an ATX heading title as GitHub renders it before slugging: link / image syntax
/// reduced to its label, code-span backticks, emphasis markers and inline HTML tags removed.
pub(crate) fn heading_plain_text(title: &str) -> String {
    let chars: Vec<char> = title.chars().collect();
    let mut out = String::with_capacity(title.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if i + 1 < chars.len() => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '`' | '*' => i += 1,
            '!' if chars.get(i + 1) == Some(&'[') => i += 1,
            '[' => {
                // `[label](dest)` -> `label`; a bare `[x]` keeps its text.
                if let Some(close) = find_close(&chars, i) {
                    let label: String = chars[i + 1..close].iter().collect();
                    out.push_str(&heading_plain_text(&label));
                    i = close + 1;
                    if chars.get(i) == Some(&'(')
                        && let Some(end) = chars[i..].iter().position(|c| *c == ')')
                    {
                        i += end + 1;
                    }
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            '<' => {
                // Inline HTML tag: drop `<...>` entirely when it closes on this line.
                if let Some(end) = chars[i..].iter().position(|c| *c == '>') {
                    let inner = &chars[i + 1..i + end];
                    let looks_like_tag = inner
                        .first()
                        .is_some_and(|f| f.is_ascii_alphabetic() || *f == '/' || *f == '!');
                    if looks_like_tag {
                        i += end + 1;
                        continue;
                    }
                }
                out.push(c);
                i += 1;
            }
            '_' => {
                // `_emphasis_` delimiters vanish when rendered; intraword `snake_case` stays.
                let prev_word = i > 0 && chars[i - 1].is_alphanumeric();
                let next_word = chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
                if prev_word && next_word {
                    out.push('_');
                }
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn find_close(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, c) in chars.iter().enumerate().skip(open) {
        match c {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// `github-slugger`'s `slug()` without the occurrence counter: lowercase, drop every character
/// that is not a letter, number, `_`, `-` or space, then map each space to `-`.
pub fn github_slug(title: &str) -> String {
    heading_plain_text(title)
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// GitHub's per-document anchor de-duplication: `foo`, `foo-1`, `foo-2`, ... (exactly
/// `github-slugger`'s occurrence table, so a generated `foo-1` also blocks a literal `Foo 1`).
#[derive(Debug, Default)]
pub(crate) struct AnchorDeduper {
    occurrences: BTreeMap<String, usize>,
}

impl AnchorDeduper {
    pub(crate) fn anchor(&mut self, title: &str) -> String {
        let original = github_slug(title);
        let mut result = original.clone();
        while self.occurrences.contains_key(&result) {
            let n = self.occurrences.entry(original.clone()).or_insert(0);
            *n += 1;
            result = format!("{original}-{n}");
        }
        self.occurrences.insert(result.clone(), 0);
        result
    }
}

/// SACE id slug (the Rust / PHP importers' `sanitize`): ASCII alphanumerics and `_` kept, every
/// other run mapped to one `_`, outer `_` trimmed; `x` when nothing is left.
pub(crate) fn id_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_us = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "x".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Levenshtein distance (for "did you mean" suggestions on small anchor sets).
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = Vec::with_capacity(b.len() + 1);
        cur.push(i + 1);
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_slugs_match_github() {
        assert_eq!(github_slug("Three-Layer Design"), "three-layer-design");
        assert_eq!(github_slug("What's new?"), "whats-new");
        assert_eq!(
            github_slug("The `CommitEngine` API"),
            "the-commitengine-api"
        );
        assert_eq!(github_slug("[Link](x.md) & more"), "link--more");
        assert_eq!(github_slug("snake_case **bold**"), "snake_case-bold");
        assert_eq!(github_slug("_emph_ title"), "emph-title");
        assert_eq!(github_slug("Ünïcödé Straße"), "ünïcödé-straße");
        assert_eq!(github_slug("1. Install"), "1-install");
    }

    #[test]
    fn dedupes_like_github_slugger() {
        let mut d = AnchorDeduper::default();
        assert_eq!(d.anchor("Foo"), "foo");
        assert_eq!(d.anchor("Foo"), "foo-1");
        assert_eq!(d.anchor("foo"), "foo-2");
        assert_eq!(d.anchor("Foo 1"), "foo-1-1");
    }

    #[test]
    fn id_slugs_are_sanitized() {
        assert_eq!(id_slug("docs/ARCHITECTURE.md"), "docs_ARCHITECTURE_md");
        assert_eq!(id_slug("three-layer-design"), "three_layer_design");
        assert_eq!(id_slug("---"), "x");
        assert_eq!(edit_distance("old-heading", "new-heading"), 3);
    }
}
