//! Deterministic projection of a Python container back to source + a byte-exact `SymbolMap`.
//!
//! Child placement (methods inside their class) follows the shared structural scheme of
//! [`sace_host::cut_children`] / [`sace_host::place_children`]: a class symbol's body is the
//! class source with every extracted method's whole lines cut out (nothing left in their place),
//! and each method's `order_rank` records its slot relative to the class's own statements
//! (fields, docstring, nested classes). Projection re-parses the stored class body, places each
//! method back at its slot, and appends a method without a slot rank (created later) at the end of
//! the class suite after a blank line. A method always occupies whole lines: a line break is added
//! before / after it only when its slot is not already at a line boundary, which never happens
//! for an imported class, so `import(project(s))` is a fixed point and untouched files project
//! byte-for-byte.
//!
//! Top-level declarations are concatenated; a line break separates two imported ones only when
//! the projection does not already end a line AND the next declaration was not imported from the
//! line the projection currently ends on (semicolon-joined statements, a BOM-prefixed first line),
//! as recorded in its `source_line`.
//!
//! Authored code (issue #283) is laid out PEP 8 style instead: a declaration without a
//! `source_line` (created in SACE) has its trailing blank lines dropped and gets two blank lines
//! before and after a top-level `def` / `async def` / `class`, one after the module header, none
//! between consecutive simple statements; blank lines are only ever added, never taken from an
//! imported declaration. A header edited into several `external_imports` entries is rendered by
//! [`crate::header::Header`] (module docstring and `from __future__` first, then stdlib,
//! third-party and local imports), and an authored module docstring member is emitted ahead of
//! the imports. Whatever the edit, the file ends in at most one line break: deleting the last
//! declaration never leaves the previous one's separator blank lines at EOF (`git diff --check`).
//!
//! Migration: class bodies stored by adapter versions that embedded a per-method placeholder
//! statement must be re-imported (`sync_from_git`, or re-promotion with `repo add-adapter`): this
//! projector has no knowledge of the old placeholder text and would emit it verbatim.

use crate::extract::{line_of, parse, statement_start};
use crate::header::{Group, Header, content_end, is_docstring, repo_modules};
use ruff_python_ast::{Stmt, StmtClassDef};
use ruff_text_size::Ranged;
use sace_host::{MemberLayout, place_children, slot_separator};
use sace_model::{Container, ProjectedContainer, Snapshot, SymbolMapEntry, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn members<'a>(snapshot: &'a Snapshot, container: &Container) -> Vec<&'a SymbolVersion> {
    let mut seen = BTreeSet::new();
    let mut members: Vec<_> = container
        .members
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .filter_map(|id| snapshot.symbols.get(id))
        .filter(|symbol| symbol.alive && symbol.container_id == container.container_id)
        .collect();
    members.sort_by(|left, right| {
        (left.order_rank, &left.symbol_id).cmp(&(right.order_rank, &right.symbol_id))
    });
    members
}

/// End of a class statement's header (name, type parameters, bases): the member region of its
/// suite starts right after it.
pub(crate) fn class_header_end(class: &StmtClassDef) -> usize {
    let mut end = class.name.end();
    if let Some(params) = &class.type_params {
        end = end.max(params.end());
    }
    if let Some(arguments) = &class.arguments {
        end = end.max(arguments.end());
    }
    usize::from(end)
}

/// The member layout of a stored class body (its own statements; methods already cut out).
fn stored_layout(body: &str) -> MemberLayout {
    let whole = MemberLayout {
        region: 0..body.len(),
        own: Vec::new(),
    };
    let Some(parsed) = parse(body) else {
        return whole;
    };
    let Some(Stmt::ClassDef(class)) = parsed.syntax().body.first() else {
        return whole;
    };
    MemberLayout {
        region: class_header_end(class).min(body.len())..body.len(),
        own: class
            .body
            .iter()
            .map(|statement| statement_start(statement)..usize::from(statement.end()))
            .collect(),
    }
}

/// Where methods without a slot rank go: after the last non-blank line of the class suite.
fn suite_end(body: &str) -> usize {
    let content = body.trim_end().len();
    body.get(content..)
        .and_then(|rest| rest.find('\n'))
        .map_or(body.len(), |newline| content + newline + 1)
}

#[derive(Debug, Default)]
struct Projection {
    text: String,
    map: Vec<SymbolMapEntry>,
}

impl Projection {
    fn push(&mut self, text: &str, symbol_id: Option<&str>, line_offset: u32) {
        if text.is_empty() {
            return;
        }
        let start_byte = self.text.len();
        self.text.push_str(text);
        self.map.push(SymbolMapEntry {
            start_byte,
            end_byte: self.text.len(),
            symbol_id: symbol_id.map(ToOwned::to_owned),
            line_offset,
        });
    }

    fn ends_line(&self) -> bool {
        self.text.is_empty() || self.text.ends_with(['\n', '\r'])
    }

    /// Start a new line unless the projection already ends one.
    fn break_line(&mut self) {
        if !self.ends_line() {
            self.push("\n", None, 0);
        }
    }

    /// Separate the next top-level declaration (imported from `source_line`, if any).
    fn separate(&mut self, source_line: Option<u32>) {
        if source_line.is_some_and(|line| line == line_of(&self.text, self.text.len())) {
            return;
        }
        self.break_line();
    }

    /// The line break this projection uses (`\r\n` once it holds one).
    fn newline(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    /// Whole blank lines the projection currently ends with (0 unless it ends a line).
    fn trailing_blank_lines(&self) -> usize {
        let mut rest = self.text.as_str();
        let mut blank = 0;
        let strip_break = |text: &str| -> Option<usize> {
            if text.ends_with("\r\n") {
                Some(text.len() - 2)
            } else if text.ends_with(['\n', '\r']) {
                Some(text.len() - 1)
            } else {
                None
            }
        };
        let Some(end) = strip_break(rest) else {
            return 0;
        };
        rest = rest.get(..end).unwrap_or_default();
        loop {
            let line = rest.trim_end_matches([' ', '\t', '\x0c']);
            match strip_break(line) {
                Some(end) if !line.is_empty() => {
                    blank += 1;
                    rest = line.get(..end).unwrap_or_default();
                }
                _ => return blank,
            }
        }
    }

    /// End the current line and make sure at least `blank` whole blank lines follow.
    fn ensure_blank_lines(&mut self, blank: usize) {
        self.break_line();
        if self.text.is_empty() {
            return;
        }
        let missing = blank.saturating_sub(self.trailing_blank_lines());
        let newline = self.newline();
        self.push(&newline.repeat(missing), None, 0);
    }

    /// Drop whole blank lines at the end of the projection (keeping one final line break), so a
    /// deleted or edited last declaration never leaves `\n\n\n` at EOF.
    fn trim_trailing_blank_lines(&mut self) {
        let keep = content_end(&self.text);
        if keep == 0 || keep >= self.text.len() {
            return;
        }
        self.text.truncate(keep);
        self.map.retain_mut(|entry| {
            entry.end_byte = entry.end_byte.min(keep);
            entry.start_byte < entry.end_byte
        });
    }

    fn parent_fragment(&mut self, symbol: &SymbolVersion, from: usize, to: usize) {
        let body = &symbol.body;
        self.push(
            body.get(from..to).unwrap_or_default(),
            Some(&symbol.symbol_id),
            line_of(body, from),
        );
    }

    /// A method occupies whole lines; `rest` is the class text that follows its slot.
    fn method(&mut self, child: &SymbolVersion, rest: &str) {
        self.break_line();
        self.push(&child.body, Some(&child.symbol_id), 1);
        if !rest.is_empty() && !rest.starts_with(['\n', '\r']) {
            self.break_line();
        }
    }

    fn symbol(&mut self, symbol: &SymbolVersion, children: &[&SymbolVersion]) {
        let body = &symbol.body;
        if children.is_empty() {
            self.push(body, Some(&symbol.symbol_id), 1);
            return;
        }
        let ranks: Vec<u64> = children.iter().map(|child| child.order_rank).collect();
        let offsets = place_children(body, &stored_layout(body), &ranks);
        let mut cursor = 0;
        let mut unplaced = Vec::new();
        for (child, offset) in children.iter().zip(offsets) {
            let Some(offset) = offset else {
                unplaced.push(*child);
                continue;
            };
            self.parent_fragment(symbol, cursor, offset);
            self.push(&slot_separator(child.order_rank), None, 0);
            self.method(child, body.get(offset..).unwrap_or_default());
            cursor = offset;
        }
        if !unplaced.is_empty() {
            let end = suite_end(body).max(cursor);
            self.parent_fragment(symbol, cursor, end);
            for child in unplaced {
                self.break_line();
                if !self.text.ends_with("\n\n") && !self.text.ends_with("\r\n\r\n") {
                    self.push("\n", None, 0);
                }
                self.push(&child.body, Some(&child.symbol_id), 1);
            }
            if !body
                .get(end..)
                .unwrap_or_default()
                .starts_with(['\n', '\r'])
            {
                self.break_line();
            }
            cursor = end;
        }
        self.parent_fragment(symbol, cursor, body.len());
    }
}

pub(crate) fn symbol_source(snapshot: &Snapshot, symbol: &SymbolVersion) -> String {
    if symbol.kind != "class" {
        return symbol.body.clone();
    }
    let Some(container) = snapshot.containers.get(&symbol.container_id) else {
        return symbol.body.clone();
    };
    let children: Vec<_> = members(snapshot, container)
        .into_iter()
        .filter(|candidate| candidate.parent_id.as_deref() == Some(&symbol.symbol_id))
        .collect();
    let mut projected = Projection::default();
    projected.symbol(symbol, &children);
    projected.text
}

/// Text of an authored (SACE-created) top-level declaration: its trailing blank lines dropped,
/// one final line break kept.
fn authored(body: &str) -> &str {
    let end = content_end(body);
    if end == 0 {
        body
    } else {
        body.get(..end).unwrap_or(body)
    }
}

/// A top-level `def` / `async def` / `class` (PEP 8: two blank lines around it).
fn is_def_like(symbol: &SymbolVersion) -> bool {
    matches!(
        symbol.kind.as_str(),
        "function" | "async_function" | "class"
    )
}

/// What the projection emitted last, for the separator before the next declaration.
#[derive(Debug, Clone, Copy)]
enum Previous {
    Nothing,
    /// The module header; `rewritten` once [`Header`] re-rendered several entries.
    Header {
        rewritten: bool,
    },
    Declaration {
        authored: bool,
        def_like: bool,
    },
}

impl Projection {
    /// Separate the next top-level `symbol` from what came before (see the module docs).
    fn before_declaration(&mut self, previous: Previous, symbol: &SymbolVersion) {
        let authored = symbol.source_line.is_none();
        let def_like = is_def_like(symbol);
        match previous {
            Previous::Nothing
            | Previous::Header { rewritten: false }
            | Previous::Declaration {
                authored: false, ..
            } if !authored => self.separate(symbol.source_line),
            Previous::Nothing => {}
            Previous::Header { rewritten: true } if !authored => self.break_line(),
            Previous::Header { .. } => self.ensure_blank_lines(if def_like { 2 } else { 1 }),
            Previous::Declaration {
                def_like: previous_def,
                ..
            } => self.ensure_blank_lines(if previous_def || def_like { 2 } else { 0 }),
        }
    }

    /// The module header: one entry verbatim (byte-exact imports), several re-rendered in PEP 8
    /// order with the authored module `docstring` member (if any) ahead of every import.
    fn header(
        &mut self,
        snapshot: &Snapshot,
        entries: &[String],
        docstring: Option<&SymbolVersion>,
    ) -> Previous {
        if entries.is_empty() {
            return Previous::Nothing;
        }
        if let ([entry], None) = (entries, docstring) {
            self.push(entry, None, 0);
            return Previous::Header { rewritten: false };
        }
        let header = Header::render(entries, &repo_modules(snapshot));
        match docstring {
            Some(doc) => {
                let at = header.slot(Group::Docstring);
                self.push(header.text.get(..at).unwrap_or_default(), None, 0);
                self.break_line();
                self.push(authored(&doc.body), Some(&doc.symbol_id), 1);
                self.break_line();
                self.push(header.text.get(at..).unwrap_or_default(), None, 0);
            }
            None => self.push(&header.text, None, 0),
        }
        Previous::Header { rewritten: true }
    }
}

pub(crate) fn project_container(
    snapshot: &Snapshot,
    container_id: &str,
) -> Result<ProjectedContainer, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("Python container not found: {container_id}"))?;
    let mut projected = Projection::default();
    let ordered = members(snapshot, container);
    let mut children = BTreeMap::<&str, Vec<_>>::new();
    for symbol in &ordered {
        if let Some(parent) = &symbol.parent_id {
            children.entry(parent).or_default().push(*symbol);
        }
    }
    let top_level: Vec<&SymbolVersion> = ordered
        .into_iter()
        .filter(|symbol| symbol.parent_id.is_none())
        .collect();
    // An authored module docstring member must stay the module's first statement (`__doc__`).
    let docstring = top_level.first().copied().filter(|symbol| {
        !container.external_imports.is_empty()
            && symbol.source_line.is_none()
            && is_docstring(&symbol.body)
    });
    let mut previous = projected.header(snapshot, &container.external_imports, docstring);
    for symbol in top_level.into_iter().skip(usize::from(docstring.is_some())) {
        projected.before_declaration(previous, symbol);
        let authored_symbol = symbol.source_line.is_none();
        if symbol.kind == "class" {
            let children = children
                .remove(symbol.symbol_id.as_str())
                .unwrap_or_default();
            if authored_symbol && children.is_empty() {
                projected.push(authored(&symbol.body), Some(&symbol.symbol_id), 1);
            } else {
                projected.symbol(symbol, &children);
            }
        } else if authored_symbol {
            projected.push(authored(&symbol.body), Some(&symbol.symbol_id), 1);
        } else {
            projected.push(&symbol.body, Some(&symbol.symbol_id), 1);
        }
        previous = Previous::Declaration {
            authored: authored_symbol,
            def_like: is_def_like(symbol),
        };
    }
    if let Some(parent) = children.keys().next() {
        return Err(format!("Python methods have no live class {parent}"));
    }
    // Authored code ends its file with exactly one line break.
    if matches!(
        previous,
        Previous::Declaration { authored: true, .. } | Previous::Header { rewritten: true }
    ) {
        projected.break_line();
    }
    projected.trim_trailing_blank_lines();
    let path = container.path_meta.clone();
    Ok(ProjectedContainer {
        files: BTreeMap::from([(path.clone(), projected.text)]),
        maps: BTreeMap::from([(path, projected.map)]),
    })
}
