mod files;
mod semantic;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use oxc_resolver::ResolverGeneric;
use sace_engine::CompatClass;
use sace_model::{
    ContainerId, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};

use self::files::{GraphFiles, module_resolver};
use self::semantic::{Module, Request, Target, Usage, analyze_module};

type Projection<'a> = dyn Fn(&Snapshot, &ContainerId) -> Result<ProjectedContainer, String> + 'a;

struct Index<'a> {
    snapshot: &'a Snapshot,
    project: &'a Projection<'a>,
    paths: BTreeMap<PathBuf, &'a ContainerId>,
    modules: RefCell<BTreeMap<PathBuf, Rc<Module>>>,
    value_resolver: ResolverGeneric<GraphFiles>,
    type_resolver: ResolverGeneric<GraphFiles>,
    root: PathBuf,
}

#[cfg(windows)]
fn resolver_root(root: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};

    // Oxc returns regular Windows paths even if the import root was canonicalized to
    // a verbatim path. Use the same spelling for the graph's file keys.
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return root;
    };
    let prefix = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut path = OsString::from(r"\\");
            path.push(server);
            path.push(r"\");
            path.push(share);
            path
        }
        _ => return root,
    };
    PathBuf::from(prefix).join(components.as_path())
}

impl<'a> Index<'a> {
    fn new(
        snapshot: &'a Snapshot,
        repo_root: Option<&Path>,
        configured_project: Option<&Path>,
        project: &'a Projection<'a>,
    ) -> Result<Self, String> {
        let root = std::path::absolute(repo_root.unwrap_or_else(|| Path::new(".")))
            .map_err(|error| format!("Cannot resolve TypeScript workspace root: {error}"))?;
        #[cfg(windows)]
        let root = resolver_root(root);
        let mut paths = BTreeMap::new();
        let mut known_files = BTreeSet::new();
        let mut configs = BTreeMap::new();
        for (id, container) in &snapshot.containers {
            let path = Path::new(&container.path_meta);
            known_files.insert(root.join(path));
            if container.language == crate::LANGUAGE {
                paths.insert(root.join(path), id);
            } else if path.extension().is_some_and(|ext| ext == "json")
                && let Ok(mut projected) = project(snapshot, id).or_else(|error| {
                    if container.language == sace_adapter_config::LANGUAGE {
                        sace_engine::LanguageAdapter::project_container(
                            &sace_adapter_config::ConfigAdapter::new(),
                            snapshot,
                            id,
                        )
                    } else {
                        Err(error)
                    }
                })
                && let Some(source) = projected.files.remove(&container.path_meta)
            {
                configs.insert(root.join(path), source);
            }
        }
        let files = GraphFiles::new(repo_root.map(|_| root.clone()), known_files, configs);
        let configured_project = configured_project.map(|path| root.join(path));
        let (value_resolver, type_resolver) = module_resolver(files, configured_project);
        Ok(Self {
            snapshot,
            project,
            paths,
            modules: RefCell::default(),
            value_resolver,
            type_resolver,
            root,
        })
    }

    fn module(&self, path: &Path) -> Result<Option<Rc<Module>>, String> {
        if let Some(module) = self.modules.borrow().get(path) {
            return Ok(Some(Rc::clone(module)));
        }
        let Some(id) = self.paths.get(path) else {
            return Ok(None);
        };
        let path_meta = &self.snapshot.containers[*id].path_meta;
        let mut projected = (self.project)(self.snapshot, id)?;
        let source = projected
            .files
            .remove(path_meta)
            .ok_or_else(|| format!("TypeScript projection is missing {path_meta}"))?;
        let maps = projected.maps.remove(path_meta).unwrap_or_default();
        let module = Rc::new(analyze_module(path_meta, &source, maps)?);
        self.modules
            .borrow_mut()
            .insert(path.to_path_buf(), Rc::clone(&module));
        Ok(Some(module))
    }

    fn module_path(&self, from: &Path, specifier: &str, is_type: bool) -> ResolvedModule {
        let resolver = if is_type {
            &self.type_resolver
        } else {
            &self.value_resolver
        };
        match resolver.resolve_file(from, specifier) {
            Ok(resolution) => {
                let path = resolution.into_path_buf();
                if self.paths.contains_key(&path) {
                    ResolvedModule::Graph(path)
                } else {
                    ResolvedModule::External
                }
            }
            Err(_)
                if specifier.starts_with("./")
                    || specifier.starts_with("../")
                    || specifier.starts_with('#') =>
            {
                ResolvedModule::Missing
            }
            Err(_) => ResolvedModule::External,
        }
    }

    fn targets(
        &self,
        path: PathBuf,
        names: Vec<String>,
        is_type: bool,
    ) -> Result<(BTreeSet<(SymbolId, bool)>, bool), String> {
        let mut pending = vec![(path, names)];
        let mut seen = BTreeSet::new();
        let mut targets = BTreeSet::new();
        let mut has_external = false;
        while let Some((path, names)) = pending.pop() {
            if !seen.insert((path.clone(), names.clone())) {
                continue;
            }
            let Some(module) = self.module(&path)? else {
                continue;
            };
            let mut follow =
                |specifier: &str, names| match self.module_path(&path, specifier, is_type) {
                    ResolvedModule::Graph(next) => pending.push((next, names)),
                    ResolvedModule::External => has_external = true,
                    ResolvedModule::Missing => {}
                };
            let Some((name, rest)) = names.split_first() else {
                for specifier in &module.stars {
                    follow(specifier, Vec::new());
                }
                pending.extend(
                    module
                        .exports
                        .keys()
                        .map(|key| (path.clone(), vec![key.clone()])),
                );
                continue;
            };
            match module.exports.get(name) {
                Some(Target::Symbol(symbol)) => {
                    targets.insert((symbol.clone(), rest.is_empty()));
                }
                Some(Target::Import(import)) => {
                    let names = import.names.iter().chain(rest).cloned().collect();
                    follow(&import.specifier, names);
                }
                None if name != "default" => {
                    for specifier in &module.stars {
                        follow(specifier, names.clone());
                    }
                }
                None => {}
            }
        }
        Ok((targets, has_external))
    }

    fn use_edges(
        &self,
        owner: &SymbolId,
        path: &Path,
        usage: &Usage,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), String> {
        match &usage.target {
            Target::Symbol(to) if to != owner => {
                edges.insert(DependencyEdge {
                    to: to.clone(),
                    kind: usage.kind.clone(),
                });
            }
            Target::Symbol(_) => {}
            Target::Import(Request { specifier, names }) => {
                let is_type = usage.kind == EdgeKind::TypeRef;
                let (targets, has_external) = match self.module_path(path, specifier, is_type) {
                    ResolvedModule::Graph(next) => self.targets(next, names.clone(), is_type)?,
                    ResolvedModule::External => return Ok(()),
                    ResolvedModule::Missing => (BTreeSet::new(), false),
                };
                if targets.is_empty() && !has_external && !names.is_empty() {
                    let name = names.first().map_or("*", String::as_str);
                    edges.insert(DependencyEdge {
                        to: format!("{specifier}#{name}"),
                        kind: EdgeKind::Unresolved,
                    });
                }
                for (to, direct) in targets {
                    if &to != owner {
                        let kind = if !direct && usage.kind == EdgeKind::Calls {
                            EdgeKind::References
                        } else {
                            usage.kind.clone()
                        };
                        edges.insert(DependencyEdge { to, kind });
                    }
                }
            }
        }
        Ok(())
    }

    fn edges(&self, path: &Path, owner: &SymbolId) -> Result<BTreeSet<DependencyEdge>, String> {
        let mut edges = BTreeSet::new();
        if let Some(module) = self.module(path)?
            && let Some(uses) = module.uses.get(owner)
        {
            for usage in uses {
                self.use_edges(owner, path, usage, &mut edges)?;
            }
        }
        Ok(edges)
    }
}

/// Link semantic references after extraction has assigned IDs to every source declaration.
pub(crate) fn link_snapshot(
    snapshot: &mut Snapshot,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<(), String> {
    let index = Index::new(snapshot, repo_root, configured_project, project)?;
    let edges = import_edges(&index, snapshot)?;
    apply_import_edges(snapshot, edges);
    Ok(())
}

pub(crate) fn link_partial(
    context: &Snapshot,
    partial: &mut Snapshot,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<(), String> {
    let mut view = context.clone();
    let replaced_paths: BTreeSet<&str> = partial
        .containers
        .values()
        .map(|container| container.path_meta.as_str())
        .collect();
    view.containers.retain(|id, container| {
        !partial.containers.contains_key(id)
            && !replaced_paths.contains(container.path_meta.as_str())
    });
    view.symbols
        .retain(|_, symbol| view.containers.contains_key(&symbol.container_id));
    view.containers.extend(partial.containers.clone());
    view.symbols.extend(partial.symbols.clone());

    let index = Index::new(&view, repo_root, configured_project, project)?;
    let edges = import_edges(&index, partial)?;
    apply_import_edges(partial, edges);
    Ok(())
}

fn import_edges(
    index: &Index<'_>,
    owners: &Snapshot,
) -> Result<BTreeMap<SymbolId, BTreeSet<DependencyEdge>>, String> {
    let mut edges = BTreeMap::new();
    for (id, symbol) in owners
        .live_symbols()
        .filter(|(_, symbol)| symbol.language == crate::LANGUAGE)
    {
        if let Some(container) = owners.containers.get(&symbol.container_id) {
            let linked = index.edges(&index.root.join(&container.path_meta), id)?;
            edges.insert(id.clone(), linked);
        }
    }
    Ok(edges)
}

fn apply_import_edges(
    snapshot: &mut Snapshot,
    edges: BTreeMap<SymbolId, BTreeSet<DependencyEdge>>,
) {
    for (id, refs) in edges {
        if let Some(symbol) = snapshot.symbols.get_mut(&id) {
            symbol.refs = refs;
        }
    }
}

/// Reanalyze one staged symbol with its whole module and the same live export graph as import.
pub(crate) fn symbol_edges(
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<BTreeSet<DependencyEdge>, String> {
    let container = snapshot
        .containers
        .get(&symbol.container_id)
        .ok_or_else(|| format!("TypeScript container {} is missing", symbol.container_id))?;
    let index = Index::new(snapshot, repo_root, configured_project, project)?;
    let path = index.root.join(&container.path_meta);
    if index
        .module(&path)?
        .is_some_and(|module| module.fatal_parse_error)
    {
        return Err(format!(
            "Cannot analyze TypeScript module {}",
            container.path_meta
        ));
    }
    index.edges(&path, &symbol.symbol_id)
}

/// Match the sidecar's conservative contract comparison until TS assignability is available.
pub(crate) fn classify_compat(old: &Contract, new: &Contract) -> CompatClass {
    if old.contract_hash == new.contract_hash {
        CompatClass::Identical
    } else {
        CompatClass::Breaking
    }
}

/// Direct dependents and structural children whose validity depends on the target.
pub(crate) fn impacted(snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
    snapshot
        .live_symbols()
        .filter(|(_, symbol)| {
            symbol.parent_id.as_ref() == Some(target)
                || symbol
                    .refs
                    .iter()
                    .any(|edge| &edge.to == target && edge.kind != EdgeKind::Unresolved)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

enum ResolvedModule {
    Graph(PathBuf),
    External,
    Missing,
}
