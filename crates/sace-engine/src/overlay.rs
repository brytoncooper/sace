//! Shared container inventory for validation overlays.

use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::BTreeSet;

/// A container and its live symbols, in symbol ID order.
#[derive(Debug)]
pub struct OverlayContainer<'a> {
    pub id: &'a ContainerId,
    pub container: &'a Container,
    pub symbols: Vec<&'a SymbolVersion>,
}

impl OverlayContainer<'_> {
    /// Symbols whose diagnostics are attributable to the file as a whole.
    pub fn root_ids(&self, is_root: impl Fn(&SymbolVersion) -> bool) -> BTreeSet<SymbolId> {
        self.symbols
            .iter()
            .filter(|symbol| is_root(symbol))
            .map(|symbol| symbol.symbol_id.clone())
            .collect()
    }
}

/// Configs include tombstones so a checkout copy cannot resurrect a deleted config.
#[derive(Debug, Default)]
pub struct ContainerOverlay<'a> {
    pub configs: Vec<OverlayContainer<'a>>,
    pub sources: Vec<OverlayContainer<'a>>,
    pub deleted_sources: Vec<OverlayContainer<'a>>,
}

/// Visit live symbols and containers once, with ordered map lookups. Adapters supply
/// their file predicates and project only the entries they need for a checker.
pub fn collect(
    snapshot: &Snapshot,
    is_config: impl Fn(&Container) -> bool,
    is_source: impl Fn(&Container) -> bool,
) -> ContainerOverlay<'_> {
    let mut grouped = snapshot.live_symbols_by_container();
    let mut overlay = ContainerOverlay::default();
    for (id, container) in &snapshot.containers {
        let config = is_config(container);
        if !config && !is_source(container) {
            continue;
        }
        let entry = OverlayContainer {
            id,
            container,
            symbols: grouped.remove(id.as_str()).unwrap_or_default(),
        };
        if config {
            overlay.configs.push(entry);
        } else if entry.symbols.is_empty() {
            overlay.deleted_sources.push(entry);
        } else {
            overlay.sources.push(entry);
        }
    }
    overlay
}
