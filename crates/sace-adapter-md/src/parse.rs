//! Lossless partition of a Markdown file into `frontmatter` / `preamble` / `section` slices.
//!
//! The concatenation of every [`Part`]'s byte range is EXACTLY the input (no byte is dropped,
//! duplicated or reformatted), so projection is byte-for-byte identical to the imported file.

/// What a [`Part`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartKind {
    Frontmatter,
    Preamble,
    Section,
}

impl PartKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Frontmatter => "frontmatter",
            Self::Preamble => "preamble",
            Self::Section => "section",
        }
    }

    pub(crate) fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "frontmatter" => Some(Self::Frontmatter),
            "preamble" => Some(Self::Preamble),
            "section" => Some(Self::Section),
            _ => None,
        }
    }
}

/// One contiguous slice `[start, end)` of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Part {
    pub(crate) kind: PartKind,
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// ATX level (1..=6) of a section; 0 otherwise.
    pub(crate) level: u8,
    /// Heading title of a section (closing `#`s and whitespace stripped); empty otherwise.
    pub(crate) title: String,
}

/// Result of [`partition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Partition {
    pub(crate) parts: Vec<Part>,
    /// The file opens with a `---` line that is never closed (`---` / `...`).
    pub(crate) unclosed_frontmatter: bool,
}

/// An open fenced code block (`CommonMark`: a backtick or tilde fence of length >= 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fence {
    ch: u8,
    len: usize,
}

/// Lines of `text` including their terminators, with byte offsets.
pub(crate) fn lines_with_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    text.split_inclusive('\n').map(move |line| {
        let start = offset;
        offset += line.len();
        (start, line)
    })
}

/// `line` without its `\n` / `\r\n` terminator.
pub(crate) fn strip_eol(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn indent_of(line: &str) -> Option<(usize, &str)> {
    let spaces = line.bytes().take_while(|b| *b == b' ').count();
    (spaces <= 3).then(|| (spaces, &line[spaces..]))
}

/// An opening code fence on `line` (outside any fence).
pub(crate) fn fence_open(line: &str) -> Option<Fence> {
    let (_, rest) = indent_of(strip_eol(line))?;
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|b| *b == ch).count();
    if len < 3 {
        return None;
    }
    // A backtick fence's info string may not contain backticks (else it is inline code).
    if ch == b'`' && rest[len..].contains('`') {
        return None;
    }
    Some(Fence { ch, len })
}

/// Whether `line` closes `fence`.
pub(crate) fn fence_closes(line: &str, fence: Fence) -> bool {
    let Some((_, rest)) = indent_of(strip_eol(line)) else {
        return false;
    };
    let len = rest.bytes().take_while(|b| *b == fence.ch).count();
    len >= fence.len && rest[len..].trim().is_empty()
}

/// Tracks fenced code blocks line by line.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FenceTracker {
    open: Option<Fence>,
}

impl FenceTracker {
    /// Feed one line; returns `true` when the line is fence content or a fence delimiter
    /// (i.e. NOT ordinary Markdown text).
    pub(crate) fn step(&mut self, line: &str) -> bool {
        if let Some(f) = self.open {
            if fence_closes(line, f) {
                self.open = None;
            }
            return true;
        }
        if let Some(f) = fence_open(line) {
            self.open = Some(f);
            return true;
        }
        false
    }

    pub(crate) fn is_open(self) -> bool {
        self.open.is_some()
    }
}

/// ATX heading on `line`: `^ {0,3}(#{1,6})[ \t]+(.+)` with the optional closing `#` sequence
/// stripped. Returns `(level, title)`; `None` for an empty title.
pub(crate) fn atx_heading(line: &str) -> Option<(u8, String)> {
    let (_, rest) = indent_of(strip_eol(line))?;
    let hashes = rest.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut title = after.trim_matches([' ', '\t']);
    // Closing sequence: trailing `#`s preceded by a space / tab (or the whole title).
    let without = title.trim_end_matches('#');
    if without.len() != title.len() && (without.is_empty() || without.ends_with([' ', '\t'])) {
        title = without.trim_end_matches([' ', '\t']);
    }
    if title.is_empty() {
        return None;
    }
    u8::try_from(hashes).ok().map(|l| (l, title.to_string()))
}

fn is_delim(line: &str, delims: &[&str]) -> bool {
    let core = strip_eol(line).trim_end_matches([' ', '\t']);
    delims.contains(&core)
}

/// Byte length of the frontmatter block at the start of `text` (opening `---` line through the
/// closing `---` / `...` line), or `Err(())` when it opens but never closes, `Ok(None)` when
/// the file has no frontmatter.
fn frontmatter_len(text: &str) -> Result<Option<usize>, ()> {
    let mut lines = lines_with_offsets(text);
    let Some((_, first)) = lines.next() else {
        return Ok(None);
    };
    if !(first == "---\n" || first == "---\r\n") {
        return Ok(None);
    }
    for (start, line) in lines {
        if is_delim(line, &["---", "..."]) {
            return Ok(Some(start + line.len()));
        }
    }
    Err(())
}

/// Partition `text` losslessly (see the module docs).
pub(crate) fn partition(text: &str) -> Partition {
    let mut parts = Vec::new();
    let mut pos = 0;
    let mut unclosed_frontmatter = false;
    match frontmatter_len(text) {
        Ok(Some(len)) => {
            // Trailing blank lines belong to the frontmatter (up to the next prose / heading).
            let mut end = len;
            for (start, line) in lines_with_offsets(&text[len..]) {
                if line.trim().is_empty() {
                    end = len + start + line.len();
                } else {
                    break;
                }
            }
            parts.push(Part {
                kind: PartKind::Frontmatter,
                start: 0,
                end,
                level: 0,
                title: String::new(),
            });
            pos = end;
        }
        Ok(None) => {}
        Err(()) => unclosed_frontmatter = true,
    }

    let mut fences = FenceTracker::default();
    let mut current: Option<Part> = None;
    for (start, line) in lines_with_offsets(&text[pos..]) {
        let start = pos + start;
        if fences.step(line) {
            continue;
        }
        if let Some((level, title)) = atx_heading(line) {
            match current.take() {
                Some(mut prev) => {
                    prev.end = start;
                    parts.push(prev);
                }
                None if start > pos => parts.push(Part {
                    kind: PartKind::Preamble,
                    start: pos,
                    end: start,
                    level: 0,
                    title: String::new(),
                }),
                None => {}
            }
            current = Some(Part {
                kind: PartKind::Section,
                start,
                end: text.len(),
                level,
                title,
            });
        }
    }
    match current {
        Some(mut last) => {
            last.end = text.len();
            parts.push(last);
        }
        None if text.len() > pos => parts.push(Part {
            kind: PartKind::Preamble,
            start: pos,
            end: text.len(),
            level: 0,
            title: String::new(),
        }),
        None => {}
    }
    Partition {
        parts,
        unclosed_frontmatter,
    }
}

/// 1-based line number of byte `offset` within `text`.
pub(crate) fn line_of(text: &str, offset: usize) -> u32 {
    let upto = text.get(..offset).unwrap_or(text);
    u32::try_from(upto.bytes().filter(|b| *b == b'\n').count() + 1).unwrap_or(u32::MAX)
}

/// First non-empty prose paragraph of `body` (after its heading line for a section), cleaned of
/// Markdown syntax and capped at `cap` characters, for BM25 search.
pub(crate) fn first_paragraph(body: &str, skip_heading: bool, cap: usize) -> String {
    let mut fences = FenceTracker::default();
    let mut para: Vec<&str> = Vec::new();
    let mut in_comment = false;
    for (i, line) in body.split_inclusive('\n').enumerate() {
        if i == 0 && skip_heading {
            continue;
        }
        if fences.step(line) {
            if !para.is_empty() {
                break;
            }
            continue;
        }
        let t = strip_eol(line).trim();
        if in_comment {
            if t.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if t.starts_with("<!--") {
            in_comment = !t.contains("-->");
            continue;
        }
        if t.is_empty() || atx_heading(line).is_some() {
            if para.is_empty() {
                continue;
            }
            break;
        }
        if is_table_rule(t) || t.starts_with('|') || t.starts_with('<') {
            if para.is_empty() {
                continue;
            }
            break;
        }
        para.push(t);
    }
    let joined = para.join(" ");
    let cleaned = clean_inline(&joined);
    cap_chars(&cleaned, cap)
}

fn is_table_rule(t: &str) -> bool {
    !t.is_empty()
        && t.chars()
            .all(|c| matches!(c, '-' | ':' | '|' | ' ' | '=' | '*' | '_'))
}

/// Strip inline Markdown syntax: list / quote markers, emphasis, code backticks, link targets.
pub(crate) fn clean_inline(s: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for raw in s.split_whitespace() {
        words.push(raw.to_string());
    }
    let mut text = words.join(" ");
    for marker in ["> ", "- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(marker) {
            text = rest.to_string();
        }
    }
    let plain = crate::slug::heading_plain_text(&text);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `s` truncated to at most `cap` characters (on a char boundary, with `…`).
pub(crate) fn cap_chars(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let mut out: String = s.chars().take(cap.saturating_sub(1)).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(PartKind, &str)> {
        partition(text)
            .parts
            .iter()
            .map(|p| (p.kind, &text[p.start..p.end]))
            .collect()
    }

    fn assert_lossless(text: &str) {
        let p = partition(text);
        let joined: String = p.parts.iter().map(|x| &text[x.start..x.end]).collect();
        assert_eq!(joined, text);
        let mut pos = 0;
        for part in &p.parts {
            assert_eq!(part.start, pos, "contiguous");
            assert!(part.end > part.start, "non-empty part");
            pos = part.end;
        }
    }

    #[test]
    fn headings_and_fences() {
        let text = "intro\n\n# Title\n\nbody\n````sh\n# not a heading\n```\n## still code? no\n````\n## Real ##\n~~~~\n# x\n~~~\n# y\n~~~~\n";
        assert_lossless(text);
        let k = kinds(text);
        assert_eq!(k.len(), 3, "{k:?}");
        assert_eq!(k[0], (PartKind::Preamble, "intro\n\n"));
        assert_eq!(k[1].0, PartKind::Section);
        assert!(k[1].1.contains("# not a heading") && k[1].1.contains("## still code? no"));
        let p = partition(text);
        assert_eq!((p.parts[2].level, p.parts[2].title.as_str()), (2, "Real"));
    }

    #[test]
    fn frontmatter_variants() {
        let text = "---\ndescription: x\nglobs: \"*.rs\"\n---\n\n\n# H\nbody";
        assert_lossless(text);
        let k = kinds(text);
        assert_eq!(k[0].0, PartKind::Frontmatter);
        assert_eq!(k[0].1, "---\ndescription: x\nglobs: \"*.rs\"\n---\n\n\n");
        let crlf = "---\r\nalwaysApply: true\r\n---\r\nRule text\r\n";
        assert_lossless(crlf);
        assert_eq!(kinds(crlf)[1], (PartKind::Preamble, "Rule text\r\n"));
        let unclosed = partition("---\nfoo: bar\n# H\n");
        assert!(unclosed.unclosed_frontmatter);
        assert_eq!(unclosed.parts[0].kind, PartKind::Preamble);
        assert!(!partition("--- \nx\n").unclosed_frontmatter);
    }

    #[test]
    fn edge_files() {
        for text in [
            "",
            "\n",
            "   \n\n",
            "no headings at all",
            "#not a heading\n",
            "# only\n",
        ] {
            assert_lossless(text);
        }
        assert!(partition("").parts.is_empty());
        assert_eq!(kinds("   \n").len(), 1);
        assert_eq!(atx_heading("####### seven"), None);
        assert_eq!(atx_heading("    # indented code"), None);
        assert_eq!(atx_heading("   ### ok ###  \n"), Some((3, "ok".into())));
        assert_eq!(atx_heading("# C# rocks#"), Some((1, "C# rocks#".into())));
        assert_eq!(atx_heading("# ##"), None);
    }

    #[test]
    fn paragraphs_are_cleaned() {
        let body = "## Install\n\n```sh\ncargo build\n```\n\n- Run **`cargo test`** see [docs](./d.md).\nnext line\n\nother\n";
        assert_eq!(
            first_paragraph(body, true, 240),
            "Run cargo test see docs. next line"
        );
        assert_eq!(cap_chars("abcdef", 4), "abc…");
    }
}
