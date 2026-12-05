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
                        && container.members.iter().any(|id| {
                            snapshot.symbols.get(id).is_some_and(|symbol| {
                                symbol.alive
                                    && symbol.display_name == "[package]"
                                    && CargoManifest::parse(&symbol.body)
                                        .ok()
                                        .and_then(|manifest| manifest.package)
                                        .as_deref()
                                        == Some(*name)
                            })
                        })
                })
            }),
            ["node", "--test", path] => snapshot.containers.values().any(|container| {
                container.path_meta == *path && self.containers.contains(&container.container_id)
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
            if source_file(container) {
                packages
                    .entry(package_root(&manifests, &container.path_meta))
                    .or_default()
                    .push(id);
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
        let package_links = cargo_package_links(snapshot)?;
        let build_roots: BTreeSet<_> = snapshot
            .containers
            .values()
            .filter(|container| container.path_meta.rsplit('/').next() == Some("build.rs"))
            .map(|container| package_root(&manifests, &container.path_meta))
            .collect();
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

fn cargo_package_links(snapshot: &Snapshot) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let mut manifests = BTreeMap::new();
    for container in snapshot.containers.values() {
        let Some(root) = cargo_root(&container.path_meta) else {
            continue;
        };
        let mut text = String::new();
        for id in &container.members {
            let symbol = snapshot.symbols.get(id)?;
            if symbol.alive && symbol.parent_id.is_none() {
                text.push_str(&symbol.body);
                text.push('\n');
            }
        }
        manifests.insert(root, CargoManifest::parse(&text).ok()?);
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
    Some(links)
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

fn has_dynamic_impact(symbol: &SymbolVersion) -> bool {
    // Runtime loading and external file reads do not necessarily produce static graph edges.
    let body: String = symbol.body.chars().filter(|c| !c.is_whitespace()).collect();
    [
        "import(",
        "require(",
        "include!(",
        "include_str!(",
        "include_bytes!(",
        "include_bytes!{",
        "include_str!{",
        "include!{",
        "eval(",
        "readFile",
        "std::fs",
        "fs::",
        "File::open",
        "Command::new",
        "child_process",
    ]
    .iter()
    .any(|pattern| body.contains(pattern))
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
