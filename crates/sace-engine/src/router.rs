//! Multi-language polyglot router: ONE [`LanguageAdapter`] over several per-language adapters,
//! so a single `sace-mcp` server and a single store manage TypeScript + Python + Rust (and any
//! future language) together, with cross-language contracts ([`crate::cross_lang`]) on top.
//!
//! Every call is routed by `SymbolVersion::language` / `Container::language`. Each child only
//! ever sees a sub-snapshot of ITS language (so `tsgo` never reads `.rs` files and `rustc` never
//! reads `.ts` files), with `CrossLangContract` edges stripped; the router adds those edges back
//! (`analyze_symbol`) and checks the contracts across the full polyglot snapshot
//! (`validate_scoped`). A symbol or container of an unregistered language fails closed.
//!
//! Pure: no I/O, deterministic `BTreeMap` routing.

use crate::adapter::{
    CompatClass, ContainerMoveRequest, LanguageAdapter, MovePlan, ParsedSymbol, SoundnessMode,
};
use crate::cross_lang;
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Default file-extension → language table used by `import_files` / `language_for_path`
/// (only languages that have a registered adapter are ever used).
const DEFAULT_EXTENSIONS: &[(&str, &str)] = &[
    ("ts", "typescript"),
    ("tsx", "typescript"),
    ("mts", "typescript"),
    ("cts", "typescript"),
    ("py", "python"),
    ("pyi", "python"),
    ("rs", "rust"),
    ("js", "javascript"),
    ("jsx", "javascript"),
    ("mjs", "javascript"),
    ("cjs", "javascript"),
    ("go", "go"),
    ("java", "java"),
    ("kt", "kotlin"),
    ("cs", "csharp"),
    ("php", "php"),
    ("md", "markdown"),
    ("mdc", "markdown"),
    ("css", "css"),
    ("scss", "css"),
    ("sass", "css"),
    ("less", "css"),
    ("html", "html"),
    ("htm", "html"),
    ("svg", "html"),
    ("json", "config"),
    ("jsonc", "config"),
    ("toml", "config"),
    ("yaml", "config"),
    ("yml", "config"),
    ("dockerfile", "config"),
    ("sh", "config"),
    ("bash", "config"),
    ("sql", "sql"),
];

struct Routed {
    adapter: Box<dyn LanguageAdapter>,
    mode: SoundnessMode,
}

/// See the module docs.
pub struct RouterAdapter {
    routes: BTreeMap<String, Routed>,
    extensions: BTreeMap<String, String>,
    label: String,
}

impl fmt::Debug for RouterAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let langs: BTreeMap<&str, SoundnessMode> = self
            .routes
            .iter()
            .map(|(l, r)| (l.as_str(), r.mode))
            .collect();
        f.debug_struct("RouterAdapter")
            .field("languages", &langs)
            .field("extensions", &self.extensions)
            .finish_non_exhaustive()
    }
}

impl Default for RouterAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl RouterAdapter {
    pub fn new() -> Self {
        Self {
            routes: BTreeMap::new(),
            extensions: DEFAULT_EXTENSIONS
                .iter()
                .map(|(e, l)| ((*e).to_string(), (*l).to_string()))
                .collect(),
            label: "polyglot".into(),
        }
    }

    /// Register `adapter` as the handler of `language` (the name symbols / containers carry),
    /// using the adapter's own soundness mode. Replaces any previous handler of `language`.
    pub fn register(&mut self, language: impl Into<String>, adapter: Box<dyn LanguageAdapter>) {
        let mode = adapter.soundness_mode();
        self.register_with_mode(language, adapter, mode);
    }

    /// [`Self::register`] with an explicit soundness mode for this route.
    pub fn register_with_mode(
        &mut self,
        language: impl Into<String>,
        adapter: Box<dyn LanguageAdapter>,
        mode: SoundnessMode,
    ) {
        self.routes
            .insert(language.into(), Routed { adapter, mode });
    }

    /// Builder form of [`Self::register`].
    pub fn with(mut self, language: impl Into<String>, adapter: Box<dyn LanguageAdapter>) -> Self {
        self.register(language, adapter);
        self
    }

    /// Map file extension `ext` (without the dot) to `language` for imports and new containers.
    pub fn with_extension(mut self, ext: impl Into<String>, language: impl Into<String>) -> Self {
        self.extensions.insert(ext.into(), language.into());
        self
    }

    /// Registered language names, sorted.
    pub fn languages(&self) -> Vec<&str> {
        self.routes.keys().map(String::as_str).collect()
    }

    /// The child adapter for `language`.
    pub fn adapter_for(&self, language: &str) -> Option<&dyn LanguageAdapter> {
        self.routes.get(language).map(|r| r.adapter.as_ref())
    }

    fn route(&self, language: &str) -> Result<&dyn LanguageAdapter, String> {
        self.adapter_for(language).ok_or_else(|| {
            format!(
                "no language adapter registered for `{language}` (registered: {})",
                self.languages().join(", ")
            )
        })
    }

    fn language_of_path(&self, path: &str) -> Option<&str> {
        let file = path.rsplit('/').next().unwrap_or(path);
        if file.ends_with(".blade.php") {
            return self.routes.contains_key("html").then_some("html");
        }
        if self.routes.contains_key("config")
            && (matches!(
                file,
                "Dockerfile"
                    | "Makefile"
                    | "GNUmakefile"
                    | ".env.example"
                    | ".gitignore"
                    | ".editorconfig"
            ) || file.starts_with("Dockerfile."))
        {
            return Some("config");
        }
        let (_, ext) = file.rsplit_once('.')?;
        let lang = self.extensions.get(ext)?;
        if self.routes.contains_key(lang) {
            return Some(lang.as_str());
        }
        if lang == "javascript" && self.routes.contains_key("typescript") {
            return Some("typescript");
        }
        None
    }

    /// The sub-snapshot a single-language child sees: only `language`'s containers and symbols,
    /// every `CrossLangContract` edge stripped (all intra-language refs kept intact).
    pub fn language_slice(snapshot: &Snapshot, language: &str) -> Snapshot {
        let containers = snapshot
            .containers
            .iter()
            .filter(|(_, c)| c.language == language)
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let symbols = snapshot
            .symbols
            .iter()
            .filter(|(_, sv)| sv.language == language)
            .map(|(id, sv)| (id.clone(), strip_contract_edges(sv)))
            .collect();
        Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        }
    }

    /// [`Self::language_slice`] without the copy when `snapshot` already IS that slice: every
    /// container and symbol is of `language` and no symbol carries a `CrossLangContract` edge or
    /// a schema suffix. A single-language closure slice (the common case) is then handed to the
    /// child by reference instead of being cloned on every `analyze_symbol` / `validate_scoped`
    /// / `compute_derived_writes` call.
    pub fn language_view<'a>(
        snapshot: &'a Snapshot,
        language: &str,
    ) -> std::borrow::Cow<'a, Snapshot> {
        let native = snapshot.containers.values().all(|c| c.language == language)
            && snapshot.symbols.values().all(|sv| {
                sv.language == language
                    && !sv.contract.surface.contains(cross_lang::SCHEMA_MARKER)
                    && sv
                        .refs
                        .iter()
                        .all(|e| e.kind != EdgeKind::CrossLangContract)
            });
        if native {
            std::borrow::Cow::Borrowed(snapshot)
        } else {
            std::borrow::Cow::Owned(Self::language_slice(snapshot, language))
        }
    }

    /// Merge per-language snapshots into one polyglot snapshot, rejecting any duplicate
    /// `container_id`, `symbol_id` or container `path_meta`; then link every cross-language
    /// contract and recompute `snapshot_id`.
    pub fn merge_language_snapshots(parts: Vec<(String, Snapshot)>) -> Result<Snapshot, String> {
        let mut merged = Snapshot::default();
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        for (lang, part) in parts {
            for (cid, c) in part.containers {
                if let Some(owner) = paths.insert(c.path_meta.clone(), lang.clone()) {
                    return Err(format!(
                        "polyglot import: path `{}` imported by both `{owner}` and `{lang}`",
                        c.path_meta
                    ));
                }
                if merged.containers.insert(cid.clone(), c).is_some() {
                    return Err(format!(
                        "polyglot import: duplicate container_id `{cid}` (from `{lang}`)"
                    ));
                }
            }
            for (sid, sv) in part.symbols {
                if merged.symbols.insert(sid.clone(), sv).is_some() {
                    return Err(format!(
                        "polyglot import: duplicate symbol_id `{sid}` (from `{lang}`)"
                    ));
                }
            }
        }
        cross_lang::link_all_contract_edges(&mut merged);
        merged.compute_id();
        Ok(merged)
    }
}

/// `sv` as its native adapter knows it: no `CrossLangContract` edges, no schema suffix on the
/// contract (`version_hash` is recomputed when the contract changes, like a native import).
fn strip_contract_edges(sv: &SymbolVersion) -> SymbolVersion {
    let has_edges = sv
        .refs
        .iter()
        .any(|e| e.kind == EdgeKind::CrossLangContract);
    let has_suffix = sv.contract.surface.contains(cross_lang::SCHEMA_MARKER);
    if !has_edges && !has_suffix {
        return sv.clone();
    }
    let mut out = sv.clone();
    out.refs.retain(|e| e.kind != EdgeKind::CrossLangContract);
    if has_suffix {
        out.contract = cross_lang::strip_schema_suffix(&sv.contract);
        out.rehash();
    }
    out
}

fn router_diag(symbol_id: &str, message: String) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line: 1,
        message,
        suggestion: Some(
            "register an adapter for this language (sace-mcp --adapter <lang>=<cmd>)".into(),
        ),
    }
}

impl LanguageAdapter for RouterAdapter {
    fn language(&self) -> &str {
        match self.routes.keys().next() {
            Some(only) if self.routes.len() == 1 => only,
            _ => &self.label,
        }
    }

    fn soundness_mode(&self) -> SoundnessMode {
        if !self.routes.is_empty()
            && self
                .routes
                .values()
                .all(|r| r.mode == SoundnessMode::StaticSound)
        {
            SoundnessMode::StaticSound
        } else {
            SoundnessMode::DynamicPartial
        }
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let mut by_lang: BTreeMap<&str, BTreeMap<SymbolId, SymbolVersion>> = BTreeMap::new();
        for (sid, sv) in writes {
            by_lang
                .entry(sv.language.as_str())
                .or_default()
                .insert(sid.clone(), strip_contract_edges(sv));
        }
        let mut out = BTreeMap::new();
        for (lang, lang_writes) in by_lang {
            if let Some(child) = self.adapter_for(lang) {
                let slice = Self::language_view(snapshot, lang);
                for (sid, mut derived) in child.compute_derived_writes(&slice, &lang_writes) {
                    // Derived writes keep the contract edges their stored version carries.
                    if let Some(prev) = writes.get(&sid).or_else(|| snapshot.symbols.get(&sid)) {
                        derived.refs.extend(
                            prev.refs
                                .iter()
                                .filter(|e| e.kind == EdgeKind::CrossLangContract)
                                .cloned(),
                        );
                    }
                    derived.contract =
                        cross_lang::contract_with_schema(&derived, &derived.contract);
                    derived.rehash();
                    out.insert(sid, derived);
                }
            }
        }
        out
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.language != new.language {
            return CompatClass::Breaking;
        }
        let (old_native, new_native) = (
            cross_lang::strip_schema_suffix(old),
            cross_lang::strip_schema_suffix(new),
        );
        let native = self
            .adapter_for(&old.language)
            .map_or(CompatClass::Unknown, |child| {
                child.classify_compat(&old_native, &new_native)
            });
        // Same native contract but a different cross-language schema: the wire shape changed.
        if native == CompatClass::Identical && old.contract_hash != new.contract_hash {
            CompatClass::Breaking
        } else {
            native
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        let mut out = cross_lang::contract_impacted(snapshot, target);
        let child = snapshot
            .symbols
            .get(target)
            .and_then(|t| self.adapter_for(&t.language).map(|c| (c, &t.language)));
        if let Some((child, lang)) = child {
            out.extend(child.impacted(&Self::language_view(snapshot, lang), target));
        } else {
            // Unknown language: conservative reverse-edge + structural-child scan.
            for (sid, sv) in snapshot.live_symbols() {
                if sv.parent_id.as_ref() == Some(target)
                    || sv
                        .refs
                        .iter()
                        .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
                {
                    out.insert(sid.clone());
                }
            }
        }
        out.remove(target);
        out
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut diags: Vec<Diagnostic> = Vec::new();
        let mut groups: BTreeMap<&str, BTreeSet<SymbolId>> = BTreeMap::new();
        for sid in to_check {
            let Some(sv) = overlay_snapshot.symbols.get(sid) else {
                continue;
            };
            if !self.routes.contains_key(&sv.language) {
                diags.push(router_diag(
                    sid,
                    format!(
                        "symbol language `{}` has no registered adapter (registered: {}); refusing to approve it unchecked",
                        sv.language,
                        self.languages().join(", ")
                    ),
                ));
                continue;
            }
            if sv.alive
                && let Some(ctr) = overlay_snapshot.containers.get(&sv.container_id)
                && ctr.language != sv.language
            {
                diags.push(router_diag(
                    sid,
                    format!(
                        "symbol language `{}` does not match its container `{}` language `{}`",
                        sv.language, ctr.container_id, ctr.language
                    ),
                ));
                continue;
            }
            groups
                .entry(sv.language.as_str())
                .or_default()
                .insert(sid.clone());
        }
        for (lang, ids) in groups {
            let Some(child) = self.adapter_for(lang) else {
                continue;
            };
            let slice = Self::language_view(overlay_snapshot, lang);
            if let Err(more) = child.validate_scoped(&slice, &ids) {
                diags.extend(more);
            }
        }
        if let Err(more) = cross_lang::validate_cross_lang_contracts(overlay_snapshot, to_check) {
            diags.extend(more);
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let child = self.route(&ctr.language)?;
        child.project_container(&Self::language_view(snapshot, &ctr.language), container_id)
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.analyze_symbol_with_doc(overlay_snapshot, symbol)
            .map(|a| (a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<crate::adapter::SymbolAnalysis, String> {
        let child = self.route(&symbol.language)?;
        let slice = Self::language_view(overlay_snapshot, &symbol.language);
        let mut analysis = child.analyze_symbol_with_doc(&slice, &strip_contract_edges(symbol))?;
        // Cross-language directives and boundary lines are scanned on the symbol as it will be
        // stored: with the doc and the contract the child just re-extracted from the body (a
        // stale doc or contract must never decide a binding).
        let stale_doc = analysis.doc.as_ref().filter(|d| **d != symbol.doc);
        let fresh: std::borrow::Cow<'_, SymbolVersion> =
            if stale_doc.is_some() || analysis.contract != symbol.contract {
                let mut s = symbol.clone();
                if let Some(doc) = stale_doc {
                    s.doc.clone_from(doc);
                }
                s.contract.clone_from(&analysis.contract);
                std::borrow::Cow::Owned(s)
            } else {
                std::borrow::Cow::Borrowed(symbol)
            };
        analysis
            .refs
            .retain(|e| e.kind != EdgeKind::CrossLangContract);
        analysis
            .refs
            .extend(cross_lang::extract_contract_edges(overlay_snapshot, &fresh));
        // Angular templates: from the child's FRESH refs (never the stored, pre-edit ones).
        let angular = cross_lang::angular::template_edges(overlay_snapshot, &analysis.refs);
        analysis.refs.extend(angular);
        analysis.contract = cross_lang::contract_with_schema(&fresh, &analysis.contract);
        Ok(analysis)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        match self.routes.values().next() {
            Some(only) if self.routes.len() == 1 => only.adapter.parse_symbol(body),
            _ => Err(format!(
                "polyglot router ({}) needs the target language: use parse_symbol_in_language",
                self.languages().join(", ")
            )),
        }
    }

    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        self.route(language)?
            .parse_symbol_in_language(language, body)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let mut parts = Vec::new();
        for (lang, r) in &self.routes {
            let part = r
                .adapter
                .import_repo(repo_root)
                .map_err(|e| format!("`{lang}` import_repo failed: {e}"))?;
            parts.push((lang.clone(), part));
        }
        Self::merge_language_snapshots(parts)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let mut by_lang: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for p in rel_paths {
            if let Some(lang) = self.language_of_path(p) {
                by_lang.entry(lang).or_default().push(p.clone());
            }
        }
        let mut parts = Vec::new();
        for (lang, paths) in by_lang {
            let part = self
                .route(lang)?
                .import_files(repo_root, &paths)
                .map_err(|e| format!("`{lang}` import_files failed: {e}"))?;
            parts.push((lang.to_string(), part));
        }
        Self::merge_language_snapshots(parts)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.language_of_path(path).map(ToString::to_string)
    }

    fn finalize_contract(&self, symbol: &SymbolVersion, contract: &Contract) -> Contract {
        let native = self.adapter_for(&symbol.language).map_or_else(
            || cross_lang::strip_schema_suffix(contract),
            |child| {
                child.finalize_contract(
                    &strip_contract_edges(symbol),
                    &cross_lang::strip_schema_suffix(contract),
                )
            },
        );
        cross_lang::contract_with_schema(symbol, &native)
    }

    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        let mut out = cross_lang::contract_peer_patterns(symbol);
        if let Some(child) = self.adapter_for(&symbol.language) {
            out.extend(child.analysis_seed_patterns(symbol));
        }
        out
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        // Resolve contract edges of the re-imported symbols against `context + partial` (the
        // partial wins), so a consumer whose producer was not re-imported keeps its edge.
        let mut view = context.clone();
        for (cid, c) in &partial.containers {
            view.containers.insert(cid.clone(), c.clone());
        }
        let reimported: BTreeSet<&ContainerId> = partial.containers.keys().collect();
        view.symbols
            .retain(|_, sv| !reimported.contains(&sv.container_id));
        for (sid, sv) in &partial.symbols {
            view.symbols.insert(sid.clone(), sv.clone());
        }
        let mut changed = false;
        for sv in partial.symbols.values_mut() {
            let mut edges = cross_lang::extract_contract_edges(&view, sv);
            edges.extend(cross_lang::angular::template_edges(&view, &sv.refs));
            let mut touched = cross_lang::set_contract_edges(sv, edges);
            let contract = cross_lang::contract_with_schema(sv, &sv.contract);
            if contract != sv.contract {
                sv.contract = contract;
                touched = true;
            }
            if touched {
                sv.rehash();
                changed = true;
            }
        }
        if changed {
            partial.compute_id();
        }
        Ok(())
    }

    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        self.route(language)?
            .rename_symbol_body(language, body, old_name, new_name, is_definition)
    }

    /// Routed by the language of the moved containers (a directory `from_path` counts every
    /// container under it): one bulk move never spans languages, and the child sees its whole
    /// language slice, since callers anywhere in that language may need rewriting.
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let language = move_language(snapshot, moves)?;
        self.route(&language)?
            .plan_move_containers(&Self::language_view(snapshot, &language), moves)
    }
}

/// The single language of every container a bulk move touches (`from_path` exact, else every
/// container under it as a directory prefix).
fn move_language(snapshot: &Snapshot, moves: &[ContainerMoveRequest]) -> Result<String, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: `moves` is empty".into());
    }
    let mut languages: BTreeSet<&str> = BTreeSet::new();
    for m in moves {
        let from = m.from_path.trim_start_matches("./").trim_end_matches('/');
        let dir = format!("{from}/");
        let mut found = false;
        for c in snapshot.containers.values() {
            if c.path_meta == from || c.path_meta.starts_with(&dir) {
                languages.insert(c.language.as_str());
                found = true;
            }
        }
        if !found {
            return Err(format!(
                "plan_move_containers: no container at or under `{}`",
                m.from_path
            ));
        }
    }
    match languages.len() {
        1 => Ok(languages.into_iter().next().unwrap_or_default().to_string()),
        _ => Err(format!(
            "plan_move_containers: one bulk move must stay in one language, got {}",
            languages.into_iter().collect::<Vec<_>>().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal stand-in child adapter: only its language name matters for routing.
    #[derive(Debug)]
    struct Named(&'static str);

    impl LanguageAdapter for Named {
        fn language(&self) -> &str {
            self.0
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _: &Snapshot,
            _: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
            CompatClass::Unknown
        }
        fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("unused".into())
        }
    }

    fn ctr_snapshot(paths: &[(&str, &str)]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (i, (path, lang)) in paths.iter().enumerate() {
            let cid = format!("ctr_{i}");
            snap.containers.insert(
                cid.clone(),
                sace_model::Container::new(cid, *lang, "module", *path, false),
            );
        }
        snap
    }

    fn mv(from: &str, to: &str) -> ContainerMoveRequest {
        ContainerMoveRequest {
            from_path: from.into(),
            to_path: to.into(),
        }
    }

    #[test]
    fn plan_move_containers_routes_by_language_and_fails_closed() {
        let router = RouterAdapter::new()
            .with("php", Box::new(Named("php")))
            .with("rust", Box::new(Named("rust")));
        let snap = ctr_snapshot(&[
            ("app/A.php", "php"),
            ("app/B.php", "php"),
            ("src/lib.rs", "rust"),
        ]);
        // Routed to the php child, whose default reports the capability as unsupported.
        let err = router
            .plan_move_containers(&snap, &[mv("app/A.php", "app/X/A.php")])
            .unwrap_err();
        assert!(
            err.contains("`php` does not support plan_move_containers"),
            "{err}"
        );
        let err = router
            .plan_move_containers(&snap, &[mv("app", "lib")])
            .unwrap_err();
        assert!(
            err.contains("`php` does not support"),
            "directory prefix: {err}"
        );
        let err = router
            .plan_move_containers(
                &snap,
                &[mv("app/A.php", "x/A.php"), mv("src/lib.rs", "x/lib.rs")],
            )
            .unwrap_err();
        assert!(err.contains("one language"), "{err}");
        let err = router
            .plan_move_containers(&snap, &[mv("nope/Z.php", "x/Z.php")])
            .unwrap_err();
        assert!(err.contains("no container"), "{err}");
        assert!(router.plan_move_containers(&snap, &[]).is_err());
    }

    #[test]
    fn md_and_mdc_route_to_markdown_only_when_registered() {
        let bare = RouterAdapter::new().with("rust", Box::new(Named("rust")));
        assert_eq!(bare.language_for_path("README.md"), None);
        let router = bare.with("markdown", Box::new(Named("markdown")));
        for path in [
            "README.md",
            "docs/ARCHITECTURE.md",
            ".cursor/rules/rust.mdc",
            "a.b/notes.md",
        ] {
            assert_eq!(
                router.language_for_path(path).as_deref(),
                Some("markdown"),
                "{path}"
            );
        }
        assert_eq!(
            router.language_for_path("src/lib.rs").as_deref(),
            Some("rust")
        );
        assert_eq!(router.language_for_path("notes.markdown"), None);
    }

    #[test]
    fn wave1_and_js_extensions_route_when_registered() {
        let router = RouterAdapter::new()
            .with("typescript", Box::new(Named("typescript")))
            .with("php", Box::new(Named("php")))
            .with("css", Box::new(Named("css")))
            .with("html", Box::new(Named("html")))
            .with("config", Box::new(Named("config")))
            .with("sql", Box::new(Named("sql")));
        for (path, expected) in [
            ("src/app.js", "typescript"),
            ("src/App.jsx", "typescript"),
            ("src/util.mjs", "typescript"),
            ("src/cjs.cjs", "typescript"),
            ("styles/main.css", "css"),
            ("styles/theme.scss", "css"),
            ("styles/base.sass", "css"),
            ("styles/vars.less", "css"),
            ("index.html", "html"),
            ("icon.svg", "html"),
            ("resources/views/home.blade.php", "html"),
            ("app/Models/User.php", "php"),
            ("Cargo.toml", "config"),
            ("package.json", "config"),
            (".github/workflows/ci.yml", "config"),
            ("Dockerfile", "config"),
            ("Makefile", "config"),
            ("migrations/001.sql", "sql"),
        ] {
            assert_eq!(
                router.language_for_path(path).as_deref(),
                Some(expected),
                "{path}"
            );
        }
        // Without `html` registered, `.blade.php` still stays unrouted (never sent to `php`).
        let php_only = RouterAdapter::new().with("php", Box::new(Named("php")));
        assert_eq!(
            php_only.language_for_path("resources/views/home.blade.php"),
            None
        );
    }
}
