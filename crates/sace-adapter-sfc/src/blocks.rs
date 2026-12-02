use std::ops::{Range, RangeInclusive};

use sace_adapter_html::Dialect;
use sace_adapter_html::lexer::{Attr, Kind, Lexed};

/// File dialect and SACE routing language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SfcDialect {
    Vue,
    Svelte,
    Astro,
}

impl SfcDialect {
    pub fn from_path(path: &str) -> Option<Self> {
        Self::from_language(path.rsplit_once('.')?.1)
    }

    pub fn from_language(language: &str) -> Option<Self> {
        match language {
            "vue" => Some(Self::Vue),
            "svelte" => Some(Self::Svelte),
            "astro" => Some(Self::Astro),
            _ => None,
        }
    }

    pub fn language(self) -> &'static str {
        match self {
            Self::Vue => "vue",
            Self::Svelte => "svelte",
            Self::Astro => "astro",
        }
    }
}

/// A top-level region of the original component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Script,
    ScriptSetup,
    ScriptModule,
    Frontmatter,
    Template,
    Style,
    Custom,
    Trivia,
}

/// Half-open byte spans and inclusive 1-based lines in the original source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SfcBlock {
    pub kind: BlockKind,
    pub range: Range<usize>,
    pub content: Range<usize>,
    pub lines: RangeInclusive<u32>,
    pub attributes: Vec<Attr>,
    pub tag: Option<String>,
}

struct BlockScanner<'a> {
    source: &'a str,
    dialect: SfcDialect,
    line_starts: Vec<usize>,
    blocks: Vec<SfcBlock>,
    elements: Vec<String>,
    svelte_blocks: Vec<&'a str>,
    vue_template_seen: bool,
}

/// Return a contiguous, lossless partition, or a structural diagnostic.
pub fn scan_blocks(path: &str, source: &str) -> Result<Vec<SfcBlock>, String> {
    let dialect = SfcDialect::from_path(path).ok_or_else(|| format!("unsupported SFC: {path}"))?;
    BlockScanner::new(source, dialect).scan()
}

impl<'a> BlockScanner<'a> {
    fn new(source: &'a str, dialect: SfcDialect) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        Self {
            source,
            dialect,
            line_starts,
            blocks: Vec::new(),
            elements: Vec::new(),
            svelte_blocks: Vec::new(),
            vue_template_seen: false,
        }
    }

    fn line(&self, offset: usize) -> u32 {
        u32::try_from(self.line_starts.partition_point(|line| *line <= offset)).unwrap_or(u32::MAX)
    }

    fn error(&self, at: usize, message: &str) -> String {
        format!("line {}: {message}", self.line(at))
    }

    fn push(
        &mut self,
        kind: BlockKind,
        range: Range<usize>,
        content: Range<usize>,
        attributes: Vec<Attr>,
        tag: Option<String>,
    ) {
        self.push_gap(range.start);
        let lines = self.line(range.start)..=self.line(range.end.saturating_sub(1));
        self.blocks.push(SfcBlock {
            kind,
            range,
            content,
            lines,
            attributes,
            tag,
        });
    }

    fn push_gap(&mut self, end: usize) {
        let start = self.blocks.last().map_or(0, |block| block.range.end);
        if start == end {
            return;
        }
        let range = start..end;
        let kind = if self.dialect == SfcDialect::Vue
            || self.source[range.clone()]
                .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
                .is_empty()
        {
            BlockKind::Trivia
        } else {
            BlockKind::Template
        };
        self.blocks.push(SfcBlock {
            kind,
            content: range.clone(),
            range,
            lines: self.line(start)..=self.line(end.saturating_sub(1)),
            attributes: Vec::new(),
            tag: None,
        });
    }

    fn frontmatter(&mut self) -> Result<usize, String> {
        if self.dialect != SfcDialect::Astro {
            return Ok(0);
        }
        let trimmed = self
            .source
            .trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
        let start = self.source.len() - trimmed.len();
        let Some(first) = trimmed.split_inclusive('\n').next() else {
            return Ok(0);
        };
        if first.trim_end() != "---" {
            return Ok(0);
        }
        let content_start = start + first.len();
        let mut close = content_start;
        for line in self.source[content_start..].split_inclusive('\n') {
            if line.trim_end() == "---" {
                let end = close + 3;
                self.push(
                    BlockKind::Frontmatter,
                    start..end,
                    content_start..close,
                    Vec::new(),
                    None,
                );
                return Ok(end);
            }
            close += line.len();
        }
        Err(self.error(start, "unterminated Astro frontmatter"))
    }

    fn scan(mut self) -> Result<Vec<SfcBlock>, String> {
        let mut at = self.frontmatter()?;
        let source = self.source;
        while at < source.len() {
            let rest = &source[at..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                let end = comment
                    .find("-->")
                    .ok_or_else(|| self.error(at, "unclosed comment"))?;
                at += 4 + end + 3;
            } else if rest.starts_with('{')
                && (self.dialect != SfcDialect::Vue || rest.starts_with("{{"))
            {
                let end = brace_end(source.as_bytes(), at)
                    .ok_or_else(|| self.error(at, "unclosed template expression"))?;
                self.track_svelte_block(at, end)?;
                at = end;
            } else if rest.starts_with('<')
                && let Some(tag) = scan_tag(source, at)
            {
                at = self.read_tag(tag)?;
            } else {
                at += rest.chars().next().map_or(0, char::len_utf8);
            }
        }
        if let Some(name) = self.svelte_blocks.last() {
            return Err(self.error(at, &format!("unclosed Svelte block `{name}`")));
        }
        self.push_gap(at);
        Ok(self.blocks)
    }

    fn track_svelte_block(&mut self, start: usize, end: usize) -> Result<(), String> {
        if self.dialect != SfcDialect::Svelte {
            return Ok(());
        }
        let expression = &self.source[start + 1..end - 1];
        let name = expression
            .get(1..)
            .and_then(|text| text.split_whitespace().next());
        match (expression.as_bytes().first(), name) {
            (Some(b'#'), Some(name)) => self.svelte_blocks.push(name),
            (Some(b'/'), Some(name)) if self.svelte_blocks.pop() != Some(name) => {
                return Err(self.error(start, &format!("unexpected Svelte closing block `{name}`")));
            }
            _ => {}
        }
        Ok(())
    }

    fn read_tag(&mut self, tag: Tag<'a>) -> Result<usize, String> {
        if tag.closing {
            if let Some(open) = self
                .elements
                .iter()
                .rposition(|name| name.eq_ignore_ascii_case(tag.name))
            {
                self.elements.truncate(open);
            }
            return Ok(tag.end);
        }
        let top_level = self.elements.is_empty();
        let lower_name = tag.name.to_ascii_lowercase();
        let raw = matches!(lower_name.as_str(), "script" | "style");
        if top_level && (raw || self.dialect == SfcDialect::Vue) {
            return self.read_block(tag, &lower_name);
        }
        if !tag.self_closing && raw {
            return raw_close(self.source, tag.end, tag.name)
                .map(|close| close.end)
                .ok_or_else(|| self.error(tag.start, &format!("unclosed <{}>", tag.name)));
        }
        if !tag.self_closing && !is_void(tag.name) {
            self.elements.push(tag.name.to_owned());
        }
        Ok(tag.end)
    }

    fn read_block(&mut self, tag: Tag<'a>, name: &str) -> Result<usize, String> {
        let lexed = Lexed::new(&self.source[tag.start..tag.end], Dialect::Html);
        let attributes = lexed
            .tokens
            .into_iter()
            .find_map(|token| match token.kind {
                Kind::StartTag { attrs, .. } => Some(attrs),
                _ => None,
            })
            .unwrap_or_default();
        let kind = match name {
            "script"
                if self.dialect == SfcDialect::Vue
                    && Lexed::attr(&attributes, "setup").is_some() =>
            {
                BlockKind::ScriptSetup
            }
            "script"
                if self.dialect == SfcDialect::Svelte
                    && (Lexed::attr(&attributes, "module").is_some()
                        || Lexed::static_attr(&attributes, "context") == Some("module")) =>
            {
                BlockKind::ScriptModule
            }
            "script" => BlockKind::Script,
            "style" => BlockKind::Style,
            "template" => BlockKind::Template,
            _ => BlockKind::Custom,
        };
        if kind == BlockKind::Template && std::mem::replace(&mut self.vue_template_seen, true) {
            return Err(self.error(tag.start, "duplicate Vue <template>"));
        }
        let (content_end, end) = if tag.self_closing || is_void(name) {
            (tag.end, tag.end)
        } else {
            let close = if kind == BlockKind::Template
                && Lexed::static_attr(&attributes, "lang")
                    .is_none_or(|lang| lang.eq_ignore_ascii_case("html"))
            {
                vue_template_close(self.source, tag.end)
            } else {
                raw_close(self.source, tag.end, name)
            }
            .ok_or_else(|| self.error(tag.start, &format!("unclosed <{name}>")))?;
            (close.start, close.end)
        };
        self.push(
            kind,
            tag.start..end,
            tag.end..content_end,
            attributes,
            Some(tag.name.to_owned()),
        );
        Ok(end)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Tag<'a> {
    pub name: &'a str,
    pub start: usize,
    pub end: usize,
    pub closing: bool,
    pub self_closing: bool,
}

pub(crate) fn scan_tag(source: &str, start: usize) -> Option<Tag<'_>> {
    let bytes = source.as_bytes();
    let closing = bytes.get(start + 1) == Some(&b'/');
    let name_start = start + if closing { 2 } else { 1 };
    let name_len = bytes
        .get(name_start..)?
        .iter()
        .take_while(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_' | b'.')
        })
        .count();
    if name_len == 0 || !bytes.get(name_start)?.is_ascii_alphabetic() {
        return None;
    }
    let name = &source[name_start..name_start + name_len];
    let mut at = name_start + name_len;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'>' => {
                let self_closing = source[name_start + name_len..at].trim_end().ends_with('/');
                return Some(Tag {
                    name,
                    start,
                    end: at + 1,
                    closing,
                    self_closing,
                });
            }
            b'\'' | b'"' => at = quoted_end(bytes, at, *byte, false)?,
            b'{' => at = brace_end(bytes, at)?,
            b'<' => return None,
            _ => at += 1,
        }
    }
    None
}

pub(crate) fn quoted_end(bytes: &[u8], start: usize, quote: u8, escape: bool) -> Option<usize> {
    let mut at = start + 1;
    while let Some(byte) = bytes.get(at) {
        if *byte == quote {
            return Some(at + 1);
        }
        at += if escape && *byte == b'\\' { 2 } else { 1 };
    }
    None
}

pub(crate) fn brace_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0_usize;
    let mut at = start;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            b'\'' | b'"' | b'`' => {
                at = quoted_end(bytes, at, *byte, true)?;
                continue;
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                let end = bytes
                    .get(at + 2..)?
                    .windows(2)
                    .position(|pair| pair == b"*/")?;
                at += end + 4;
                continue;
            }
            b'/' if bytes.get(at + 1) == Some(&b'/') => {
                at += bytes.get(at..)?.iter().position(|byte| *byte == b'\n')?;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    None
}

pub(crate) fn raw_close<'a>(source: &'a str, from: usize, name: &str) -> Option<Tag<'a>> {
    source
        .get(from..)?
        .match_indices("</")
        .find_map(|(offset, _)| {
            let start = from + offset;
            let rest = source.as_bytes().get(start + 2..)?;
            if !rest
                .get(..name.len())?
                .eq_ignore_ascii_case(name.as_bytes())
                || !rest
                    .get(name.len())
                    .is_some_and(|byte| *byte == b'>' || byte.is_ascii_whitespace())
            {
                return None;
            }
            scan_tag(source, start)
        })
}

fn vue_template_close(source: &str, from: usize) -> Option<Tag<'_>> {
    let mut depth = 1_usize;
    let mut cursor = from;
    while let Some(offset) = source.get(cursor..)?.find(['<', '{']) {
        let start = cursor + offset;
        let rest = &source[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            cursor = start + 4 + comment.find("-->")? + 3;
        } else if rest.starts_with("{{") {
            cursor = brace_end(source.as_bytes(), start)?;
        } else if let Some(tag) = scan_tag(source, start) {
            cursor = tag.end;
            if tag.name.eq_ignore_ascii_case("template") && !tag.self_closing {
                if tag.closing {
                    depth -= 1;
                    if depth == 0 {
                        return Some(tag);
                    }
                } else {
                    depth += 1;
                }
            } else if !tag.closing
                && !tag.self_closing
                && matches!(
                    tag.name.to_ascii_lowercase().as_str(),
                    "script" | "style" | "textarea" | "title"
                )
            {
                cursor = raw_close(source, cursor, tag.name)?.end;
            }
        } else {
            cursor = start + 1;
        }
    }
    None
}

fn is_void(name: &str) -> bool {
    // An uppercase tag can refer to an imported component, including `<Link>`.
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
