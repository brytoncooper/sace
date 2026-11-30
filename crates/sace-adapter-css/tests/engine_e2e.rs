//! `CommitEngine` integration tests for the stylesheet adapter: repository import with
//! byte-exact projection, concurrent edits of two rules in one file, syntax-error rejection at
//! the exact symbol and line, `create_symbol` placement, edge re-extraction on write and the
//! derived re-link of dependents when a `@keyframes` is renamed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_css::{CssAdapter, LANGUAGE};
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter, TxId,
};
use sace_model::{Diagnostic, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const APP_CSS: &str = "/* App styles */\n:root {\n  --brand: #0af;\n  --gap: 8px;\n}\n\n.btn {\n  color: var(--brand);\n  animation: pulse 2s infinite;\n}\n\n.card {\n  padding: var(--gap);\n}\n\n@keyframes pulse {\n  from { opacity: 1; }\n  to { opacity: 0.5; }\n}\n\n@media (min-width: 600px) {\n  .card { padding: calc(var(--gap) * 2); }\n}\n";
const THEME_SCSS: &str = "@use \"tokens\";\n\n// Buttons\n@mixin pill($r: 999px) {\n  border-radius: $r;\n}\n\n.chip {\n  @include pill;\n  color: tokens.$ink;\n}\n";
const TOKENS_SCSS: &str = "$ink: #111;\n";
const NAV_LESS: &str = "@nav-bg: #222;\n.nav {\n  background: @nav-bg; // dark\n}\n";
const LAYOUT_SASS: &str = "$w: 960px\n\n.wrap\n  max-width: $w\n  margin: 0 auto\n";

fn fixture_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("sace-css-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("styles")).unwrap();
    fs::create_dir_all(base.join("node_modules/lib")).unwrap();
    fs::write(base.join("styles/app.css"), APP_CSS).unwrap();
    fs::write(base.join("styles/theme.scss"), THEME_SCSS).unwrap();
    fs::write(base.join("styles/_tokens.scss"), TOKENS_SCSS).unwrap();
    fs::write(base.join("styles/nav.less"), NAV_LESS).unwrap();
    fs::write(base.join("styles/layout.sass"), LAYOUT_SASS).unwrap();
    fs::write(base.join("styles/ignored.css"), ".x { y: z; }\n").unwrap();
    fs::write(base.join(".gitignore"), "ignored.css\n").unwrap();
    fs::write(base.join("node_modules/lib/vendor.css"), ".v { w: x; }\n").unwrap();
    fs::write(base.join("README.md"), "# not a stylesheet\n").unwrap();
    base
}

/// The polyglot router as a server wires it: the adapter plus its four file extensions.
fn router() -> RouterAdapter {
    ["css", "scss", "sass", "less"].into_iter().fold(
        RouterAdapter::new().with(LANGUAGE, Box::new(CssAdapter::new())),
        |r, ext| r.with_extension(ext, LANGUAGE),
    )
}

struct Repo {
    dir: PathBuf,
    store: MemoryStore,
    engine: CommitEngine,
    adapter: Box<dyn LanguageAdapter>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn new(name: &str) -> Self {
        let dir = fixture_dir(name);
        let adapter: Box<dyn LanguageAdapter> = Box::new(router());
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            dir,
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn sym(&self, path: &str, display: &str) -> SymbolVersion {
        let head = self.head();
        head.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && head
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no symbol `{display}` in `{path}`"))
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    fn stage(&mut self, tx: TxId, path: &str, display: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, display);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {display}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.engine
            .stage_write(&self.store, self.adapter.as_ref(), tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self
            .engine
            .commit(&mut self.store, self.adapter.as_ref(), tx)
        {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    fn edit(
        &mut self,
        path: &str,
        display: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let tx = self.begin("agent");
        self.stage(tx, path, display, from, to);
        self.commit(tx)
    }

    fn create(&mut self, path: &str, body: &str) -> Result<SymbolVersion, Vec<Diagnostic>> {
        let parsed = self
            .adapter
            .parse_symbol_in_language(LANGUAGE, body)
            .unwrap();
        if !parsed.ok {
            let e = parsed.syntax_error.unwrap_or_default();
            panic!(
                "parse_symbol rejected {body:?}: line {} {}",
                e.line, e.message
            );
        }
        let head = self.head();
        let ctr = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap();
        let last = ctr
            .members
            .iter()
            .filter_map(|m| head.symbols.get(m))
            .filter(|s| s.alive)
            .max_by_key(|s| s.order_rank)
            .unwrap()
            .clone();
        let mut sv = last.clone();
        sv.symbol_id = format!("{}_new_{}", last.symbol_id, ctr.members.len());
        sv.kind = parsed.kind.unwrap();
        sv.display_name = parsed.display_name.unwrap();
        sv.body = body.to_string();
        sv.refs.clear();
        sv.order_rank = last.order_rank + 1024;
        sv.rehash();
        let tx = self.begin("agent");
        self.engine
            .stage_create_symbol(&self.store, self.adapter.as_ref(), tx, sv.clone(), None)
            .unwrap();
        self.commit(tx)?;
        Ok(self.head().symbols[&sv.symbol_id].clone())
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }

    fn ref_names(&self, sv: &SymbolVersion) -> BTreeSet<String> {
        let head = self.head();
        sv.refs
            .iter()
            .filter(|e| e.kind == EdgeKind::References)
            .filter_map(|e| head.symbols.get(&e.to))
            .map(|t| t.display_name.clone())
            .collect()
    }
}

#[test]
fn import_discovers_all_dialects_and_exports_byte_for_byte() {
    let repo = Repo::new("import");
    let head = repo.head();
    let paths: BTreeSet<&str> = head
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "styles/_tokens.scss",
            "styles/app.css",
            "styles/layout.sass",
            "styles/nav.less",
            "styles/theme.scss",
        ]),
        "gitignored, node_modules and non-stylesheet files are skipped"
    );
    for (path, text) in [
        ("styles/app.css", APP_CSS),
        ("styles/theme.scss", THEME_SCSS),
        ("styles/_tokens.scss", TOKENS_SCSS),
        ("styles/nav.less", NAV_LESS),
        ("styles/layout.sass", LAYOUT_SASS),
    ] {
        assert_eq!(repo.projected(path), text, "byte-for-byte export of {path}");
    }
    assert!(
        head.live_symbols()
            .all(|(_, s)| s.language == LANGUAGE && s.visibility == "public")
    );
    let btn = repo.sym("styles/app.css", ".btn");
    assert_eq!(
        repo.ref_names(&btn),
        BTreeSet::from([":root".to_string(), "@keyframes pulse".to_string()])
    );
    let chip = repo.sym("styles/theme.scss", ".chip");
    assert_eq!(
        repo.ref_names(&chip),
        BTreeSet::from(["$ink".to_string(), "@mixin pill".to_string()])
    );
    let nav = repo.sym("styles/nav.less", ".nav");
    assert_eq!(
        repo.ref_names(&nav),
        BTreeSet::from(["@nav-bg".to_string()])
    );
    let wrap = repo.sym("styles/layout.sass", ".wrap");
    assert_eq!(repo.ref_names(&wrap), BTreeSet::from(["$w".to_string()]));
    // `callers` (store reverse lookup) of the custom-property definer lists both rules.
    let root = repo.sym("styles/app.css", ":root");
    let head_id = repo.store.head_snapshot("main").unwrap().0.snapshot_id;
    let callers = repo
        .store
        .reverse_callers_in_snapshot(&head_id, &root.symbol_id)
        .unwrap();
    assert!(
        callers.contains(&btn.symbol_id)
            && callers.contains(&repo.sym("styles/app.css", ".card").symbol_id),
        "{callers:?}"
    );
}

#[test]
fn concurrent_edits_to_two_rules_of_one_file_both_land() {
    let mut repo = Repo::new("concurrent");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.stage(
        t1,
        "styles/app.css",
        ".btn",
        "color: var(--brand);",
        "color: var(--brand);\n  font-weight: 600;",
    );
    repo.stage(
        t2,
        "styles/app.css",
        ".card",
        "padding: var(--gap);",
        "padding: var(--gap);\n  border: 1px solid;",
    );
    repo.commit(t1).expect("first edit lands");
    repo.commit(t2)
        .expect("second concurrent edit of the same file lands with 0 conflicts");
    let text = repo.projected("styles/app.css");
    assert!(
        text.contains("font-weight: 600;") && text.contains("border: 1px solid;"),
        "{text}"
    );
    assert_eq!(
        text.len(),
        APP_CSS.len() + "\n  font-weight: 600;".len() + "\n  border: 1px solid;".len()
    );
    assert_eq!(
        text.replace("\n  font-weight: 600;", "")
            .replace("\n  border: 1px solid;", ""),
        APP_CSS
    );
}

#[test]
fn syntax_errors_are_rejected_at_the_exact_symbol_and_line() {
    let mut repo = Repo::new("syntax");
    let card = repo.sym("styles/app.css", ".card").symbol_id;
    // `.card` body: "\n.card {\n  padding: var(--gap);\n}\n" -> the declaration is body line 3.
    let err = repo
        .edit(
            "styles/app.css",
            ".card",
            "padding: var(--gap);",
            "padding var(--gap);",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == card
            && d.line == 3
            && d.message.contains("expected `property: value`")
            && d.message.contains("styles/app.css:13")),
        "{err:#?}"
    );
    let err = repo
        .edit("styles/app.css", ".card", "}\n", "\n")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == card && d.line == 2 && d.message.contains("unclosed block")),
        "{err:#?}"
    );
    let err = repo
        .edit("styles/app.css", ".card", "var(--gap)", "\"var(--gap)")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == card && d.line == 3 && d.message.contains("unclosed string")),
        "{err:#?}"
    );
    let err = repo
        .edit("styles/app.css", ".card", "padding", "/* padding")
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("unclosed comment")),
        "{err:#?}"
    );
    let err = repo
        .edit(
            "styles/theme.scss",
            ".chip",
            "@include pill;",
            "@include pill(;",
        )
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.message.contains("unclosed `(`") && d.line == 3),
        "{err:#?}"
    );
    let err = repo
        .edit(
            "styles/layout.sass",
            ".wrap",
            "margin: 0 auto",
            "margin: 0 auto;",
        )
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.message.contains("semicolons are not allowed") && d.line == 4),
        "{err:#?}"
    );
    // Nothing broken ever reached main.
    assert_eq!(repo.projected("styles/app.css"), APP_CSS);
    repo.edit(
        "styles/app.css",
        ".card",
        "padding: var(--gap);",
        "padding: 2px;",
    )
    .unwrap();
    assert!(
        repo.projected("styles/app.css")
            .contains(".card {\n  padding: 2px;\n}")
    );
}

#[test]
fn writes_re_extract_edges_and_contracts() {
    let mut repo = Repo::new("analysis");
    repo.edit(
        "styles/app.css",
        ".card",
        "padding: var(--gap);",
        "padding: var(--gap);\n  color: var(--brand);\n  animation-name: pulse;",
    )
    .unwrap();
    let card = repo.sym("styles/app.css", ".card");
    assert_eq!(
        repo.ref_names(&card),
        BTreeSet::from([":root".to_string(), "@keyframes pulse".to_string()])
    );
    repo.edit(
        "styles/app.css",
        ":root",
        "--gap: 8px;",
        "--gap: 8px;\n  --radius: 4px;",
    )
    .unwrap();
    assert!(
        repo.sym("styles/app.css", ":root")
            .contract
            .surface
            .contains("custom-property --radius")
    );
}

#[test]
fn renaming_keyframes_relinks_its_users() {
    let mut repo = Repo::new("rename");
    let pulse = repo.sym("styles/app.css", "@keyframes pulse").symbol_id;
    assert!(
        repo.sym("styles/app.css", ".btn")
            .refs
            .iter()
            .any(|e| e.to == pulse)
    );
    repo.edit(
        "styles/app.css",
        "@keyframes pulse",
        "@keyframes pulse",
        "@keyframes glow",
    )
    .unwrap();
    let btn = repo.sym("styles/app.css", ".btn");
    assert!(
        btn.refs.iter().all(|e| e.to != pulse),
        "stale edge dropped: {:?}",
        btn.refs
    );
    repo.edit("styles/app.css", ".btn", "pulse 2s", "glow 2s")
        .unwrap();
    assert!(
        repo.sym("styles/app.css", ".btn")
            .refs
            .iter()
            .any(|e| e.to == pulse)
    );
}

#[test]
fn create_symbol_places_a_new_rule_and_rejects_bad_ones() {
    let mut repo = Repo::new("create");
    let body = "\n.badge {\n  color: var(--brand);\n}\n";
    let parsed = repo
        .adapter
        .parse_symbol_in_language(LANGUAGE, body)
        .unwrap();
    assert!(parsed.ok);
    assert_eq!(parsed.kind.as_deref(), Some("rule"));
    let mut sv = repo.sym("styles/app.css", ".card");
    sv.symbol_id = "sym_css_styles_app_css__rule_badge".into();
    sv.display_name = parsed.display_name.unwrap();
    sv.kind = parsed.kind.unwrap();
    sv.body = body.into();
    sv.refs.clear();
    sv.order_rank += 1;
    sv.rehash();
    let tx = repo.begin("agent");
    repo.engine
        .stage_create_symbol(&repo.store, repo.adapter.as_ref(), tx, sv, None)
        .unwrap();
    repo.commit(tx).unwrap();
    let text = repo.projected("styles/app.css");
    assert!(
        text.contains(
            "padding: var(--gap);\n}\n\n.badge {\n  color: var(--brand);\n}\n\n@keyframes pulse"
        ),
        "{text}"
    );
    let badge = repo.sym("styles/app.css", ".badge");
    assert_eq!(
        repo.ref_names(&badge),
        BTreeSet::from([":root".to_string()])
    );
    let bad = repo
        .adapter
        .parse_symbol_in_language(LANGUAGE, ".x {\n  color: red;\n")
        .unwrap();
    assert!(!bad.ok && bad.syntax_error.unwrap().message.contains("unclosed block"));
}

#[test]
fn router_routes_every_stylesheet_extension() {
    let router = router();
    for p in ["a.css", "src/_b.scss", "c.less", "d.sass"] {
        assert_eq!(
            router.language_for_path(p).as_deref(),
            Some(LANGUAGE),
            "{p}"
        );
    }
    assert_eq!(router.language_for_path("src/lib.rs"), None);
    // The adapter itself also routes case-insensitively.
    assert_eq!(
        CssAdapter::new().language_for_path("UP.CSS").as_deref(),
        Some(LANGUAGE)
    );
    let dir = fixture_dir("router");
    let snap = router
        .import_files(
            dir.to_str().unwrap(),
            &["styles/app.css".into(), "styles/nav.less".into()],
        )
        .unwrap();
    assert_eq!(snap.containers.len(), 2);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn create_symbol_in_less_and_indented_sass_files() {
    let mut repo = Repo::new("create-dialects");
    let var = repo.create("styles/nav.less", "@nav-fg: #eee;\n").unwrap();
    assert_eq!(
        (var.kind.as_str(), var.display_name.as_str()),
        ("variable", "@nav-fg")
    );
    let mixin = repo
        .create(
            "styles/nav.less",
            ".rounded(@r: 4px) {\n  border-radius: @r;\n}\n",
        )
        .unwrap();
    assert_eq!(
        (mixin.kind.as_str(), mixin.display_name.as_str()),
        ("mixin", ".rounded()")
    );
    let user = repo
        .create(
            "styles/nav.less",
            ".tab {\n  .rounded(2px);\n  color: @nav-fg;\n}\n",
        )
        .unwrap();
    assert_eq!(
        repo.ref_names(&user),
        BTreeSet::from([".rounded()".to_string(), "@nav-fg".to_string()])
    );
    let icon = repo
        .create("styles/layout.sass", "\n.icon-#{$w}\n  width: $w\n")
        .unwrap();
    assert_eq!(
        (icon.kind.as_str(), icon.display_name.as_str()),
        ("rule", ".icon-#{$w}")
    );
    assert_eq!(repo.ref_names(&icon), BTreeSet::from(["$w".to_string()]));
    assert_eq!(
        repo.projected("styles/layout.sass"),
        format!("{LAYOUT_SASS}\n.icon-#{{$w}}\n  width: $w\n")
    );
    assert!(
        repo.projected("styles/nav.less")
            .ends_with(".tab {\n  .rounded(2px);\n  color: @nav-fg;\n}\n")
    );
    // Seeds of a Less body name its variables and mixins.
    let seeds = repo.adapter.analysis_seed_patterns(&user);
    assert!(
        seeds.contains(&"nav-fg".to_string()) && seeds.contains(&"rounded".to_string()),
        "{seeds:?}"
    );
}
