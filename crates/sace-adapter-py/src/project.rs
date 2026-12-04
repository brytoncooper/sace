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
//! Top-level declarations are concatenated; a line break separates two of them only when the
//! projection does not already end a line AND the next declaration was not imported from the line
//! the projection currently ends on (semicolon-joined statements, a BOM-prefixed first line), as
//! recorded in its `source_line`.
//!
//! Migration: class bodies stored by adapter versions that embedded a per-method placeholder
//! statement must be re-imported (`sync_from_git`, or re-promotion with `repo add-adapter`): this
//! projector has no knowledge of the old placeholder text and would emit it verbatim.

use crate::extract::{line_of, parse, statement_start};
use ruff_python_ast::{Stmt, StmtClassDef};
use ruff_text_size::Ranged;
use sace_host::{MemberLayout, place_children};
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

pub(crate) fn project_container(
    snapshot: &Snapshot,
    container_id: &str,
) -> Result<ProjectedContainer, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("Python container not found: {container_id}"))?;
    let mut projected = Projection::default();
    for header in &container.external_imports {
        projected.break_line();
        projected.push(header, None, 0);
    }
    let ordered = members(snapshot, container);
    let mut children = BTreeMap::<&str, Vec<_>>::new();
    for symbol in &ordered {
        if let Some(parent) = &symbol.parent_id {
            children.entry(parent).or_default().push(*symbol);
        }
    }
    for symbol in ordered
        .into_iter()
        .filter(|symbol| symbol.parent_id.is_none())
    {
        projected.separate(symbol.source_line);
        if symbol.kind == "class" {
            let children = children
                .remove(symbol.symbol_id.as_str())
                .unwrap_or_default();
            projected.symbol(symbol, &children);
        } else {
            projected.push(&symbol.body, Some(&symbol.symbol_id), 1);
        }
    }
    if let Some(parent) = children.keys().next() {
        return Err(format!("Python methods have no live class {parent}"));
    }
    let path = container.path_meta.clone();
    Ok(ProjectedContainer {
        files: BTreeMap::from([(path.clone(), projected.text)]),
        maps: BTreeMap::from([(path, projected.map)]),
    })
}
