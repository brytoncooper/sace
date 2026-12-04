//! Hot-swappable [`LanguageAdapter`] slot: the live adapter router of one repo handle (its
//! commit guard and every compiler-pool worker) sits behind an [`AdapterSlot`], so a live adapter
//! promotion (`POST /v1/repos/{repo}/adapters`) replaces the router in place. Open MCP
//! transactions, durable leases, the writer connection and the event bus of the repo all survive;
//! a call already in flight finishes on the router it started with (it holds its own `Arc`).

use crate::{compiler_pool::ValidationActivity, scheduler::LaneScheduler};
use sace_engine::{
    CompatClass, ContainerMoveRequest, LanguageAdapter, MovePlan, ParsedSymbol, SoundnessMode,
    SplicePolicy, SymbolAnalysis,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// Interned adapter labels: [`LanguageAdapter::language`] returns `&str` borrowed from `&self`,
/// which a swappable slot cannot lend out of its lock. Labels are tiny language names (`python`,
/// `polyglot`, ...), interned once per distinct name for the life of the process.
static LABELS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

fn intern(label: &str) -> &'static str {
    let mut labels = LABELS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = labels.get(label) {
        return existing;
    }
    let leaked: &'static str = Box::leak(label.to_string().into_boxed_str());
    labels.insert(leaked);
    leaked
}

/// See the module docs.
pub struct AdapterSlot {
    inner: Arc<AdapterSlotInner>,
    validation: Option<ValidationActivity>,
    validation_scheduler: Option<Arc<LaneScheduler>>,
}

struct AdapterSlotInner {
    current: RwLock<Arc<dyn LanguageAdapter>>,
    label: RwLock<&'static str>,
}

impl std::fmt::Debug for AdapterSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterSlot")
            .field("language", &self.language())
            .finish_non_exhaustive()
    }
}

impl AdapterSlot {
    pub fn new(adapter: Arc<dyn LanguageAdapter>) -> Self {
        let label = intern(adapter.language());
        Self {
            inner: Arc::new(AdapterSlotInner {
                current: RwLock::new(adapter),
                label: RwLock::new(label),
            }),
            validation: None,
            validation_scheduler: None,
        }
    }

    pub(crate) fn tracked_validation(
        &self,
        validation: ValidationActivity,
        scheduler: Option<Arc<LaneScheduler>>,
    ) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            validation: Some(validation),
            validation_scheduler: scheduler,
        }
    }

    /// The adapter calls are routed to right now.
    pub fn current(&self) -> Arc<dyn LanguageAdapter> {
        Arc::clone(
            &self
                .inner
                .current
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Route every later call to `next`; returns the previous adapter (its sidecars exit once
    /// the last in-flight call holding it returns).
    pub fn swap(&self, next: Arc<dyn LanguageAdapter>) -> Arc<dyn LanguageAdapter> {
        let label = intern(next.language());
        let mut current = self
            .inner
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = std::mem::replace(&mut *current, next);
        *self
            .inner
            .label
            .write()
            .unwrap_or_else(PoisonError::into_inner) = label;
        previous
    }
}

impl LanguageAdapter for AdapterSlot {
    fn language(&self) -> &str {
        *self
            .inner
            .label
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.current().soundness_mode()
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.current().compute_derived_writes(snapshot, writes)
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.current().classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.current().impacted(snapshot, target)
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        self.current().validation_auxiliary_files()
    }

    fn known_validation_auxiliary_files(&self) -> Vec<String> {
        self.current().known_validation_auxiliary_files()
    }

    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        self.current()
            .validation_referenced_paths(snapshot, to_check)
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(
            overlay_snapshot,
            to_check,
            sace_engine::ValidationHints::default(),
        )
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: sace_engine::ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let _permit = self
            .validation_scheduler
            .as_ref()
            .map(|scheduler| {
                scheduler.try_admit_compile().map_err(|refused| {
                    vec![Diagnostic {
                        symbol_id: to_check.first().cloned().unwrap_or_default(),
                        line: 0,
                        message: refused.to_string(),
                        suggestion: None,
                    }]
                })
            })
            .transpose()?;
        let _active = self.validation.as_ref().map(ValidationActivity::enter);
        self.current()
            .validate_scoped_with_hints(overlay_snapshot, to_check, hints)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.current().project_container(snapshot, container_id)
    }

    fn splice_policy(&self, language: &str) -> SplicePolicy {
        self.current().splice_policy(language)
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.current().analyze_symbol(overlay_snapshot, symbol)
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        self.current()
            .analyze_symbol_with_doc(overlay_snapshot, symbol)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        self.current().parse_symbol(body)
    }

    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        self.current().parse_symbol_in_language(language, body)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.current().import_repo(repo_root)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.current().language_for_path(path)
    }

    fn finalize_contract(&self, symbol: &SymbolVersion, contract: &Contract) -> Contract {
        self.current().finalize_contract(symbol, contract)
    }

    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.current().analysis_seed_patterns(symbol)
    }

    fn local_analysis(
        &self,
        symbol: &SymbolVersion,
        container: &sace_model::Container,
    ) -> Option<sace_engine::LocalAnalysis> {
        self.current().local_analysis(symbol, container)
    }

    fn module_requests(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.current().module_requests(symbol)
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        self.current().link_partial_import(context, partial)
    }

    fn link_partial_import_at(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
        repo_root: Option<&std::path::Path>,
    ) -> Result<(), String> {
        self.current()
            .link_partial_import_at(context, partial, repo_root)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.current().import_files(repo_root, rel_paths)
    }

    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        self.current().plan_move_containers(snapshot, moves)
    }

    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        self.current()
            .rename_symbol_body(language, body, old_name, new_name, is_definition)
    }

    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        self.current().parse_in_memory(path, content)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        self.current().is_public(symbol)
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        self.current().is_test(symbol)
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        self.current().skipped_test_markers(symbol)
    }

    fn has_skipped_test(&self, symbol: &SymbolVersion) -> bool {
        self.current().has_skipped_test(symbol)
    }

    fn test_probe_markers(&self) -> Vec<String> {
        self.current().test_probe_markers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_engine::RouterAdapter;

    #[test]
    fn swap_routes_later_calls_and_relabels() {
        let empty: Arc<dyn LanguageAdapter> = Arc::new(RouterAdapter::new());
        let slot = AdapterSlot::new(Arc::clone(&empty));
        assert_eq!(slot.language(), "polyglot");
        assert_eq!(slot.language_for_path("db/schema.sql"), None);
        let sql: Arc<dyn LanguageAdapter> = Arc::new(
            RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new())),
        );
        let previous = slot.swap(sql);
        assert!(Arc::ptr_eq(&previous, &empty));
        assert_eq!(slot.language(), "sql");
        assert_eq!(
            slot.language_for_path("db/schema.sql").as_deref(),
            Some("sql")
        );
        assert_eq!(intern("sql"), intern("sql"));
    }

    /// The slot forwards the capability hooks to the current adapter: an in-memory parse and
    /// the adapter's own visibility vocabulary survive hot swapping.
    #[test]
    fn slot_forwards_parse_in_memory_and_source_conventions() {
        let sql: Arc<dyn LanguageAdapter> = Arc::new(
            RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new())),
        );
        let slot = AdapterSlot::new(Arc::clone(&sql));
        let text = "CREATE TABLE users (id INT);\n";
        let parsed = slot
            .parse_in_memory("db/schema.sql", text)
            .expect("in-memory parse");
        assert_eq!(
            parsed,
            sql.parse_in_memory("db/schema.sql", text).expect("direct")
        );
        let symbol = parsed.symbols.values().next().expect("one table").clone();
        assert_eq!(slot.is_public(&symbol), sql.is_public(&symbol));
        assert!(slot.is_public(&symbol), "{}", symbol.visibility);
        assert_eq!(slot.is_test(&symbol), sql.is_test(&symbol));
        assert_eq!(
            slot.skipped_test_markers(&symbol),
            sql.skipped_test_markers(&symbol)
        );
        assert_eq!(slot.test_probe_markers(), sql.test_probe_markers());
    }
}
