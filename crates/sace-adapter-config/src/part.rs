//! Format-neutral building blocks: [`Part`] (one symbol's byte range), [`Issue`] (one
//! validation finding) and the line helpers every line-oriented format shares.

/// One contiguous byte range of a config file that becomes one symbol. The parts of a file
/// cover it exactly, in order, so concatenating their bodies reproduces the file byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Structural kind: `preamble`, `epilogue`, `document`, `key`, `table`, `array_table`,
    /// `stage`, `target`, `function`, `script`, `section`, `separator`.
    pub kind: &'static str,
    /// Display name, derivable from the body alone (`[dependencies]`, `name`, `build`).
    pub name: String,
    /// Scope of the name: `config`, a parent key (`jobs`) or a later YAML document (`doc2`).
    pub namespace: String,
    /// Full key path used in the contract (`jobs.build`, `dependencies`).
    pub path: String,
    /// Value kind used in the contract (`object`, `array`, `string`, `number`, `bool`, `null`,
    /// `table`, `stage`, `target`, `function`, `section`, `text`).
    pub value: &'static str,
    /// First byte of the part.
    pub start: usize,
    /// One past the last byte of the part.
    pub end: usize,
}

impl Part {
    /// A part in the default `config` namespace whose contract path is its name.
    pub fn new(
        kind: &'static str,
        name: &str,
        value: &'static str,
        start: usize,
        end: usize,
    ) -> Self {
        Self {
            kind,
            name: name.to_string(),
            namespace: DEFAULT_NAMESPACE.to_string(),
            path: name.to_string(),
            value,
            start,
            end,
        }
    }
}

/// Namespace of every top-level symbol of the first (or only) document of a file.
pub const DEFAULT_NAMESPACE: &str = "config";

/// One validation finding at a byte offset of the checked text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Byte offset of the defect.
    pub offset: usize,
    /// Byte offset of a related location (the first definition of a duplicate key).
    pub related: Option<usize>,
    pub message: String,
    pub suggestion: String,
}

impl Issue {
    pub fn new(offset: usize, message: impl Into<String>, suggestion: impl Into<String>) -> Self {
        Self {
            offset,
            related: None,
            message: message.into(),
            suggestion: suggestion.into(),
        }
    }

    /// A duplicate definition at `offset` whose first definition is at `first`.
    pub fn duplicate(offset: usize, first: usize, message: String, suggestion: &str) -> Self {
        Self {
            offset,
            related: Some(first),
            message,
            suggestion: suggestion.to_string(),
        }
    }
}

/// 1-based line of byte `offset` in `text` (offsets past the end land on the last line).
pub fn line_of(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    let line = text.as_bytes()[..end].split(|b| *b == b'\n').count();
    u32::try_from(line).unwrap_or(u32::MAX)
}

/// `(start, end)` byte range of every line of `text`; `end` includes the line's `\n`.
pub fn line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        out.push((start, start + line.len()));
        start += line.len();
    }
    out
}

/// Builds a lossless partition of a line-oriented file from "anchor" lines (the line a symbol is
/// declared on). Comment lines directly above an anchor (no blank line in between) move into
/// that symbol; blank lines stay with the symbol above. Bytes before the first symbol become a
/// `preamble` part.
#[derive(Debug)]
pub struct LineChunker<'a> {
    text: &'a str,
    lines: Vec<(usize, usize)>,
    anchors: Vec<(usize, Part)>,
}

impl<'a> LineChunker<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            lines: line_spans(text),
            anchors: Vec::new(),
        }
    }

    /// Text of line `idx` without its line break.
    pub fn line(&self, idx: usize) -> &'a str {
        self.lines.get(idx).map_or("", |&(s, e)| {
            self.text[s..e]
                .trim_end_matches('\n')
                .trim_end_matches('\r')
        })
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Byte offset where line `idx` starts (the text length past the last line).
    pub fn line_start(&self, idx: usize) -> usize {
        self.lines.get(idx).map_or(self.text.len(), |l| l.0)
    }

    /// Line index containing byte `offset`.
    pub fn line_at(&self, offset: usize) -> usize {
        self.lines.partition_point(|&(_, e)| e <= offset)
    }

    /// Register a symbol declared on line `idx`; `start`/`end` of `part` are filled in later.
    pub fn anchor(&mut self, idx: usize, part: Part) {
        self.anchors.push((idx, part));
    }

    /// The finished partition. `attach(index, line)` says whether the non-blank line `index`
    /// directly above an anchor is a comment that belongs to it.
    pub fn finish(self, attach: impl Fn(usize, &str) -> bool) -> Vec<Part> {
        let mut starts = Vec::with_capacity(self.anchors.len());
        let mut floor = 0;
        for (idx, _) in &self.anchors {
            let mut s = *idx;
            while s > floor {
                let above = self.line(s - 1);
                if above.trim().is_empty() || !attach(s - 1, above) {
                    break;
                }
                s -= 1;
            }
            starts.push(s);
            floor = idx + 1;
        }
        let mut out = Vec::with_capacity(self.anchors.len() + 1);
        let first = starts
            .first()
            .map_or(self.text.len(), |s| self.line_start(*s));
        if first > 0 {
            out.push(Part::new("preamble", "(preamble)", "text", 0, first));
        }
        let count = self.anchors.len();
        for (k, (_, mut part)) in self.anchors.into_iter().enumerate() {
            part.start = self.lines.get(starts[k]).map_or(self.text.len(), |l| l.0);
            part.end = if k + 1 < count {
                self.lines
                    .get(starts[k + 1])
                    .map_or(self.text.len(), |l| l.0)
            } else {
                self.text.len()
            };
            out.push(part);
        }
        out
    }
}

/// Append `#2`, `#3`, ... to repeated `(namespace, name)` pairs so display names are unique.
pub fn dedupe_names(parts: &mut [Part]) {
    let mut seen: std::collections::BTreeMap<(String, String), usize> =
        std::collections::BTreeMap::new();
    for p in parts.iter_mut() {
        let n = seen
            .entry((p.namespace.clone(), p.name.clone()))
            .or_insert(0);
        *n += 1;
        if *n > 1 {
            p.name = format!("{}#{n}", p.name);
        }
    }
}

/// `name` without a `#<n>` dedupe suffix.
pub fn base_name(name: &str) -> &str {
    match name.rsplit_once('#') {
        Some((base, n))
            if !base.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => name,
    }
}

/// Lower-case ASCII slug (`[a-z0-9_]`, runs of other bytes collapse to one `_`) for ids.
pub fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut gap = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !out.is_empty() {
                out.push('_');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}
