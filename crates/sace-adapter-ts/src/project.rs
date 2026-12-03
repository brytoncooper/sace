use crate::LANGUAGE;
use crate::extract::{DeclarationSpan, inspect, line_at};
use oxc_span::SourceType;
use sace_model::{
    Container, ContainerId, Contract, ProjectedContainer, Snapshot, SymbolId, SymbolMapEntry,
    SymbolVersion, sha256_hex,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::process::Command;

const METHOD_SLOT: &str = "/*__sace_ts_method:";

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
        let mut children = Vec::new();
        let mut cursor = declaration.start;
        for child in declaration.children.drain(..) {
            let Some(gap) = self.text.get(cursor as usize..child.start as usize) else {
                continue;
            };
            let Some(body) = self.text.get(child.start as usize..child.span.end as usize) else {
                continue;
            };
            let mut child_symbol = self.declaration_symbol(&child);
            child_symbol.parent_id = Some(symbol.symbol_id.clone());
            child_symbol.body = body.to_string();
            Self::append_layout_text(&mut symbol.body, gap);
            symbol.body.push_str(METHOD_SLOT);
            symbol.body.push_str(&child_symbol.symbol_id);
            symbol.body.push_str("__*/");
            children.push(child_symbol);
            cursor = child.span.end;
        }
        if let Some(rest) = self
            .text
            .get(cursor as usize..declaration.span.end as usize)
        {
            if matches!(declaration.kind, "class" | "binding_group") {
                Self::append_layout_text(&mut symbol.body, rest);
            } else {
                symbol.body.push_str(rest);
            }
        }
        self.push(symbol);
        for child in children {
            self.push(child);
        }
    }

    fn append_layout_text(body: &mut String, text: &str) {
        // A marker-like substring in original source is always literal.
        if text.contains(METHOD_SLOT) {
            body.push_str(&text.replace(METHOD_SLOT, &format!("{METHOD_SLOT}!")));
        } else {
            body.push_str(text);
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

    fn push(&mut self, mut symbol: SymbolVersion) {
        symbol.order_rank = u64::try_from(self.symbols.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1)
            .saturating_mul(1024);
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

    fn class(&mut self, symbol: &SymbolVersion, children: &[&SymbolVersion]) {
        let (slots, tail) = Self::child_slots(&symbol.body);
        let mut line = 1u32;
        let mut used = BTreeSet::new();
        for (before, id) in slots {
            self.push(&before, Some(symbol), line);
            if let Some(child) = children.iter().find(|child| child.symbol_id == id) {
                self.push(&child.body, Some(child), 1);
                used.insert(id);
            }
            line = line.saturating_add(line_at(&before, before.len()).saturating_sub(1));
        }

        let mut additions = children
            .iter()
            .filter(|child| !used.contains(child.symbol_id.as_str()))
            .peekable();
        if additions.peek().is_none() {
            self.push(&tail, Some(symbol), line);
        } else if let Some(close) = tail.rfind('}') {
            self.push(&tail[..close], Some(symbol), line);
            for child in additions {
                self.line_boundary();
                self.push(&child.body, Some(child), 1);
            }
            self.line_boundary();
            let line = line.saturating_add(line_at(&tail, close).saturating_sub(1));
            self.push(&tail[close..], Some(symbol), line);
        } else {
            self.push(&tail, Some(symbol), line);
        }
    }

    fn child_slots(mut body: &str) -> (Vec<(String, &str)>, String) {
        let mut slots = Vec::new();
        let mut raw = String::new();
        while let Some((before, slot)) = body.split_once(METHOD_SLOT) {
            raw.push_str(before);
            if let Some((id, after)) = slot.split_once("__*/")
                && id.len() == 16
                && id.starts_with("sym_")
                && id[4..].bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                slots.push((std::mem::take(&mut raw), id));
                body = after;
            } else {
                raw.push_str(METHOD_SLOT);
                body = slot.strip_prefix('!').unwrap_or(slot);
            }
        }
        raw.push_str(body);
        (slots, raw)
    }

    fn binding_group(&mut self, body: &str, children: &[&SymbolVersion]) {
        if children.is_empty() {
            return;
        }
        let (slots, tail) = Self::child_slots(body);
        let mut has_binding = false;
        let mut used = BTreeSet::new();
        for (index, (before, id)) in slots.into_iter().enumerate() {
            let child = children.iter().find(|child| child.symbol_id == id);
            if index > 0
                && !(has_binding && child.is_some())
                && let Some(comma) = Self::separator_comma(&before)
            {
                self.push(&before[..comma], None, 0);
                self.push(&before[comma + 1..], None, 0);
            } else {
                self.push(&before, None, 0);
            }
            if let Some(child) = child {
                self.push(&child.body, Some(child), 1);
                used.insert(id);
                has_binding = true;
            }
        }
        for child in children
            .iter()
            .filter(|child| !used.contains(child.symbol_id.as_str()))
        {
            if has_binding {
                self.push(", ", None, 0);
            }
            self.push(&child.body, Some(child), 1);
            has_binding = true;
        }
        self.push(&tail, None, 0);
    }

    fn separator_comma(gap: &str) -> Option<usize> {
        let mut rest = gap;
        loop {
            rest = rest.trim_start();
            if rest.starts_with(',') {
                return Some(gap.len() - rest.len());
            }
            if let Some(comment) = rest.strip_prefix("/*") {
                rest = comment.split_once("*/")?.1;
            } else if let Some(comment) = rest.strip_prefix("//") {
                let end = comment.find(['\n', '\r', '\u{2028}', '\u{2029}'])?;
                rest = &comment[end..];
            } else {
                return None;
            }
        }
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
                result.class(symbol, children);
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

fn discover(root: &Path) -> Result<Vec<String>, String> {
    let files = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output();
    if let Ok(files) = files
        && files.status.success()
    {
        let (paths, skipped) = partition_utf8_paths(&files.stdout);
        if skipped > 0 {
            eprintln!(
                "sace-adapter-ts: warning: skipped {skipped} non-UTF-8 paths from git ls-files"
            );
        }
        return Ok(paths);
    }

    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("cannot inspect {}: {error}", entry.path().display()))?;
            if kind.is_dir() && !SKIP_DIRS.iter().any(|skip| entry.file_name() == *skip) {
                stack.push(entry.path());
            } else if kind.is_file()
                && let Ok(relative) = entry.path().strip_prefix(root)
                && let Some(relative) = relative.to_str()
            {
                files.push(relative.replace('\\', "/"));
            }
        }
    }
    Ok(files)
}

pub(crate) fn import(
    root: &Path,
    paths: Option<&[String]>,
    configured_project: Option<&Path>,
) -> Result<Snapshot, String> {
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    let mut snapshot = Snapshot::default();
    let root = root
        .canonicalize()
        .map_err(|error| format!("cannot open {}: {error}", root.display()))?;
    let files = match paths {
        Some(paths) => paths.to_vec(),
        None => discover(&root)?,
    };
    let mut seen = BTreeMap::new();
    for relative in files.into_iter().collect::<BTreeSet<_>>() {
        let Some(source_type) = source_type(&relative) else {
            continue;
        };
        let relative_path = Path::new(&relative);
        if relative_path
            .ancestors()
            .skip(1)
            .filter(|parent| !parent.as_os_str().is_empty())
            .any(|parent| {
                !std::fs::symlink_metadata(root.join(parent)).is_ok_and(|meta| meta.is_dir())
            })
        {
            continue;
        }
        let path = root.join(relative_path);
        if !std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FILE_BYTES)
        {
            continue;
        }
        if is_case_alias(&root, &relative, &mut seen) {
            continue;
        }
        let file = std::fs::File::open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        let mut bytes = Vec::new();
        let mut limited = std::io::Read::take(file, MAX_FILE_BYTES + 1);
        let len = std::io::Read::read_to_end(&mut limited, &mut bytes)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if u64::try_from(len).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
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

fn partition_utf8_paths(raw: &[u8]) -> (Vec<String>, usize) {
    let mut paths = Vec::new();
    let mut skipped = 0;
    for bytes in raw
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
    {
        match std::str::from_utf8(bytes) {
            Ok(path) => paths.push(path.to_owned()),
            Err(_) => skipped += 1,
        }
    }
    (paths, skipped)
}

fn same_physical_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let (Ok(left), Ok(right)) = (
            std::fs::symlink_metadata(left),
            std::fs::symlink_metadata(right),
        ) else {
            return false;
        };
        (left.dev(), left.ino()) == (right.dev(), right.ino())
    }
    #[cfg(not(unix))]
    {
        let (Ok(left), Ok(right)) = (left.canonicalize(), right.canonicalize()) else {
            return false;
        };
        left == right
    }
}

fn is_case_alias(root: &Path, relative: &str, seen: &mut BTreeMap<String, Vec<String>>) -> bool {
    let spellings = seen.entry(relative.to_ascii_lowercase()).or_default();
    if let Some(first) = spellings
        .iter()
        .find(|first| same_physical_file(&root.join(first), &root.join(relative)))
    {
        eprintln!(
            "sace-adapter-ts: warning: skipping case alias {relative:?}; it resolves to the same file as {first:?}"
        );
        return true;
    }
    spellings.push(relative.to_owned());
    false
}

#[cfg(test)]
mod tests {
    use super::partition_utf8_paths;

    #[test]
    fn partition_utf8_paths_keeps_valid_neighbors() {
        let (paths, skipped) = partition_utf8_paths(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
        assert_eq!(paths, ["ok.txt", "also_ok.txt"]);
        assert_eq!(skipped, 1);
    }
}
