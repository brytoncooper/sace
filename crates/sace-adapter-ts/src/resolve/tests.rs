use std::collections::BTreeMap;

use sace_engine::CompatClass;
use sace_model::{
    Container, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot, SymbolMapEntry,
    SymbolVersion,
};

use super::{classify_compat, impacted, link_snapshot, symbol_edges};

#[derive(Default)]
struct Fixture {
    snapshot: Snapshot,
    projected: BTreeMap<String, ProjectedContainer>,
}

impl Fixture {
    fn add(&mut self, path: &str, imports: &str, declarations: &[(&str, &str)]) {
        let language = if std::path::Path::new(path)
            .extension()
            .is_some_and(|ext| ext == "json")
        {
            "config"
        } else {
            crate::LANGUAGE
        };
        let mut container = Container::new(path, language, "module", path, true);
        let mut source = imports.to_owned();
        let mut entries = Vec::new();
        for (rank, (name, body)) in declarations.iter().enumerate() {
            let start_byte = source.len();
            source.push_str(body);
            source.push('\n');
            let symbol_id = (*name).to_owned();
            entries.push(SymbolMapEntry {
                start_byte,
                end_byte: source.len(),
                symbol_id: Some(symbol_id.clone()),
                line_offset: 0,
            });
            container.members.push(symbol_id.clone());
            self.snapshot.symbols.insert(
                symbol_id.clone(),
                SymbolVersion {
                    symbol_id,
                    alive: true,
                    language: language.to_owned(),
                    kind: "function".to_owned(),
                    display_name: (*name).to_owned(),
                    namespace: "value".to_owned(),
                    container_id: path.to_owned(),
                    parent_id: None,
                    visibility: "exported".to_owned(),
                    body: (*body).to_owned(),
                    doc: String::new(),
                    contract: Contract::new(language, *name),
                    refs: std::collections::BTreeSet::new(),
                    order_rank: rank as u64,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                },
            );
        }
        self.snapshot.containers.insert(path.to_owned(), container);
        self.projected.insert(
            path.to_owned(),
            ProjectedContainer {
                files: BTreeMap::from([(path.to_owned(), source)]),
                maps: BTreeMap::from([(path.to_owned(), entries)]),
            },
        );
    }

    fn link(&mut self) -> Result<(), String> {
        let projected = &self.projected;
        link_snapshot(&mut self.snapshot, None, None, &|_, id| {
            projected
                .get(id)
                .cloned()
                .ok_or_else(|| format!("Missing fixture {id}"))
        })
    }

    fn assert_edges(&self, from: &str, expected: &[(&str, EdgeKind)]) {
        let actual = &self.snapshot.symbols[from].refs;
        let expected = expected
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).to_owned(),
                kind: kind.clone(),
            })
            .collect();
        assert_eq!(actual, &expected, "{from}");
    }
}

#[test]
fn resolves_relative_calls_named_and_star_barrels_with_shadowing() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/dep.ts",
        "",
        &[
            ("origin", "export function origin() {}"),
            ("callback", "export function callback() {}"),
        ],
    );
    fixture.add(
        "src/barrel.ts",
        "export * from './loop';\nexport { origin as via, callback } from './dep.js';\n",
        &[],
    );
    fixture.add("src/loop.ts", "export * from './barrel';\n", &[]);
    fixture.add(
        "src/main.ts",
        "import { via, callback } from './loop';\n",
        &[
            ("caller", "export function caller() { ((via))(callback); }"),
            (
                "shadow",
                "export function shadow(via: () => void) { via(); }",
            ),
            ("local", "export function local() { caller(); }"),
        ],
    );
    fixture.link()?;
    fixture.assert_edges(
        "caller",
        &[
            ("origin", EdgeKind::Calls),
            ("callback", EdgeKind::References),
        ],
    );
    fixture.assert_edges("shadow", &[]);
    fixture.assert_edges("local", &[("caller", EdgeKind::Calls)]);
    let edges = symbol_edges(
        &fixture.snapshot,
        &fixture.snapshot.symbols["caller"],
        None,
        None,
        &|_, id| {
            fixture
                .projected
                .get(id)
                .cloned()
                .ok_or_else(|| format!("Missing fixture {id}"))
        },
    )?;
    assert_eq!(edges, fixture.snapshot.symbols["caller"].refs);
    Ok(())
}

#[test]
fn resolves_tsconfig_paths_base_url_and_package_exports() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":"./src","paths":{"@core/*":["core/*"]}}}"#,
        &[],
    );
    fixture.add(
        "package.json",
        r#"{"name":"fixture","exports":{"./public":{"import":"./src/core/dep.js"}}}"#,
        &[],
    );
    fixture.add(
        "src/core/dep.ts",
        "",
        &[
            ("work", "export function work() {}"),
            ("Input", "export interface Input {}"),
        ],
    );
    fixture.add("src/main.ts", "import * as ns from '@core/dep';\nimport { work as base } from 'core/dep';\nimport { work as pkg } from 'fixture/public';\n", &[
        ("viaPaths", "export function viaPaths(value: ns.Input) { ns.work(value); }"),
        ("viaBase", "export function viaBase() { base(); }"),
        ("viaPackage", "export function viaPackage() { pkg(); }"),
    ]);
    fixture.link()?;
    fixture.assert_edges(
        "viaPaths",
        &[("work", EdgeKind::Calls), ("Input", EdgeKind::TypeRef)],
    );
    fixture.assert_edges("viaBase", &[("work", EdgeKind::Calls)]);
    fixture.assert_edges("viaPackage", &[("work", EdgeKind::Calls)]);
    Ok(())
}

#[test]
fn classifies_contracts_and_reports_live_direct_impact() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "main.ts",
        "",
        &[
            ("target", "export function target() {}"),
            ("caller", "export function caller() { target(); }"),
            ("indirect", "export function indirect() { caller(); }"),
            ("child", "export function child() {}"),
            ("unresolved", "export function unresolved() {}"),
            ("dead", "export function dead() { target(); }"),
        ],
    );
    fixture.link()?;
    let target = String::from("target");
    if let Some(child) = fixture.snapshot.symbols.get_mut("child") {
        child.parent_id = Some(target.clone());
    }
    if let Some(unresolved) = fixture.snapshot.symbols.get_mut("unresolved") {
        unresolved.refs.insert(DependencyEdge {
            to: target.clone(),
            kind: EdgeKind::Unresolved,
        });
    }
    if let Some(dead) = fixture.snapshot.symbols.get_mut("dead") {
        dead.alive = false;
    }
    let expected = ["caller".to_owned(), "child".to_owned()]
        .into_iter()
        .collect();
    assert_eq!(impacted(&fixture.snapshot, &target), expected);
    let old = Contract::new(crate::LANGUAGE, "function target(): void");
    let new = Contract::new(crate::LANGUAGE, "function target(): number");
    assert!(matches!(
        classify_compat(&old, &old),
        CompatClass::Identical
    ));
    assert!(matches!(classify_compat(&old, &new), CompatClass::Breaking));
    Ok(())
}

#[test]
fn resolves_commonjs_exports_and_scoped_require() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/legacy.cjs",
        "",
        &[
            ("legacy", "function work() { return 42; }"),
            ("exports", "module.exports = { work };"),
        ],
    );
    fixture.add(
        "src/consumer.cjs",
        "const { work: local } = require('./legacy.cjs');\n",
        &[
            ("fromRequire", "function fromRequire() { return local(); }"),
            ("shadow", "function shadow(local) { return local(); }"),
        ],
    );
    fixture.link()?;
    fixture.assert_edges("fromRequire", &[("legacy", EdgeKind::Calls)]);
    fixture.assert_edges("shadow", &[]);
    Ok(())
}

#[test]
fn resolves_javascript_values_and_declaration_types_separately() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/dep.js",
        "",
        &[("implementation", "export function load() {}")],
    );
    fixture.add(
        "src/dep.d.ts",
        "",
        &[
            ("declaration", "export declare function load(): void;"),
            ("options", "export interface Options {}"),
        ],
    );
    fixture.add(
        "src/main.ts",
        "import { load, type Options } from './dep.js';\n",
        &[(
            "caller",
            "export function caller(opts: Options) { load(); }",
        )],
    );
    fixture.link()?;
    fixture.assert_edges(
        "caller",
        &[
            ("implementation", EdgeKind::Calls),
            ("options", EdgeKind::TypeRef),
        ],
    );
    Ok(())
}

#[test]
fn native_projection_and_symbol_edits_use_the_same_edges() -> Result<(), String> {
    use oxc_span::SourceType;

    let (dependency, declarations) = crate::project::build_file(
        "src/dependency.ts",
        "export function work() {}\n",
        SourceType::ts(),
    );
    let (caller, dependents) = crate::project::build_file(
        "src/caller.ts",
        "import { work } from './dependency';\nexport function run() { work(); }\n",
        SourceType::ts(),
    );
    let mut snapshot = Snapshot::from_maps(
        declarations
            .into_iter()
            .chain(dependents)
            .map(|symbol| (symbol.symbol_id.clone(), symbol))
            .collect(),
        [dependency, caller]
            .into_iter()
            .map(|container| (container.container_id.clone(), container))
            .collect(),
    );
    link_snapshot(&mut snapshot, None, None, &crate::project::project)?;
    let caller = snapshot
        .symbols
        .values_mut()
        .find(|symbol| symbol.display_name == "run")
        .ok_or("missing run symbol")?;
    assert_eq!(caller.refs.len(), 1);
    assert!(caller.refs.iter().any(|edge| edge.kind == EdgeKind::Calls));
    caller.body = caller.body.replace("work();", "return;");

    let id = caller.symbol_id.clone();
    let (refs, _) = sace_engine::LanguageAdapter::analyze_symbol(
        &crate::TsAdapter::default(),
        &snapshot,
        &snapshot.symbols[&id],
    )?;
    assert!(refs.is_empty());
    Ok(())
}
