//! Piggybacked stale-contract warning cursor (SACE v3 §4.3, `models/warnings.qnt`).
//!
//! Enforces the verified delivery invariants:
//! 1. Server cursor advances ONLY for items shown in full (never for `+K more` overflow).
//! 2. Runs on EVERY tool call, including reads.
//! 3. Same `(symbol_id, version_hash)` is never reported twice to the same session.

use crate::store::ObjectStore;
use sace_model::{Snapshot, SymbolId, VersionHash};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleItem {
    pub symbol_id: SymbolId,
    pub previous_version: VersionHash,
    pub current_version: VersionHash,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WarningDelivery {
    pub shown: Vec<StaleItem>,
    pub overflow_count: usize,
}

/// Per-MCP-session read-set cursor.
#[derive(Debug, Clone, Default)]
pub struct WarningCursor {
    max_shown: usize,
    /// Server's record of the last `version_hash` this session has actually seen per symbol.
    recorded: BTreeMap<SymbolId, VersionHash>,
}

impl WarningCursor {
    pub fn new(max_shown: usize) -> Self {
        Self {
            max_shown: max_shown.max(1),
            recorded: BTreeMap::new(),
        }
    }

    pub fn recorded(&self) -> &BTreeMap<SymbolId, VersionHash> {
        &self.recorded
    }

    /// Evaluate staleness on ANY tool call (`reads_returned` = symbols directly returned by this
    /// call; empty for writes/searches). Returns bounded warnings and advances `recorded` ONLY
    /// for `reads_returned ∪ shown` (never overflow!).
    pub fn on_tool_call(
        &mut self,
        head: &Snapshot,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            // If this call is directly returning the fresh symbol, don't duplicate it as a warning.
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        // Advance cursor ONLY for directly returned reads + items shown in full!
        for sym_id in reads_returned {
            let cur = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        WarningDelivery {
            shown,
            overflow_count,
        }
    }

    /// `O(|read_set`|) RAM variant of `on_tool_call` querying ONLY tracked `symbol_id` versions from
    /// `store` (never loads a full 100k-symbol `Snapshot` on every MCP call!).
    pub fn on_tool_call_store(
        &mut self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let mut needed: BTreeSet<SymbolId> = self.recorded.keys().cloned().collect();
        needed.extend(reads_returned.iter().cloned());
        if needed.is_empty() {
            return WarningDelivery::default();
        }
        let versions = store
            .symbol_versions_in_snapshot(snapshot_id, &needed)
            .unwrap_or_default();

        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = versions.get(sym_id).cloned().unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        for sym_id in reads_returned {
            let cur = versions.get(sym_id).cloned().unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        WarningDelivery {
            shown,
            overflow_count,
        }
    }
}
