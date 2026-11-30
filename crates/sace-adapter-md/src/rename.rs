//! `rename_symbol` support: heading titles (definition), `#old-anchor` link fragments and
//! backtick code mentions (callers). Fenced code blocks are never rewritten.

use crate::parse::{self, FenceTracker};
use crate::slug::github_slug;

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace whole-word occurrences of `old` in `s` (word = identifier chars).
fn replace_word(s: &str, old: &str, new: &str) -> (String, usize) {
    if old.is_empty() {
        return (s.to_string(), 0);
    }
    let mut out = String::with_capacity(s.len());
    let mut n = 0;
    let mut rest = s;
    let mut prev: Option<char> = None;
    while let Some(i) = rest.find(old) {
        let before = rest[..i].chars().next_back().or(prev);
        let after = rest[i + old.len()..].chars().next();
        out.push_str(&rest[..i]);
        if before.is_some_and(is_ident_char) || after.is_some_and(is_ident_char) {
            out.push_str(old);
        } else {
            out.push_str(new);
            n += 1;
        }
        prev = old.chars().next_back();
        rest = &rest[i + old.len()..];
    }
    out.push_str(rest);
    (out, n)
}

/// Replace `#old_anchor` fragments ending at a link / word boundary.
fn replace_anchor(line: &str, old: &str, new: &str) -> (String, usize) {
    let needle = format!("#{old}");
    let mut out = String::with_capacity(line.len());
    let mut n = 0;
    let mut rest = line;
    while let Some(i) = rest.find(&needle) {
        let after = rest[i + needle.len()..].chars().next();
        out.push_str(&rest[..i]);
        if after.is_none_or(|c| !(is_ident_char(c) || c == '-')) {
            out.push('#');
            out.push_str(new);
            n += 1;
        } else {
            out.push_str(&needle);
        }
        rest = &rest[i + needle.len()..];
    }
    out.push_str(rest);
    (out, n)
}

/// Rewrite identifiers inside the code spans of `line` only.
fn replace_in_code_spans(line: &str, old: &str, new: &str) -> (String, usize) {
    let mut out = String::with_capacity(line.len());
    let mut n = 0;
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        let run = rest[open..].bytes().take_while(|b| *b == b'`').count();
        let fence = &rest[open..open + run];
        let after_open = &rest[open + run..];
        // The closing run must be exactly as long as the opening one.
        let mut search = 0;
        let mut close = None;
        while let Some(k) = after_open[search..].find(fence) {
            let at = search + k;
            let len = after_open[at..].bytes().take_while(|b| *b == b'`').count();
            if len == run {
                close = Some(at);
                break;
            }
            search = at + len;
        }
        let Some(close) = close else {
            break;
        };
        out.push_str(&rest[..open + run]);
        let (inner, k) = replace_word(&after_open[..close], old, new);
        out.push_str(&inner);
        n += k;
        out.push_str(fence);
        rest = &after_open[close + run..];
    }
    out.push_str(rest);
    (out, n)
}

/// See the module docs. Returns `(new_body, occurrences_rewritten)`.
pub(crate) fn rename_in_markdown(
    body: &str,
    old: &str,
    new: &str,
    is_definition: bool,
) -> (String, usize) {
    let old_slug = github_slug(old);
    let new_slug = github_slug(new);
    let ident_like = !old.is_empty() && old.chars().all(is_ident_char);
    let mut out = String::with_capacity(body.len());
    let mut total = 0;
    let mut fences = FenceTracker::default();
    for (i, line) in body.split_inclusive('\n').enumerate() {
        if fences.step(line) {
            out.push_str(line);
            continue;
        }
        let mut cur = line.to_string();
        if i == 0
            && is_definition
            && let Some((_, title)) = parse::atx_heading(line)
            && let Some(pos) = title.find(old)
        {
            let renamed = format!("{}{new}{}", &title[..pos], &title[pos + old.len()..]);
            if let Some(at) = cur.find(&title) {
                cur = format!("{}{renamed}{}", &cur[..at], &cur[at + title.len()..]);
                total += 1;
            }
        }
        if !old_slug.is_empty() && old_slug != new_slug && !new_slug.is_empty() {
            let (next, k) = replace_anchor(&cur, &old_slug, &new_slug);
            cur = next;
            total += k;
        }
        if ident_like {
            let (next, k) = replace_in_code_spans(&cur, old, new);
            cur = next;
            total += k;
        }
        out.push_str(&cur);
    }
    (out, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_heading_anchors_and_mentions() {
        let def = "## Old Heading\n\nSee [self](#old-heading).\n";
        let (b, n) = rename_in_markdown(def, "Old Heading", "New Heading", true);
        assert_eq!(b, "## New Heading\n\nSee [self](#new-heading).\n");
        assert_eq!(n, 2);
        let caller =
            "Read [x](./a.md#old-heading) and [y](#old-heading-2).\n```\n#old-heading\n```\n";
        let (b, n) = rename_in_markdown(caller, "Old Heading", "New Heading", false);
        assert_eq!(
            b,
            "Read [x](./a.md#new-heading) and [y](#old-heading-2).\n```\n#old-heading\n```\n"
        );
        assert_eq!(n, 1);
        let code = "Use `CommitEngine::commit` not `CommitEngineX` or CommitEngine.\n";
        let (b, n) = rename_in_markdown(code, "CommitEngine", "Engine", false);
        assert_eq!(
            b,
            "Use `Engine::commit` not `CommitEngineX` or CommitEngine.\n"
        );
        assert_eq!(n, 1);
    }
}
