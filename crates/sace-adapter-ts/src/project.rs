//! TypeScript / JavaScript import and projection.
//!
//! Class methods and the bindings of a multi-binding `const a = 1, b = 2;` are child symbols of
//! their class / binding group. A parent's stored body is its OWN source with every child cut
//! out (no marker text); each child's slot is its `order_rank`, the shared structural scheme of
//! [`sace_host::cut_children`] / [`sace_host::place_children`]: for a class, relative to the
//! class body braces and its own (non-method) elements, re-derived by parsing the stored body;
//! for a binding group, relative to the group text. A child without a slot rank (created later)
//! is appended before the class's closing `}` / after the group's last binding.
//!
//! Migration: bodies stored by adapter versions that embedded per-method marker comments in the
//! parent are not rewritten in place; re-import those containers (`sync_from_git`) so the stored
//! parents and child ranks follow this scheme.

use crate::LANGUAGE;
use crate::extract::{DeclarationSpan, inspect, line_at, stored_class_layout};
use oxc_span::SourceType;
use sace_host::{MemberLayout, cut_children, is_slot_rank, place_children, slot_separator};
use sace_model::{
    Container, ContainerId, Contract, ProjectedContainer, Snapshot, SymbolId, SymbolMapEntry,
    SymbolVersion, sha256_hex,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Component, Path};

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".next",
    ".nx",
    ".svelte-kit",
    ".terraform",
    "_build",
    "_site",
    "build",
    "cdk.out",
    "coverage",
    "dist",
    "node_modules",
    "out",
    "site",
    "target",
    "vendor",
];

#[derive(Debug)]
struct ImportedFile<'a> {
    path: &'a str,
    text: &'a str,
    container_id: ContainerId,
    symbols: Vec<SymbolVersion>,
    declaration_offset: usize,
    declaration_line: u32,
    names: BTreeMap<(&'static str, String), u32>,
}

impl ImportedFile<'_> {
    fn symbol(&self, kind: &str, namespace: &str, name: String, id: SymbolId) -> SymbolVersion {
        SymbolVersion {
            symbol_id: id,
            alive: true,
            language: LANGUAGE.into(),
            kind: kind.into(),
            display_name: name,
            namespace: namespace.into(),
            container_id: self.container_id.clone(),
            parent_id: None,
            visibility: "private".into(),
            body: String::new(),
            doc: String::new(),
            contract: Contract::new(LANGUAGE, ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    fn trivia(&mut self, start: u32, end: u32) {
        let Some(body) = self.text.get(start as usize..end as usize) else {
            return;
        };
        if body.is_empty() {
            return;
        }
        let index = self.symbols.len();
        let name = format!("__trivia_{index}");
        let id = stable_id("sym", &format!("{}:layout:{name}", self.path));
        let mut symbol = self.symbol("trivia", "layout", name, id);
        symbol.body = body.to_string();
        self.push(symbol);
    }

    fn declaration(&mut self, mut declaration: DeclarationSpan) {
        let mut symbol = self.declaration_symbol(&declaration);
        let base = declaration.start as usize;
        let text = self
            .text
            .get(base..declaration.span.end as usize)
            .unwrap_or_default();
        let spans = std::mem::take(&mut declaration.children);
        let cut = declaration
            .layout
            .as_ref()
            .filter(|_| !spans.is_empty())
            .and_then(|layout| {
                let local = |range: &Range<usize>| {
                    Some(range.start.checked_sub(base)?..range.end.checked_sub(base)?)
                };
                let layout = MemberLayout {
                    region: local(&layout.region)?,
                    own: layout.own.iter().map(local).collect::<Option<_>>()?,
                };
                let ranges = spans
                    .iter()
                    .map(|child| local(&(child.start as usize..child.span.end as usize)))
                    .collect::<Option<Vec<_>>>()?;
                let cut = cut_children(text, &layout, &ranges)?;
                Some((cut, ranges))
            });
        let Some((cut, ranges)) = cut else {
            // No structural slot for some child: the declaration stays ONE symbol.
            symbol.body = text.to_string();
            self.push(symbol);
            return;
        };
        symbol.body = cut.reduced;
        let mut children = Vec::with_capacity(spans.len());
        for ((child, range), rank) in spans.iter().zip(ranges).zip(cut.ranks) {
            let mut child_symbol = self.declaration_symbol(child);
            child_symbol.parent_id = Some(symbol.symbol_id.clone());
            child_symbol.body = text.get(range).unwrap_or_default().to_string();
            children.push((child_symbol, rank));
        }
        self.push(symbol);
        for (child, rank) in children {
            self.push_ranked(child, Some(rank));
        }
    }

    fn declaration_symbol(&mut self, declaration: &DeclarationSpan) -> SymbolVersion {
        let occurrence = self
            .names
            .entry((declaration.namespace, declaration.name.clone()))
            .or_default();
        let name = if *occurrence == 0 {
            declaration.name.clone()
        } else {
            format!("{}#{occurrence}", declaration.name)
        };
        *occurrence += 1;
        let key = format!("{}:{}:{name}", self.path, declaration.namespace);
        let mut symbol = self.symbol(
            declaration.kind,
            declaration.namespace,
            name,
            stable_id("sym", &key),
        );
        symbol.doc.clone_from(&declaration.doc);
        symbol.visibility = declaration.visibility.into();
        symbol.contract = Contract::new(LANGUAGE, &declaration.surface);
        let offset = declaration.span.start as usize;
        let preceding = self
            .text
            .get(self.declaration_offset..offset)
            .unwrap_or_default();
        self.declaration_line = self
            .declaration_line
            .saturating_add(line_at(preceding, preceding.len()).saturating_sub(1));
        self.declaration_offset = offset;
        symbol.source_line = Some(self.declaration_line);
        symbol
    }

    fn push(&mut self, symbol: SymbolVersion) {
        self.push_ranked(symbol, None);
    }

    /// Push `symbol` with its slot `rank` (a child), else the next sequential rank.
    fn push_ranked(&mut self, mut symbol: SymbolVersion, rank: Option<u64>) {
        symbol.order_rank = rank.unwrap_or_else(|| {
            u64::try_from(self.symbols.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1)
                .saturating_mul(1024)
        });
        symbol.rehash();
        self.symbols.push(symbol);
    }
}

fn stable_id(prefix: &str, key: &str) -> String {
    let hash = sha256_hex(key.as_bytes());
    format!("{prefix}_{}", hash.get(..12).unwrap_or(&hash))
}

pub(crate) fn build_file(
    path: &str,
    text: &str,
    source_type: SourceType,
) -> (Container, Vec<SymbolVersion>) {
    let container_id = stable_id("ctr", path);
    let mut file = ImportedFile {
        path,
        text,
        container_id: container_id.clone(),
        symbols: Vec::new(),
        declaration_offset: 0,
        declaration_line: 1,
        names: BTreeMap::new(),
    };
    let mut cursor = 0;
    for declaration in inspect(text, source_type, false).declarations {
        file.trivia(cursor, declaration.start);
        cursor = declaration.span.end;
        file.declaration(declaration);
    }
    file.trivia(cursor, u32::try_from(text.len()).unwrap_or(u32::MAX));
    let mut container = Container::new(container_id, LANGUAGE, "module", path, true);
    container.members = file
        .symbols
        .iter()
        .map(|symbol| symbol.symbol_id.clone())
        .collect();
    container.rehash();
    (container, file.symbols)
}

#[derive(Debug, Default)]
struct Projection {
    text: String,
    map: Vec<SymbolMapEntry>,
}

impl Projection {
    fn push(&mut self, text: &str, symbol: Option<&SymbolVersion>, line: u32) {
        if text.is_empty() {
            return;
        }
        let start_byte = self.text.len();
        self.text.push_str(text);
        self.map.push(SymbolMapEntry {
            start_byte,
            end_byte: self.text.len(),
            symbol_id: symbol.map(|symbol| symbol.symbol_id.clone()),
            line_offset: line,
        });
    }

    fn line_boundary(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with(['\n', '\r', '\u{2028}', '\u{2029}']) {
            self.push("\n", None, 0);
        }
    }

    fn imports(&mut self, imports: &[String]) {
        for import in imports {
            self.line_boundary();
            self.push(import, None, 0);
            self.line_boundary();
        }
    }

    /// `body[from..to]`, a fragment of `parent`'s own text.
    fn parent_text(&mut self, body: &str, range: Range<usize>, parent: &SymbolVersion) {
        let line = line_at(body, range.start);
        self.push(body.get(range).unwrap_or_default(), Some(parent), line);
    }

    /// The children with a slot rank at their placed offsets in `body`, then the others.
    fn placed<'s>(
        body: &str,
        layout: &MemberLayout,
        children: &[&'s SymbolVersion],
    ) -> (Vec<(usize, &'s SymbolVersion)>, Vec<&'s SymbolVersion>) {
        let (slotted, additions): (Vec<&SymbolVersion>, Vec<&SymbolVersion>) = children
            .iter()
            .copied()
            .partition(|child| is_slot_rank(child.order_rank));
        let ranks: Vec<u64> = slotted.iter().map(|child| child.order_rank).collect();
        let placed = place_children(body, layout, &ranks)
            .into_iter()
            .zip(slotted)
            .filter_map(|(offset, child)| Some((offset?, child)))
            .collect();
        (placed, additions)
    }

    fn class(
        &mut self,
        symbol: &SymbolVersion,
        children: &[&SymbolVersion],
        source_type: SourceType,
    ) {
        let body = symbol.body.as_str();
        let layout = stored_class_layout(body, source_type);
        let close = layout
            .as_ref()
            .map(|layout| layout.region.end)
            .or_else(|| body.rfind('}'));
        let layout = layout.unwrap_or(MemberLayout {
            region: 0..body.len(),
            own: Vec::new(),
        });
        let (placed, additions) = Self::placed(body, &layout, children);
        let mut cursor = 0;
        for (offset, child) in placed {
            self.parent_text(body, cursor..offset, symbol);
            self.push(&slot_separator(child.order_rank), None, 0);
            self.push(&child.body, Some(child), 1);
            cursor = offset;
        }
        if !additions.is_empty() {
            // New methods go before the class's closing `}`, each on its own line.
            if let Some(close) = close.filter(|close| *close >= cursor) {
                self.parent_text(body, cursor..close, symbol);
                cursor = close;
            }
            for child in additions {
                self.line_boundary();
                self.push(&child.body, Some(child), 1);
            }
            self.line_boundary();
        }
        self.parent_text(body, cursor..body.len(), symbol);
    }

    fn binding_group(&mut self, body: &str, children: &[&SymbolVersion]) {
        if children.is_empty() {
            return;
        }
        let layout = MemberLayout {
            region: 0..body.len(),
            own: Vec::new(),
        };
        let (mut placed, additions) = Self::placed(body, &layout, children);
        // New bindings follow the last placed one, else go before the statement's `;`.
        let at = placed
            .last()
            .map(|(offset, _)| *offset)
            .or_else(|| body.rfind(';'))
            .unwrap_or(body.len());
        placed.extend(additions.into_iter().map(|child| (at, child)));
        // The group's own text holds one separator comma per original binding boundary:
        // exactly one is kept between two live bindings, none before the first or after the last.
        let mut cursor = 0;
        for (index, (offset, child)) in placed.into_iter().enumerate() {
            self.separator(body.get(cursor..offset).unwrap_or_default(), index > 0);
            self.push(&slot_separator(child.order_rank), None, 0);
            self.push(&child.body, Some(child), 1);
            cursor = offset;
        }
        self.separator(body.get(cursor..).unwrap_or_default(), false);
    }

    /// Push a binding group's layout `gap`, keeping only its first separator comma when
    /// `between` two bindings (adding one when it has none) and dropping every comma otherwise.
    fn separator(&mut self, gap: &str, between: bool) {
        let commas = Self::separator_commas(gap);
        if between && commas.is_empty() {
            self.push(", ", None, 0);
        }
        let mut cursor = 0;
        for (index, comma) in commas.into_iter().enumerate() {
            if between && index == 0 {
                continue;
            }
            self.push(gap.get(cursor..comma).unwrap_or_default(), None, 0);
            cursor = comma + 1;
        }
        self.push(gap.get(cursor..).unwrap_or_default(), None, 0);
    }

    /// Byte offsets of the commas of a layout `gap`, outside comments.
    fn separator_commas(gap: &str) -> Vec<usize> {
        let mut commas = Vec::new();
        let mut rest = gap;
        while let Some(index) = rest.find([',', '/']) {
            let tail = rest.get(index..).unwrap_or_default();
            if tail.starts_with(',') {
                commas.push(gap.len() - tail.len());
                rest = tail.get(1..).unwrap_or_default();
            } else if let Some(comment) = tail.strip_prefix("/*") {
                rest = comment.split_once("*/").map_or("", |(_, after)| after);
            } else if let Some(comment) = tail.strip_prefix("//") {
                rest = comment
                    .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                    .and_then(|end| comment.get(end..))
                    .unwrap_or_default();
            } else {
                rest = tail.get(1..).unwrap_or_default();
            }
        }
        commas
    }
}

pub(crate) fn project(
    snapshot: &Snapshot,
    container_id: &ContainerId,
) -> Result<ProjectedContainer, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("container {container_id} not found"))?;
    let mut members: Vec<_> = container
        .members
        .iter()
        .filter_map(|id| snapshot.symbols.get(id))
        .filter(|symbol| symbol.alive)
        .collect();
    members.sort_by_key(|member| (member.order_rank, member.symbol_id.as_str()));
    let mut children: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
    for member in &members {
        if let Some(parent) = member.parent_id.as_deref() {
            children.entry(parent).or_default().push(member);
        }
    }

    let source_type = SourceType::from_path(Path::new(&container.path_meta))
        .unwrap_or_else(|_| SourceType::tsx());
    let mut result = Projection::default();
    let mut imports_pending = !container.external_imports.is_empty();
    let mut previous_authored = false;
    for symbol in members
        .into_iter()
        .filter(|symbol| symbol.parent_id.is_none())
    {
        if symbol.kind == "trivia" {
            result.push(&symbol.body, None, 0);
            continue;
        }
        if imports_pending {
            result.imports(&container.external_imports);
            imports_pending = false;
        }
        let authored = symbol.source_line.is_none();
        if authored || previous_authored {
            result.line_boundary();
        }
        if matches!(symbol.kind.as_str(), "class" | "binding_group") {
            let children = children
                .get(symbol.symbol_id.as_str())
                .map_or(&[][..], Vec::as_slice);
            if symbol.kind == "binding_group" {
                result.binding_group(&symbol.body, children);
            } else if symbol.source_line.is_some() || !children.is_empty() {
                result.class(symbol, children, source_type);
            } else {
                result.push(&symbol.body, Some(symbol), 1);
            }
        } else {
            result.push(&symbol.body, Some(symbol), 1);
        }
        previous_authored = authored;
    }
    if imports_pending {
        result.imports(&container.external_imports);
    }

    Ok(ProjectedContainer {
        files: BTreeMap::from([(container.path_meta.clone(), result.text)]),
        maps: BTreeMap::from([(container.path_meta.clone(), result.map)]),
    })
}

pub(crate) fn source_type(relative: &str) -> Option<SourceType> {
    if relative.is_empty() || relative.contains(['\\', '\0']) {
        return None;
    }
    let path = Path::new(relative);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(name) if !SKIP_DIRS.iter().any(|skip| name == *skip)))
    {
        return None;
    }
    SourceType::from_path(path).ok()
}

pub(crate) fn import(
    root: &Path,
    paths: Option<&[String]>,
    configured_project: Option<&Path>,
) -> Result<Snapshot, String> {
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    let mut snapshot = Snapshot::default();
    let root = sace_host::canonical_plain(root)
        .map_err(|error| format!("cannot open {}: {error}", root.display()))?;
    // The shared workspace walk: Git's view of the work tree, symlinks and nested repositories
    // (submodule / vendored checkouts) refused, non-UTF-8 files and case aliases reported.
    let discovery = sace_host::WorkspaceDiscovery::new(&root)
        .select(|relative| source_type(relative).is_some())
        .skip_dirs(SKIP_DIRS)
        .filter_ignored(false)
        .root_gitignore(false)
        .max_file_bytes(MAX_FILE_BYTES);
    let loaded = match paths {
        Some(paths) => discovery.load(paths)?,
        None => discovery.load_repo()?,
    };
    loaded.report("sace-adapter-ts");
    for (relative, text) in loaded.files {
        let Some(source_type) = source_type(&relative) else {
            continue;
        };
        let (container, symbols) = build_file(&relative, &text, source_type);
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        snapshot.symbols.extend(
            symbols
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
    }
    crate::resolve::link_snapshot(&mut snapshot, Some(&root), configured_project, &project)?;
    snapshot.compute_id();
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    #[test]
    fn partition_utf8_paths_keeps_valid_neighbors() {
        let listing = sace_host::GitListing::parse(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
        assert_eq!(
            listing.paths.into_iter().collect::<Vec<_>>(),
            ["also_ok.txt", "ok.txt"]
        );
        assert_eq!(listing.non_utf8, 1);
    }
}
