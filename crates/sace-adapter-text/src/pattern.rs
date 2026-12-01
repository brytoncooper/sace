//! File-selection patterns of the text adapter: `.ext` suffixes, exact file names and globs.

use std::fmt;

/// One opt-in file-selection pattern (see [`Pattern::parse`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pattern {
    /// `.ext`: case-insensitive file-name suffix (`.txt`, `.gotmpl`, `.tar.tmpl`). Stored
    /// lowercase with its leading dot.
    Extension(String),
    /// Exact, case-sensitive file name in any directory (`flow.txt`, `LICENSE`).
    FileName(String),
    /// Glob with `*` (any run of non-`/` bytes), `?` (one non-`/` byte) and `**` (anything,
    /// `/` included; `**/` also matches zero directories). Matched against the whole relative
    /// path when it contains `/` (`templates/*.txt`, `**/ci/*.pipeline`), else against the file
    /// name (`*.tmpl`, `flow-?.txt`).
    Glob(String),
}

impl Pattern {
    /// Parse one pattern spec. A spec holding `*`, `?` or `/` is a [`Pattern::Glob`], one that
    /// starts with `.` an [`Pattern::Extension`], anything else a [`Pattern::FileName`]. Leading
    /// `./` is dropped; absolute paths, `..` segments, backslashes and NUL are rejected.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let s = spec.trim();
        let s = s.strip_prefix("./").unwrap_or(s);
        if s.is_empty() {
            return Err("empty pattern".into());
        }
        if s.contains(['\0', '\\']) {
            return Err(format!(
                "pattern `{}` holds a NUL or backslash (use `/`)",
                s.escape_default()
            ));
        }
        if s.starts_with('/') || s.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "pattern `{s}` must be relative to the repository root (no leading `/` or `..`)"
            ));
        }
        if s.contains(['*', '?', '/']) {
            if s.ends_with('/') {
                return Err(format!(
                    "pattern `{s}` names a directory; use `{s}**` to select every file under it"
                ));
            }
            return Ok(Self::Glob(s.to_string()));
        }
        if s.len() > 1 && s.starts_with('.') {
            return Ok(Self::Extension(s.to_ascii_lowercase()));
        }
        if s == "." {
            return Err("pattern `.` selects nothing".into());
        }
        Ok(Self::FileName(s.to_string()))
    }

    /// Whether repo-relative, `/`-separated `rel` is selected by this pattern.
    pub fn matches(&self, rel: &str) -> bool {
        let rel = rel.strip_prefix("./").unwrap_or(rel);
        let name = rel.rsplit('/').next().unwrap_or(rel);
        match self {
            Self::Extension(ext) => {
                name.len() >= ext.len()
                    && name
                        .get(name.len() - ext.len()..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            }
            Self::FileName(file) => name == file,
            Self::Glob(glob) if glob == "**" => !rel.is_empty(),
            Self::Glob(glob) if glob.contains('/') => glob_match(glob, rel),
            Self::Glob(glob) => glob_match(glob, name),
        }
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Extension(s) | Self::FileName(s) | Self::Glob(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Byte(u8),
    /// `?`
    One,
    /// `*`
    Star,
    /// `**` (not followed by `/` at a segment start)
    Globstar,
    /// `**/` at a segment start: empty, or anything ending in `/`.
    GlobstarSlash,
}

fn tokenize(pattern: &str) -> Vec<Tok> {
    let b = pattern.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'*' if b.get(i + 1) == Some(&b'*') => {
                let at_segment_start = i == 0 || b[i - 1] == b'/';
                if at_segment_start && b.get(i + 2) == Some(&b'/') {
                    // `**/` ends at its slash: a `*` after it is the next segment's own token
                    // (`**/*.ps1`), never part of the globstar.
                    out.push(Tok::GlobstarSlash);
                    i += 3;
                } else {
                    out.push(Tok::Globstar);
                    i += 2;
                    // `***` and longer collapse into one globstar.
                    while b.get(i) == Some(&b'*') {
                        i += 1;
                    }
                }
            }
            b'*' => {
                out.push(Tok::Star);
                i += 1;
            }
            b'?' => {
                out.push(Tok::One);
                i += 1;
            }
            c => {
                out.push(Tok::Byte(c));
                i += 1;
            }
        }
    }
    out
}

/// Byte-level glob match of `path` against `pattern` (`*`, `?`, `**`, `**/`; everything else
/// literal). Dynamic programming: `O(pattern × path)` time, `O(path)` memory, no backtracking
/// blow-up on hostile patterns.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let toks = tokenize(pattern);
    let s = path.as_bytes();
    let n = s.len();
    // `next[j]`: tokens[i + 1..] match s[j..]; `cur[j]`: tokens[i..] match s[j..].
    let mut next = vec![false; n + 1];
    next[n] = true;
    let mut cur = vec![false; n + 1];
    for tok in toks.iter().rev() {
        let mut tail = false; // GlobstarSlash: some `/` at k >= j with next[k + 1]
        for j in (0..=n).rev() {
            let c = s.get(j).copied();
            cur[j] = match *tok {
                Tok::Byte(b) => c == Some(b) && next[j + 1],
                Tok::One => c.is_some_and(|c| c != b'/') && next[j + 1],
                Tok::Star => next[j] || (c.is_some_and(|c| c != b'/') && cur[j + 1]),
                Tok::Globstar => next[j] || (c.is_some() && cur[j + 1]),
                Tok::GlobstarSlash => {
                    if c == Some(b'/') && next[j + 1] {
                        tail = true;
                    }
                    next[j] || tail
                }
            };
        }
        std::mem::swap(&mut next, &mut cur);
    }
    next[0]
}
