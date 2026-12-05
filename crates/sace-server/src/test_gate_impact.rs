//! Evidence used by the commit lock to decide whether a queued receipt is still fresh.

use crate::compiler_pool::{CommitPreconditions, PreconditionFailed};
use sace_engine::{ObjectStore, TxHandle};
use sace_mcp::cargo_manifest::CargoManifest;
use sace_model::{Container, EdgeKind, Snapshot, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_INTERVENING_COMMITS: usize = 32;

/// The source containers and package roots observable by the tested transaction.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TestedImpact {
    base_commit: String,
    containers: BTreeSet<String>,
    roots: BTreeSet<String>,
}

impl TestedImpact {
    /// Captures a complete scope, or falls back to exact-head freshness.
    #[must_use]
    pub fn capture(store: &dyn ObjectStore, tx: &TxHandle) -> Option<Self> {
        // Observed runtime edges are separate from the static snapshot graph.
        if store.runtime_edge_count().ok()? != 0 {
            return None;
        }
        let base = store.get_snapshot(&tx.base_snapshot_id).ok()?;
        let mut staged = base.clone();
        let mut touched = tx.order_touched.clone();
        touched.extend(tx.container_writes.keys().cloned());
        touched.extend(tx.deleted_containers.iter().cloned());
        for (id, symbol) in &tx.writes {
            touched.insert(symbol.container_id.clone());
            if let Some(old) = base.symbols.get(id) {
                touched.insert(old.container_id.clone());
            }
            staged.symbols.insert(id.clone(), symbol.clone());
        }
        staged.containers.extend(tx.container_writes.clone());
        for id in &tx.deleted_containers {
            staged.containers.remove(id);
        }
        Self::from_views(tx.base_commit.clone(), &touched, &base, &staged)
    }

    /// An opaque command may observe files anywhere in the workspace. Only reuse receipts for
    /// commands with a known entry point inside the tested closure.
    pub(crate) fn covers_command(
        &self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        words: &[&str],
    ) -> bool {
        let Ok(snapshot) = store.get_snapshot(snapshot_id) else {
            return false;
        };
        match words {
            ["cargo", "test", "-p" | "--package", name] => self.roots.iter().any(|root| {
                let path = if root.is_empty() {
                    "Cargo.toml".to_owned()
                } else {
                    format!("{root}/Cargo.toml")
                };
                snapshot.containers.values().any(|container| {
                    container.path_meta == path
                        && parse_cargo_container(&snapshot, container)
                            .and_then(|manifest| manifest.package)
                            .as_deref()
                            == Some(*name)
                })
            }),
            ["node", "--test", path] => snapshot.containers.values().any(|container| {
                container.path_meta == *path
                    && is_js_ts_file(&container.path_meta)
                    && self.containers.contains(&container.container_id)
            }),
            _ => false,
        }
    }

    fn from_views(
        base_commit: String,
        touched: &BTreeSet<String>,
        before: &Snapshot,
        after: &Snapshot,
    ) -> Option<Self> {
        let mut scope = Self {
            base_commit,
            containers: BTreeSet::new(),
            roots: BTreeSet::new(),
        };
        scope.expand(before, touched)?;
        scope.expand(after, touched)?;
        (!scope.containers.is_empty()).then_some(scope)
    }

    fn expand(&mut self, snapshot: &Snapshot, touched: &BTreeSet<String>) -> Option<()> {
        let mut graph = BTreeMap::<&str, BTreeSet<&str>>::new();
        let manifests: BTreeSet<_> = snapshot
            .containers
            .values()
            .filter_map(|container| manifest_root(&container.path_meta))
            .collect();
        let mut packages = BTreeMap::<&str, Vec<&str>>::new();
        let mut unknown = BTreeSet::new();
        for container in snapshot.containers.values() {
            let id = container.container_id.as_str();
            let root = package_root(&manifests, &container.path_meta);
            let is_js_ts = is_js_ts_file(&container.path_meta);
            if source_file(container) {
                packages.entry(root).or_default().push(id);
            }
            for imp in &container.external_imports {
                if has_dynamic_text(imp)
                    || (is_js_ts
                        && has_unverified_js_import(&container.path_meta, root, &manifests, imp))
                {
                    unknown.insert(id);
                }
            }
            for dependency in &container.dep_order {
                if snapshot.containers.contains_key(&dependency.container_id) {
                    link(&mut graph, id, &dependency.container_id);
                } else {
                    unknown.insert(id);
                }
            }
        }
        for symbol in snapshot.symbols.values().filter(|symbol| symbol.alive) {
            let id = symbol.container_id.as_str();
            if has_dynamic_impact(symbol) {
                unknown.insert(id);
            }
            if let Some(container) = snapshot.containers.get(id)
                && is_js_ts_file(&container.path_meta)
                && has_unverified_js_import(
                    &container.path_meta,
                    package_root(&manifests, &container.path_meta),
                    &manifests,
                    &symbol.body,
                )
            {
                unknown.insert(id);
            }
            for edge in &symbol.refs {
                match snapshot.symbols.get(&edge.to) {
                    Some(target) if target.alive && edge.kind != EdgeKind::Unresolved => {
                        link(&mut graph, id, &target.container_id);
                    }
                    _ => {
                        unknown.insert(id);
                    }
                }
            }
        }
        let cargo = cargo_package_links(snapshot)?;
        let package_links = cargo.links;
        let mut build_roots: BTreeSet<String> = snapshot
            .containers
            .values()
            .filter(|container| container.path_meta.rsplit('/').next() == Some("build.rs"))
            .map(|container| package_root(&manifests, &container.path_meta).to_owned())
            .collect();
        build_roots.extend(cargo.custom_build_roots);
        let mut seen = BTreeSet::new();
        let mut seen_roots = BTreeSet::new();
        let mut pending: Vec<&str> = touched.iter().map(String::as_str).collect();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(container) = snapshot.containers.get(id) else {
                // An added or deleted seed is visited in the other view.
                if touched.contains(id) {
                    continue;
                }
                return None;
            };
            if !source_file(container) || unknown.contains(id) {
                return None;
            }
            self.containers.insert(id.to_owned());
            let root = package_root(&manifests, &container.path_meta);
            if build_roots.contains(root) {
                return None;
            }
            if seen_roots.insert(root) {
                self.roots.insert(root.to_owned());
                pending.extend(packages.get(root)?.iter().copied());
                if let Some(linked) = package_links.get(root) {
                    for related in linked {
                        pending.extend(packages.get(related.as_str())?.iter().copied());
                    }
                }
            }
            if let Some(neighbors) = graph.get(id) {
                pending.extend(neighbors);
            }
        }
        Some(())
    }

    pub(crate) fn covers_head(
        &self,
        store: &dyn ObjectStore,
        tested_snapshot: &str,
        head: &sace_model::Commit,
    ) -> bool {
        if head.commit_id != self.base_commit && store.runtime_edge_count() != Ok(0) {
            return false;
        }
        let mut child = head.clone();
        for _ in 0..MAX_INTERVENING_COMMITS {
            if child.commit_id == self.base_commit {
                return child.snapshot_id == tested_snapshot;
            }
            let [parent] = child.parents.as_slice() else {
                return false;
            };
            let Ok(parent) = store.get_commit(parent) else {
                return false;
            };
            if !self.disjoint_step(store, &parent.snapshot_id, &child.snapshot_id) {
                return false;
            }
            child = parent;
        }
        child.commit_id == self.base_commit && child.snapshot_id == tested_snapshot
    }

    fn disjoint_step(&self, store: &dyn ObjectStore, old: &str, new: &str) -> bool {
        let Some((before, after)) = store
            .get_snapshot(old)
            .ok()
            .zip(store.get_snapshot(new).ok())
        else {
            return false;
        };
        let mut touched = BTreeSet::new();
        for (id, container) in before.containers.iter().chain(&after.containers) {
            if before.containers.get(id) != after.containers.get(id) {
                touched.insert(container.container_id.clone());
            }
        }
        for (id, symbol) in before.symbols.iter().chain(&after.symbols) {
            if before.symbols.get(id) != after.symbols.get(id) {
                touched.insert(symbol.container_id.clone());
            }
        }
        let Some(change) = Self::from_views(String::new(), &touched, &before, &after) else {
            return false;
        };
        self.containers.is_disjoint(&change.containers) && self.roots.is_disjoint(&change.roots)
    }
}

fn link<'a>(graph: &mut BTreeMap<&'a str, BTreeSet<&'a str>>, from: &'a str, to: &'a str) {
    graph.entry(from).or_default().insert(to);
    graph.entry(to).or_default().insert(from);
}

fn parse_cargo_container(snapshot: &Snapshot, container: &Container) -> Option<CargoManifest> {
    let mut members: Vec<&SymbolVersion> = Vec::with_capacity(container.members.len());
    for id in &container.members {
        let symbol = snapshot.symbols.get(id)?;
        if symbol.alive && symbol.parent_id.is_none() {
            members.push(symbol);
        }
    }
    members.sort_by(|a, b| {
        a.order_rank
            .cmp(&b.order_rank)
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });
    let mut text = String::new();
    for symbol in members {
        text.push_str(&symbol.body);
        text.push('\n');
    }
    CargoManifest::parse(&text).ok()
}

struct CargoWorkspaceLinks {
    links: BTreeMap<String, BTreeSet<String>>,
    custom_build_roots: BTreeSet<String>,
}

fn cargo_package_links(snapshot: &Snapshot) -> Option<CargoWorkspaceLinks> {
    let mut manifests = BTreeMap::new();
    let mut custom_build_roots = BTreeSet::new();
    for container in snapshot.containers.values() {
        let Some(root) = cargo_root(&container.path_meta) else {
            continue;
        };
        let manifest = parse_cargo_container(snapshot, container)?;
        if manifest.has_patch_or_replace {
            return None;
        }
        if manifest.build_script.is_some() {
            custom_build_roots.insert(root.to_owned());
        }
        manifests.insert(root, manifest);
    }
    let mut links = BTreeMap::<String, BTreeSet<String>>::new();
    for (&root, manifest) in &manifests {
        for dep in &manifest.dependencies {
            let (owner, path) = if dep.workspace {
                let (&owner, workspace) =
                    manifests.iter().rev().find(|(candidate, manifest)| {
                        manifest.workspace
                            && (candidate.is_empty()
                                || root == **candidate
                                || root
                                    .strip_prefix(**candidate)
                                    .is_some_and(|tail| tail.starts_with('/')))
                    })?;
                (
                    owner,
                    workspace
                        .workspace_dependencies
                        .get(&dep.key)?
                        .path
                        .as_deref(),
                )
            } else {
                (root, dep.path.as_deref())
            };
            let Some(path) = path else {
                continue;
            };
            let target = resolve_local_root(owner, path)?;
            if !manifests.contains_key(target.as_str()) {
                return None;
            }
            links
                .entry(root.to_owned())
                .or_default()
                .insert(target.clone());
            links.entry(target).or_default().insert(root.to_owned());
        }
    }
    Some(CargoWorkspaceLinks {
        links,
        custom_build_roots,
    })
}

fn resolve_local_root(root: &str, relative: &str) -> Option<String> {
    if relative.starts_with('/') || relative.contains(['\\', ':']) {
        return None;
    }
    let mut parts: Vec<_> = root.split('/').filter(|part| !part.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

fn cargo_root(path: &str) -> Option<&str> {
    let (root, name) = path.rsplit_once('/').unwrap_or(("", path));
    (name == "Cargo.toml").then_some(root)
}

fn manifest_root(path: &str) -> Option<&str> {
    let (root, name) = path.rsplit_once('/').unwrap_or(("", path));
    matches!(name, "Cargo.toml" | "package.json").then_some(root)
}

fn package_root<'a>(manifests: &BTreeSet<&str>, mut path: &'a str) -> &'a str {
    while let Some((parent, _)) = path.rsplit_once('/') {
        if manifests.contains(parent) {
            return parent;
        }
        path = parent;
    }
    ""
}

fn source_file(container: &Container) -> bool {
    let name = container.path_meta.rsplit('/').next().unwrap_or_default();
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if name == "build.rs" || stem.ends_with(".config") || container.path_meta.starts_with(".cargo/")
    {
        return false;
    }
    // Unknown file types can participate in builds or tests. Treat any edit to them as global.
    matches!(
        extension,
        "rs" | "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    )
}

fn is_js_ts_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension,
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    )
}

fn has_dynamic_impact(symbol: &SymbolVersion) -> bool {
    has_dynamic_text(&symbol.body)
}

fn has_dynamic_text(text: &str) -> bool {
    // Runtime loading, macros, and external file/env/process access do not necessarily produce
    // static graph edges.
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    [
        "import(",
        "import.meta",
        "require(",
        "include!(",
        "include!{",
        "include![",
        "include_str!(",
        "include_str!{",
        "include_str![",
        "include_bytes!(",
        "include_bytes!{",
        "include_bytes![",
        "env!(",
        "env!{",
        "env![",
        "option_env!(",
        "option_env!{",
        "option_env![",
        "eval(",
        "readFile",
        "std::fs",
        "std::process",
        "std::env",
        "fs::",
        "File::open",
        "Command::new",
        "child_process",
    ]
    .iter()
    .any(|pattern| compact.contains(pattern))
}

#[derive(Debug, PartialEq, Eq)]
enum JsToken<'a> {
    Ident(&'a str),
    Str(String),
    Punct(char),
}

/// Fail-closed tokenizer for JS/TS import/re-export scanning.
/// Returns `None` on unterminated comments/strings so callers treat unparseable text as unsafe.
fn lex_js_tokens(text: &str) -> Option<Vec<JsToken<'_>>> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            let mut value = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = text[i..].chars().next()?;
                if ch as u32 == u32::from(quote) {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    i += 1;
                    let esc = text[i..].chars().next()?;
                    value.push(esc);
                    i += esc.len_utf8();
                    continue;
                }
                value.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return None;
            }
            tokens.push(JsToken::Str(value));
            continue;
        }
        if b == b'`' {
            // Skip template literals safely (if unterminated, fail closed).
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                let ch = text[i..].chars().next()?;
                if ch == '`' {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    i += 1;
                    let esc = text[i..].chars().next()?;
                    i += esc.len_utf8();
                    continue;
                }
                i += ch.len_utf8();
            }
            if !closed {
                return None;
            }
            tokens.push(JsToken::Punct('`'));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            tokens.push(JsToken::Ident(&text[start..i]));
            continue;
        }
        let ch = text[i..].chars().next()?;
        tokens.push(JsToken::Punct(ch));
        i += ch.len_utf8();
    }
    Some(tokens)
}

fn is_safe_js_specifier(
    container_path: &str,
    container_root: &str,
    manifests: &BTreeSet<&str>,
    spec: &str,
) -> bool {
    if matches!(
        spec,
        "node:test"
            | "node:assert"
            | "node:assert/strict"
            | "node:util"
            | "node:path"
            | "node:url"
            | "node:crypto"
            | "node:timers"
            | "node:timers/promises"
            | "node:events"
            | "node:stream"
            | "node:buffer"
    ) {
        return true;
    }
    if !(spec.starts_with("./") || spec.starts_with("../")) || spec.contains(['?', '#']) {
        return false;
    }
    let dir = container_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let Some(resolved) = resolve_local_root(dir, spec) else {
        return false;
    };
    package_root(manifests, &resolved) == container_root
}

/// Returns `true` when `text` contains a JS/TS import or re-export whose target cannot be proven
/// to stay inside `container_root` (or a safe side-effect-free `node:*` test built-in).
fn has_unverified_js_import(
    container_path: &str,
    container_root: &str,
    manifests: &BTreeSet<&str>,
    text: &str,
) -> bool {
    let Some(tokens) = lex_js_tokens(text) else {
        return true;
    };
    let mut i = 0;
    while i < tokens.len() {
        let prev_is_dot = i > 0 && tokens[i - 1] == JsToken::Punct('.');
        if !prev_is_dot && tokens[i] == JsToken::Ident("import") {
            let mut j = i + 1;
            if matches!(tokens.get(j), Some(JsToken::Ident("type")))
                && !matches!(tokens.get(j + 1), Some(JsToken::Ident("from")))
            {
                j += 1;
            }
            match tokens.get(j) {
                Some(JsToken::Str(spec)) => {
                    if !is_safe_js_specifier(container_path, container_root, manifests, spec) {
                        return true;
                    }
                    i = j + 1;
                    continue;
                }
                Some(JsToken::Punct('(' | '.')) | None => return true,
                _ => {
                    let mut found_from = false;
                    while j < tokens.len() {
                        if tokens[j] == JsToken::Punct(';') {
                            break;
                        }
                        if tokens[j] == JsToken::Ident("from") {
                            let Some(JsToken::Str(spec)) = tokens.get(j + 1) else {
                                return true;
                            };
                            if !is_safe_js_specifier(
                                container_path,
                                container_root,
                                manifests,
                                spec,
                            ) {
                                return true;
                            }
                            found_from = true;
                            i = j + 2;
                            break;
                        }
                        j += 1;
                    }
                    if !found_from {
                        return true;
                    }
                    continue;
                }
            }
        }
        if !prev_is_dot && tokens[i] == JsToken::Ident("export") {
            let mut j = i + 1;
            if matches!(tokens.get(j), Some(JsToken::Ident("type"))) {
                j += 1;
            }
            match tokens.get(j) {
                Some(JsToken::Punct('*')) => {
                    j += 1;
                    if matches!(tokens.get(j), Some(JsToken::Ident("as"))) {
                        j += 2;
                    }
                    if tokens.get(j) != Some(&JsToken::Ident("from")) {
                        return true;
                    }
                    let Some(JsToken::Str(spec)) = tokens.get(j + 1) else {
                        return true;
                    };
                    if !is_safe_js_specifier(container_path, container_root, manifests, spec) {
                        return true;
                    }
                    i = j + 2;
                    continue;
                }
                Some(JsToken::Punct('{')) => {
                    let mut depth = 1usize;
                    j += 1;
                    while j < tokens.len() && depth > 0 {
                        match tokens[j] {
                            JsToken::Punct('{') => depth += 1,
                            JsToken::Punct('}') => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    if tokens.get(j) == Some(&JsToken::Ident("from")) {
                        let Some(JsToken::Str(spec)) = tokens.get(j + 1) else {
                            return true;
                        };
                        if !is_safe_js_specifier(container_path, container_root, manifests, spec) {
                            return true;
                        }
                        i = j + 2;
                        continue;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

impl CommitPreconditions {
    /// Checks the tested receipt against the exact commit selected under the Phase 2 lock.
    ///
    /// # Errors
    /// Refuses a moved head when the intervening history cannot be certified.
    pub fn check_with_store(
        &self,
        store: &dyn ObjectStore,
        head: &sace_model::Commit,
    ) -> Result<(), PreconditionFailed> {
        if let (Some(tested), Some(impact)) = (&self.required_tested_snapshot, &self.tested_impact)
        {
            return if impact.covers_head(store, tested, head) {
                Ok(())
            } else {
                Err(PreconditionFailed::TestedSnapshotMoved {
                    tested_snapshot: tested.clone(),
                    head_snapshot: head.snapshot_id.clone(),
                    head_commit: head.commit_id.clone(),
                })
            };
        }
        self.check(&head.commit_id, &head.snapshot_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_engine::{CommitEngine, MemoryStore};
    use sace_model::{Commit, Contract};

    fn make_symbol(id: &str, container: &str, name: &str, body: &str, rank: u64) -> SymbolVersion {
        SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: container.into(),
            parent_id: None,
            visibility: "public".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("rust", ""),
            refs: BTreeSet::new(),
            order_rank: rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        }
    }

    fn make_container(id: &str, path: &str, language: &str, members: Vec<&str>) -> Container {
        let mut container = Container::new(id, language, "file", path, false);
        container.members = members.into_iter().map(str::to_owned).collect();
        container.rehash();
        container
    }

    fn capture_on_snapshot(mut snap: Snapshot, touched_container: &str) -> Option<TestedImpact> {
        let mut store = MemoryStore::new();
        snap.snapshot_id = "test-snap".into();
        let snap_id = store.put_snapshot(snap).expect("put snapshot");
        let commit = Commit::new(vec![], snap_id, "test", 0, BTreeSet::new());
        store.put_commit(commit.clone()).expect("put commit");
        store
            .cas_ref("main", None, commit.commit_id)
            .expect("cas ref");
        let mut engine = CommitEngine::new(2);
        let tx_id = engine
            .begin_tx(&mut store, "agent", "main")
            .expect("begin tx");
        let mut tx = engine.active_tx(tx_id).expect("tx").clone();
        tx.order_touched.insert(touched_container.into());
        TestedImpact::capture(&store, &tx)
    }

    #[test]
    fn external_imports_with_std_fs_fail_closed() {
        let mut snap = Snapshot::default();
        let mut c = make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]);
        c.external_imports
            .push("use std::fs::read_to_string;".into());
        snap.containers.insert("ctr_a".into(), c);
        snap.symbols.insert(
            "sym_a".into(),
            make_symbol(
                "sym_a",
                "ctr_a",
                "t",
                "fn t() { let _ = read_to_string(\"../b/src/lib.rs\"); }",
                1,
            ),
        );
        assert!(capture_on_snapshot(snap, "ctr_a").is_none());
    }

    #[test]
    fn bracket_include_str_macro_fails_closed() {
        let mut snap = Snapshot::default();
        snap.containers.insert(
            "ctr_a".into(),
            make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
        );
        snap.symbols.insert(
            "sym_a".into(),
            make_symbol(
                "sym_a",
                "ctr_a",
                "S",
                "const S: &str = include_str![\"../b/src/lib.rs\"];",
                1,
            ),
        );
        assert!(capture_on_snapshot(snap, "ctr_a").is_none());
    }

    #[test]
    fn cargo_patch_and_custom_build_script_fail_closed() {
        let mut snap = Snapshot::default();
        snap.containers.insert(
            "ctr_root".into(),
            make_container("ctr_root", "Cargo.toml", "toml", vec!["sym_root"]),
        );
        snap.symbols.insert(
            "sym_root".into(),
            make_symbol(
                "sym_root",
                "ctr_root",
                "[workspace]",
                "[workspace]\nmembers = [\"a\", \"b\"]\n[patch.crates-io]\nb = { path = \"b\" }",
                1,
            ),
        );
        snap.containers.insert(
            "ctr_a".into(),
            make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
        );
        snap.symbols.insert(
            "sym_a".into(),
            make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
        );
        assert!(capture_on_snapshot(snap, "ctr_a").is_none());

        let mut custom_build = Snapshot::default();
        custom_build.containers.insert(
            "ctr_m".into(),
            make_container("ctr_m", "a/Cargo.toml", "toml", vec!["sym_m"]),
        );
        custom_build.symbols.insert(
            "sym_m".into(),
            make_symbol(
                "sym_m",
                "ctr_m",
                "[package]",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nbuild = \"custom_build.rs\"",
                1,
            ),
        );
        custom_build.containers.insert(
            "ctr_a".into(),
            make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
        );
        custom_build.symbols.insert(
            "sym_a".into(),
            make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
        );
        assert!(capture_on_snapshot(custom_build, "ctr_a").is_none());
    }

    #[test]
    fn cargo_manifest_members_are_sorted_by_order_rank_before_parsing() {
        let mut snap = Snapshot::default();
        // Deliberately store members out of order in `container.members`:
        snap.containers.insert(
            "ctr_a_toml".into(),
            make_container(
                "ctr_a_toml",
                "a/Cargo.toml",
                "toml",
                vec!["sym_deps", "sym_pkg"],
            ),
        );
        snap.symbols.insert(
            "sym_pkg".into(),
            make_symbol(
                "sym_pkg",
                "ctr_a_toml",
                "[package]",
                "[package]\nname = \"a\"",
                1,
            ),
        );
        snap.symbols.insert(
            "sym_deps".into(),
            make_symbol(
                "sym_deps",
                "ctr_a_toml",
                "[dependencies]",
                "[dependencies]\nb = { path = \"../b\" }",
                2,
            ),
        );
        snap.containers.insert(
            "ctr_b_toml".into(),
            make_container("ctr_b_toml", "b/Cargo.toml", "toml", vec!["sym_b_pkg"]),
        );
        snap.symbols.insert(
            "sym_b_pkg".into(),
            make_symbol(
                "sym_b_pkg",
                "ctr_b_toml",
                "[package]",
                "[package]\nname = \"b\"",
                1,
            ),
        );
        snap.containers.insert(
            "ctr_a".into(),
            make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
        );
        snap.symbols.insert(
            "sym_a".into(),
            make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
        );
        snap.containers.insert(
            "ctr_b".into(),
            make_container("ctr_b", "b/src/lib.rs", "rust", vec!["sym_b"]),
        );
        snap.symbols.insert(
            "sym_b".into(),
            make_symbol("sym_b", "ctr_b", "g", "pub fn g() {}", 1),
        );
        let impact = capture_on_snapshot(snap, "ctr_a").expect("capture");
        assert!(impact.roots.contains("a"));
        assert!(impact.roots.contains("b"));
    }

    #[test]
    fn js_cross_package_side_effect_and_bare_workspace_imports_fail_closed() {
        let make_js_snap = |import_line: &str| {
            let mut snap = Snapshot::default();
            snap.containers.insert(
                "ctr_pkg_a".into(),
                make_container("ctr_pkg_a", "pkg-a/package.json", "json", vec![]),
            );
            snap.containers.insert(
                "ctr_pkg_b".into(),
                make_container("ctr_pkg_b", "pkg-b/package.json", "json", vec![]),
            );
            snap.containers.insert(
                "ctr_test".into(),
                make_container("ctr_test", "pkg-a/test.mjs", "typescript", vec!["sym_imp"]),
            );
            snap.symbols.insert(
                "sym_imp".into(),
                make_symbol("sym_imp", "ctr_test", "imp", import_line, 1),
            );
            snap.containers.insert(
                "ctr_b".into(),
                make_container("ctr_b", "pkg-b/setup.mjs", "typescript", vec!["sym_b"]),
            );
            snap.symbols.insert(
                "sym_b".into(),
                make_symbol("sym_b", "ctr_b", "setup", "globalThis.FLAG = 1;", 1),
            );
            snap
        };

        // Side-effect import crossing package boundary must fail closed.
        assert!(
            capture_on_snapshot(make_js_snap("import '../pkg-b/setup.mjs';"), "ctr_test").is_none()
        );
        // Bare workspace package import must fail closed.
        assert!(
            capture_on_snapshot(make_js_snap("import { value } from '@org/b';"), "ctr_test")
                .is_none()
        );
        // Re-export crossing package boundary must fail closed.
        assert!(
            capture_on_snapshot(
                make_js_snap("export * from '../pkg-b/setup.mjs';"),
                "ctr_test"
            )
            .is_none()
        );
        // Node fs import must fail closed.
        assert!(
            capture_on_snapshot(make_js_snap("import fs from 'node:fs';"), "ctr_test").is_none()
        );
        // Safe intra-package relative + node:test/assert imports succeed.
        let safe = make_js_snap(
            "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { add } from './math.mjs';",
        );
        let impact = capture_on_snapshot(safe, "ctr_test").expect("safe js capture");
        assert!(impact.roots.contains("pkg-a"));
        assert!(!impact.roots.contains("pkg-b"));
    }
}
