# Lean 4 Unbounded Proofs (`proofs/`)

Machine-checked unbounded proofs for SACE v3 using Lean 4.36.0 core (no Mathlib, zero `sorry`, zero custom axioms; only standard axioms `propext`, `Quot.sound`, and `Classical.choice` where finite-subset cardinalities require it).

While Quint exhaustively checks finite state spaces and planted-bug counterexamples, these proofs establish safety for arbitrary numbers of agents, arbitrary branch counts, arbitrary repository sizes, and any `LanguageAdapter` obeying the locality and reverse-impact axioms.

## Build

```bash
cd proofs
lake build
```

Builds all 42 jobs across 20 `.lean` files in ~5 seconds.

## Modules

| File | Key Theorems |
|---|---|
| `SACE/Adapter.lean` | `rename_preserves_body`, `move_preserves_body`, parent-aware `ScopeKey` (`scopeKey_ne_of_parent_ne`, `scopeKey_eq_of_same_scope`, #278), `LanguageAdapter` axiom boundary |
| `SACE/Commit.lean` | `commit_preserves_fullValid`, `commit_preserves_coreValid`, `commit_no_lost_updates`, `commit_no_spurious_rejection`, `noScopeCollision_of_distinct_parents` (#278) |
| `SACE/Merge.lean` | `mergeN_set_invariant`, `mergeOneSym_ancestor_idempotent`, `mergeOneSym_dominance_unique`, `mergeN_sound`, `mergeN_no_silent_body_overwrite` |
| `SACE/GC.lean` | `gc_noDanglingRef`, `gc_noDanglingTxBase`, `gc_openTxTargetRefExists`, `gc_mainExists`, `deleteRef_preserves_inv`, `deletedHead_reclaimable`, `deletedHead_kept_if_live` + counter-witnesses (`unguardedDelete_breaks_openTxTargetRefExists`, `delete_main_breaks_mainExists`) |
| `SACE/Memory.lean` | `ram_strictly_bounded`, `incremental_storage_bound`, `cache_eviction_preserves_durability`, `no_pin_leak_and_exact_gc` |
| `SACE/Sync.lean` | `warm_overlay_exact_coherence`, `slice_validation_equiv`, `acquire_preserves_mutex`, `locked_overlay_no_torn_read`, `compiler_fail_closed`, `pinned_export_atomic_snapshot` |
| `SACE/Delta.lean` | `delta_chain_equiv_full`, `head_index_coherent`, `reverse_edge_index_coherent`, `delta_gc_closure_preserves_chain`, `delta_commit_storage_o_k` |
| `SACE/Slice.lean` | `slice_closure_preserves_valid`, `stacked_slices_reconstruct_target`, `surgical_splice_preserves_untouched`, `clo_minimal`, `splice_noop` |
| `SACE/Extract.lean` | `reextract_refs_catches_new_dep_skew`, `reextract_contract_triggers_caller_recheck`, `reextract_restores_notStale`, `reextract_phase2_commit_sound` |
| `SACE/WorkspaceDag.lean` | `workspace_dag_acyclic`, `pure_crates_reach_no_io`, `contract_preserving_check_sound`, `impact_tests_sound`, `reverse_closure_sound` |
| `SACE/RustValidator.lean` | `version_monotone_rejects_stale`, `vfs_sync_matches_target`, `direct_rustc_flag_coherent`, `hybrid_commit_sound`, `ra_only_unsound_on_borrowck`, `fail_closed_fault_preserves_soundness`, `bounded_resources_inductive` |
| `SACE/Authoring.lean` | `concurrent_creates_same_container_preserve_both`, `phase2_authoring_preserves_well_formed`, `import_staleness_guard_preserves_soundness`, `test_sandbox_overlay_equiv`, `test_sandbox_pin_gc_safe_and_cleanup` |
| `SACE/Polyglot.lean` | `router_fail_closed_unknown_lang`, `router_preserves_cross_lang_soundness`, `atomic_polyglot_upgrade_preserves_sound`, `body_fts_delta_preserves_coherence`, `body_fts_delta_touch_bound` |
| `SACE/ScaleAndDiscovery.lean` | `barrel_resolve_terminates_and_sound`, `atomic_rename_preserves_caller_coherence`, `sparse_overlay_preserves_repo_and_matches_full`, `search_fts_delta_preserves_exact_query`, `surgical_grouped_equiv_naive` + counter-witnesses |
| `SACE/RustScaleAndSafety.lean` | `crate_index_grouped_eq_naive`, `glob_resolve_terminates_bounded_exact`, `manifest_route_exact`, `multi_workspace_commit_fail_closed`, `mirror_preserves_exec_bits`, `tracked_target_preserved`, `inline_mod_scope_resolves`, `cfg_test_validation_sound`, `no_orphan_on_parent_death` + counter-witnesses |
| `SACE/FidelityAndFastSlice.lean` | `minimal_slice_validate_eq`, `minimal_slice_necessary`, `project_import_id`, `crate_name_resolution_exact`, `cfg_test_flag_exact`, `deleted_routing_fail_closed_sound`, `cache_trace_coherent`, `baseline_delta_sound`, `no_empty_commits_trace` + counter-witnesses |
| `SACE/NetworkTxServer.lean` | Lease-backed tx expiry & reaper pin reclamation, atomic idempotent retry cache, parallel Phase 1 + Phase 2 CAS (`deps(impacted)` soundness + `counter_witness_cas_without_impacted_deps`), failed-commit tx survival, staged-read overlay equivalence |
| `SACE/DeltaAndReadPool.lean` | `snapshot_delta_sound`, `tx_delta_sound`, `apply_rejected_unchanged`, `exec_preserves_base_image`, `apply_retry_after_partial`, `tx_delta_noninterference`, `pooled_read_single_snapshot`, `readpool_protocol_acyclic`, `readpool_slot_steps_readonly` + counter-witnesses |
| `SACE/AdapterPromotion.lean` | `promotion_byteExactPreserved`, `promotion_failClosed`, `promotion_registryGraphCoherent`, `promotion_coherentAfterCrash`, `promotion_concurrentTxSafe`, `promotion_adminGated`, `promotion_repoAdminNoStdio` |
| `SACE/OfflockTxStaging.lean` | `init_inv`, `step_inv`, `reachable_inv`, `reachable_noLostStagedWrites`, `reachable_noMutatingAndCommitting`, `reachable_abortedNeverResurrects`, `step_closed_frozen`, `late_finish_stage_rejected`, `startPreview_pure`, `finishPreview_pure`, `cross_tx_progress`, `post_other`, `guards_local`, `reachable_lock_free`; planted bugs `bug_no_mutating_guard_loses_write`, `bug_resurrect_after_abort`, `bug_hold_lock_blocks_other_txs`, `bug_preview_writeback_loses_write` (off-lock tx staging & `preview_tx`, issue #64, mirrors `models/offlock_tx_staging.qnt`) |
