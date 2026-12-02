use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
use oxc_span::GetSpan;
use sace_adapter_html::lexer::Lexed;
use sace_adapter_html::{Dialect, Facts};
use sace_engine::{LanguageAdapter, SymbolAnalysis};
use sace_model::{
    Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolMapEntry,
    SymbolVersion,
};

use crate::identifiers::identifiers;
use crate::partition::parts;
use crate::script::{parse_program, source_type, span_range};
use crate::{BlockKind, SfcAdapter, SfcBlock, SfcDialect, markup, rename, scan_blocks};

#[derive(Debug, Default)]
struct SymbolLinks {
    declarations: BTreeSet<String>,
    references: BTreeSet<(String, EdgeKind)>,
    imports: Vec<Import>,
    classes: BTreeSet<String>,
    selectors: BTreeSet<String>,
}

#[derive(Debug)]
struct Import {
    specifier: String,
    bindings: BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct FileLinks {
    links: BTreeMap<SymbolId, SymbolLinks>,
    definitions: BTreeMap<String, BTreeSet<SymbolId>>,
}

struct LinkIndex<'a> {
    containers: BTreeMap<&'a str, &'a Container>,
    symbols: BTreeMap<&'a str, &'a SymbolVersion>,
    files: BTreeMap<&'a str, FileLinks>,
}

impl<'a> LinkIndex<'a> {
    fn new(adapter: &SfcAdapter, snapshots: &[&'a Snapshot]) -> Self {
        let mut index = Self {
            containers: BTreeMap::new(),
            symbols: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        for snapshot in snapshots {
            for (id, symbol) in &snapshot.symbols {
                index.symbols.insert(id.as_str(), symbol);
            }
            for container in snapshot.containers.values() {
                let path = container.path_meta.as_str();
                index.containers.insert(path, container);
                if let Some(dialect) =
                    SfcDialect::from_language(&container.language).or_else(|| {
                        (container.language == crate::LANGUAGE)
                            .then(|| SfcDialect::from_path(path))
                            .flatten()
                    })
                {
                    index
                        .files
                        .insert(path, file_links(adapter, snapshot, container, dialect));
                }
            }
        }
        index
    }

    fn edges(&self, path: &str, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
        let mut edges = BTreeSet::new();
        let Some(file) = self.files.get(path) else {
            return edges;
        };
        let Some(links) = file.links.get(&symbol.symbol_id) else {
            return edges;
        };
        for import in &links.imports {
            self.import_edges(path, import, None, EdgeKind::References, &mut edges);
        }
        for (name, kind) in &links.references {
            let name = if symbol.language == "svelte" && !name.starts_with("$$") {
                name.strip_prefix('$').unwrap_or(name)
            } else {
                name
            };
            let Some(candidates) = file.definitions.get(name) else {
                continue;
            };
            for id in candidates {
                let Some(target) = self.symbols.get(id.as_str()) else {
                    continue;
                };
                if !visible_from(symbol, target, kind) {
                    continue;
                }
                if *kind == EdgeKind::Instantiates
                    && let Some(imports) = file.links.get(id)
                {
                    for import in &imports.imports {
                        let imported = import.bindings.get(name).or_else(|| {
                            if symbol.language != "vue" {
                                return None;
                            }
                            import.bindings.iter().find_map(|(local, imported)| {
                                (rename::kebab_case(local) == name).then_some(imported)
                            })
                        });
                        if let Some(imported) = imported {
                            self.import_edges(
                                path,
                                import,
                                Some(imported),
                                kind.clone(),
                                &mut edges,
                            );
                        }
                    }
                }
                edges.insert(DependencyEdge {
                    to: id.clone(),
                    kind: kind.clone(),
                });
            }
        }
        if !links.classes.is_empty() {
            for (id, style) in &file.links {
                if !style.selectors.is_disjoint(&links.classes) {
                    edges.insert(DependencyEdge {
                        to: id.clone(),
                        kind: EdgeKind::References,
                    });
                }
            }
        }
        edges.retain(|edge| edge.to != symbol.symbol_id);
        edges
    }

    fn import_edges(
        &self,
        path: &str,
        import: &Import,
        imported: Option<&str>,
        kind: EdgeKind,
        edges: &mut BTreeSet<DependencyEdge>,
    ) {
        let Some(relative) = relative_import(path, &import.specifier) else {
            return;
        };
        let target = self.resolve(&relative);
        let Some(target) = target else {
            edges.insert(DependencyEdge {
                to: relative,
                kind: EdgeKind::Unresolved,
            });
            return;
        };
        let members: Vec<_> = target
            .members
            .iter()
            .filter_map(|id| self.symbols.get(id.as_str()).copied())
            .filter(|symbol| symbol.alive)
            .collect();
        let mut selected = false;
        let component = self.files.contains_key(target.path_meta.as_str());
        for member in &members {
            let matches_binding = imported.is_some_and(|name| name == member.display_name)
                || (imported.is_none()
                    && import
                        .bindings
                        .values()
                        .any(|name| name == &member.display_name));
            if matches_binding || (component && (component_face(member) || markup_symbol(member))) {
                edges.insert(DependencyEdge {
                    to: member.symbol_id.clone(),
                    kind: kind.clone(),
                });
                selected = true;
            }
        }
        if !selected
            && let Some(member) = members
                .iter()
                .find(|symbol| symbol.visibility == "exported")
                .or_else(|| members.first())
        {
            edges.insert(DependencyEdge {
                to: member.symbol_id.clone(),
                kind,
            });
        }
    }

    fn resolve(&self, path: &str) -> Option<&Container> {
        if let Some(container) = self.containers.get(path) {
            return Some(container);
        }
        for suffix in [
            ".vue",
            ".svelte",
            ".astro",
            ".ts",
            ".tsx",
            ".js",
            ".jsx",
            ".css",
            "/index.ts",
            "/index.js",
            "/index.astro",
        ] {
            if let Some(container) = self.containers.get(format!("{path}{suffix}").as_str()) {
                return Some(container);
            }
        }
        path.strip_suffix(".js")
            .and_then(|base| self.containers.get(format!("{base}.ts").as_str()).copied())
    }
}

fn file_links(
    adapter: &SfcAdapter,
    snapshot: &Snapshot,
    container: &Container,
    dialect: SfcDialect,
) -> FileLinks {
    let mut file = FileLinks::default();
    let Ok(projected) = adapter.project_container(snapshot, &container.container_id) else {
        return file;
    };
    let path = &container.path_meta;
    let (Some(source), Some(map)) = (projected.files.get(path), projected.maps.get(path)) else {
        return file;
    };
    let Ok(blocks) = scan_blocks(path, source) else {
        return file;
    };
    for block in &blocks {
        let content = &source[block.content.clone()];
        match block.kind {
            BlockKind::Script
            | BlockKind::ScriptSetup
            | BlockKind::ScriptModule
            | BlockKind::Frontmatter => {
                script_links(&mut file, map, block, content, dialect);
            }
            BlockKind::Template
                if Lexed::static_attr(&block.attributes, "lang")
                    .is_none_or(|lang| lang == "html") =>
            {
                template_links(&mut file, snapshot, map, source, block, dialect);
            }
            BlockKind::Style => {
                if let Some(links) = file.links_at(map, block.range.start) {
                    if let Some(style) =
                        symbol_at(map, block.range.start).and_then(|id| snapshot.symbols.get(id))
                    {
                        links
                            .selectors
                            .extend(selector_classes(&style.contract.surface));
                    }
                    if dialect == SfcDialect::Vue {
                        links.references.extend(
                            rename::css_bindings(content)
                                .into_iter()
                                .map(|reference| (reference.name, reference.kind)),
                        );
                    }
                }
            }
            _ => {}
        }
        if let Some(src) = Lexed::static_attr(&block.attributes, "src")
            && let Some(links) = file.links_at(map, block.range.start)
        {
            links.imports.push(Import {
                specifier: src.to_owned(),
                bindings: BTreeMap::new(),
            });
        }
    }
    for (id, links) in &file.links {
        for name in &links.declarations {
            file.definitions
                .entry(name.clone())
                .or_default()
                .insert(id.clone());
            if dialect == SfcDialect::Vue && name.starts_with(char::is_uppercase) {
                let kebab = rename::kebab_case(name);
                if kebab != *name {
                    file.definitions
                        .entry(kebab)
                        .or_default()
                        .insert(id.clone());
                }
            }
        }
    }
    file
}

impl FileLinks {
    fn links_at(&mut self, map: &[SymbolMapEntry], offset: usize) -> Option<&mut SymbolLinks> {
        let id = symbol_at(map, offset)?;
        Some(self.links.entry(id.clone()).or_default())
    }
}

fn symbol_at(map: &[SymbolMapEntry], offset: usize) -> Option<&SymbolId> {
    let index = map.partition_point(|item| item.end_byte <= offset);
    let entry = map.get(index)?;
    (entry.start_byte <= offset)
        .then_some(entry.symbol_id.as_ref())
        .flatten()
}

fn script_links(
    file: &mut FileLinks,
    map: &[SymbolMapEntry],
    block: &SfcBlock,
    content: &str,
    dialect: SfcDialect,
) {
    let allocator = Allocator::default();
    let mode = source_type(dialect, Lexed::static_attr(&block.attributes, "lang"));
    let Ok(program) = parse_program(
        &allocator,
        content,
        mode,
        block.kind == BlockKind::Frontmatter,
    ) else {
        return;
    };
    for identifier in identifiers(&program) {
        if let Some(links) = file.links_at(map, block.content.start + identifier.range.start) {
            if identifier.binding {
                links.declarations.insert(identifier.name);
            } else {
                links.references.insert((identifier.name, identifier.kind));
            }
        }
    }
    for statement in &program.body {
        let import = match statement {
            Statement::ImportDeclaration(import) => {
                let bindings = import
                    .specifiers
                    .iter()
                    .flatten()
                    .map(|specifier| match specifier {
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(default) => {
                            (default.local.name.to_string(), "default".to_owned())
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(namespace) => {
                            (namespace.local.name.to_string(), "*".to_owned())
                        }
                        ImportDeclarationSpecifier::ImportSpecifier(named) => (
                            named.local.name.to_string(),
                            named.imported.name().to_string(),
                        ),
                    })
                    .collect();
                Import {
                    specifier: import.source.value.to_string(),
                    bindings,
                }
            }
            Statement::ExportAllDeclaration(export) => Import {
                specifier: export.source.value.to_string(),
                bindings: BTreeMap::new(),
            },
            Statement::ExportFromDeclaration(export) => Import {
                specifier: export.source.value.to_string(),
                bindings: BTreeMap::new(),
            },
            _ => continue,
        };
        if let Some(links) = file.links_at(
            map,
            block.content.start + span_range(statement.span()).start,
        ) {
            links.imports.push(import);
        }
    }
}

fn selector_classes(surface: &str) -> BTreeSet<String> {
    surface
        .lines()
        .filter(|line| !line.starts_with("attribute "))
        .flat_map(|line| {
            line.match_indices('.').filter_map(move |(start, _)| {
                let suffix = &line[start + 1..];
                let len = suffix
                    .find(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '-' | '_'))
                    .unwrap_or(suffix.len());
                suffix
                    .get(..len)
                    .filter(|name| {
                        name.starts_with(|ch: char| ch.is_alphabetic() || matches!(ch, '-' | '_'))
                    })
                    .map(str::to_owned)
            })
        })
        .collect()
}

fn relative_import(from: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with("./") && !specifier.starts_with("../") {
        return None;
    }
    let mut components: Vec<&str> = from
        .rsplit_once('/')
        .map_or_else(Vec::new, |(parent, _)| parent.split('/').collect());
    let path = specifier.split(['?', '#']).next()?;
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            _ => components.push(component),
        }
    }
    Some(components.join("/"))
}

fn visible_from(from: &SymbolVersion, target: &SymbolVersion, edge: &EdgeKind) -> bool {
    let (source_section, _) = from.namespace.split_once(':').unwrap_or(("", ""));
    let (target_section, target_namespace) = target.namespace.split_once(':').unwrap_or(("", ""));
    let same_scope = source_section.is_empty() || source_section == target_section;
    let visible = same_scope
        || match source_section {
            "instance" => target_section == "module",
            "script_setup" => target_section == "script",
            "template" | "style" => target_section != "script" || from.language != "astro",
            _ => false,
        };
    visible && (target_namespace != "type" || *edge == EdgeKind::TypeRef)
}

fn component_face(symbol: &SymbolVersion) -> bool {
    matches!(
        symbol.kind.as_str(),
        "props"
            | "props_binding"
            | "vue_props"
            | "vue_emits"
            | "vue_model"
            | "vue_slots"
            | "vue_slot"
            | "vue_expose"
            | "vue_options"
    ) || symbol.display_name == "Props"
        || symbol.contract.surface.lines().any(|line| {
            line.starts_with("prop ") || line.starts_with("prop-type ") || line.starts_with("slot ")
        })
}

fn markup_symbol(symbol: &SymbolVersion) -> bool {
    matches!(
        symbol.kind.as_str(),
        "template" | "vue_template" | "markup" | "snippet"
    )
}

pub(crate) fn relink(adapter: &SfcAdapter, context: Option<&Snapshot>, snapshot: &mut Snapshot) {
    let updates: Vec<_> = {
        let snapshots: Vec<_> = context
            .into_iter()
            .chain(std::iter::once(&*snapshot))
            .collect();
        let index = LinkIndex::new(adapter, &snapshots);
        snapshot
            .live_symbols()
            .filter_map(|(id, symbol)| {
                let path = &snapshot.containers.get(&symbol.container_id)?.path_meta;
                Some((id.clone(), index.edges(path, symbol)))
            })
            .collect()
    };
    for (id, edges) in updates {
        if let Some(symbol) = snapshot.symbols.get_mut(&id) {
            symbol.refs = edges;
        }
    }
    snapshot.compute_id();
}

pub(crate) fn analyze(
    adapter: &SfcAdapter,
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
) -> Result<SymbolAnalysis, String> {
    let projected = adapter.project_container(snapshot, &symbol.container_id)?;
    let (path, source) = projected
        .files
        .iter()
        .next()
        .ok_or_else(|| "missing SFC projection".to_owned())?;
    let map = projected
        .maps
        .get(path)
        .ok_or_else(|| format!("missing source map for `{path}`"))?;
    let part = parts(path, source)?
        .into_iter()
        .filter(|part| symbol_at(map, part.significant) == Some(&symbol.symbol_id))
        .collect::<Vec<_>>();
    let [part] = part.as_slice() else {
        return Err(format!(
            "edit to `{}` must preserve exactly one SFC partition",
            symbol.display_name
        ));
    };
    let index = LinkIndex::new(adapter, &[snapshot]);
    Ok(SymbolAnalysis {
        refs: index.edges(path, symbol),
        contract: Contract::new(&symbol.language, &part.surface),
        doc: Some(part.doc.clone()),
    })
}

fn template_links(
    file: &mut FileLinks,
    snapshot: &Snapshot,
    map: &[SymbolMapEntry],
    source: &str,
    block: &SfcBlock,
    dialect: SfcDialect,
) {
    let range = &block.content;
    let start_index = map.partition_point(|entry| entry.end_byte <= range.start);
    for entry in map[start_index..]
        .iter()
        .take_while(|entry| entry.start_byte < range.end)
    {
        let Some(id) = &entry.symbol_id else { continue };
        let inner = range.start.max(entry.start_byte)..range.end.min(entry.end_byte);
        let facts = Facts::of(&source[inner], Dialect::Html);
        let links = file.links.entry(id.clone()).or_default();
        links.classes.extend(facts.classes);
        for url in facts.urls {
            if url.starts_with('.') {
                links.imports.push(Import {
                    specifier: url,
                    bindings: BTreeMap::new(),
                });
            }
        }
        if let Some(symbol) = snapshot
            .symbols
            .get(id)
            .filter(|symbol| symbol.kind == "snippet")
        {
            links.declarations.insert(symbol.display_name.clone());
        }
    }
    for reference in markup::uses(&source[range.clone()], dialect) {
        if let Some(links) = file.links_at(map, range.start + reference.range.start) {
            links.references.insert((reference.name, reference.kind));
        }
    }
}
