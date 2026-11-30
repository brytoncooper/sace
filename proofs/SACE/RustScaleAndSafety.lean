/-!
# SACE.RustScaleAndSafety — Unbounded Proofs for the `adapters/rs` Scale & Safety Fixes

Matches `models/rust_scale_and_safety.qnt` (Model 15: exhaustive TLC over 3 glob modules, a
4-manifest Cargo tree with toggleable `[workspace]` tables / membership / `exclude`, a 2-file mirror, 5 git files, a 4-symbol inline-`mod`
crate and a 1-child sidecar). The theorems here hold for ALL module, symbol, directory, file,
byte-content and name types, ALL glob graphs (cycles, diamonds, any branching), ALL symbol
tables, ALL directory trees and Cargo layouts, ALL prior mirror states and path lists, ALL git
views and `SACE_EXCLUDE` sets, ALL item tables / inline-module nestings / `to_check` sets, and
ALL sidecar executions (any number of requests, runaway jobs, any number of child processes).
Lean 4 core only (no Mathlib), zero `sorry`, zero custom axioms.

1. `crate_index_grouped_eq_naive` — the one-pass O(S) `CrateIndex` grouping equals the naive
   O(C × S) per-module rescan, module by module (same items, same order).
   `glob_resolve_terminates_bounded_exact` — the visited-set worklist glob walk (`use m::*;`) is
   total, drains its worklist, pops each module at most once (`visits = |visited| ≤ |modules|`)
   and visits EXACTLY the glob-reachable modules, on every graph (cycles `A ↔ B`,
   `A → B → C → A`, diamonds). `glob_items_exact` — the bound items are exactly the live symbols
   of reachable modules. `counter_witness_no_visited_revisits` — without `visited` the walk never
   drains on `A ↔ B` (`n` fuel ⇒ `n` visits).
2. `manifest_route_exact` — walking up from the EDITED FILE routes to `w` iff Cargo's ownership
   rule (nearest `Cargo.toml`; its own `[workspace]`, else the nearest enclosing `[workspace]`
   that lists it and does not exclude it, else itself) assigns the file to `w`.
   `counter_witness_route_from_import_root` — walking from the import root lands a nested
   standalone workspace's file on the root workspace; `exclude_routes_to_own_manifest` — an
   `exclude`d member-glob crate keeps its own manifest. `multi_workspace_commit_fail_closed` — the
   conjunction over every touched workspace accepts only commits with no broken touched file;
   `counter_witness_any_workspace_passes` — a disjunction lands a broken workspace.
3. `mirror_preserves_exec_bits` — the refresh leaves bytes AND executable bit equal to the repo on
   every mirrored path, from EVERY prior mirror state (incl. a stale `0644` file whose bytes
   already match), is idempotent and touches nothing else.
   `counter_witness_write_only_drops_exec` — `fs::write` only leaves the linker `0644`.
4. `tracked_target_preserved` — import and mirror select exactly the git-listed files
   (`--cached --others --exclude-standard`) minus `SACE_EXCLUDE`, independent of any `target/`
   path component; `counter_witness_target_skip_drops_tracked`.
5. `inline_mod_scope_resolves` — inside `mod c { ... }` of module `m`, `super::x` and a local
   `use super::*;` bind `m`'s items, so every sibling reference yields its edge;
   `counter_witness_no_scope_push_drops_edge` — without the push `super::helper` is lost; ignoring
   the local glob loses bare `helper()`. `cfg_test_validation_sound` — with test targets
   enabled iff `to_check` holds a test symbol, an accepted commit has no broken symbol in
   `to_check`; `complete_edges_reject_half_done_rename` — complete edges + 5c ⇒ no true caller
   (test-only ones included) of an edited definition lands broken;
   `counter_witness_skip_cfg_test`.
6. `no_orphan_on_parent_death` — along every execution of the reader-thread + worker sidecar,
   time never advances past parent death while the sidecar or a child lives, a dead sidecar
   leaves no child, it never exits while the parent lives, and the EOF exit is always enabled
   after parent death; `counter_witness_single_thread_orphan` — the single-threaded loop reaches
   "parent dead, sidecar + child alive, `n` ticks" for EVERY `n`.
-/

namespace SACE.RustScaleAndSafety

/-! ## 1. Grouped `CrateIndex` + cycle-safe glob resolution -/

section Glob

variable {M S : Type}

/-- `Reach next a b`: `b` is reachable from `a` along zero or more `use m::*` glob edges. -/
inductive Reach (next : M → List M) (a : M) : M → Prop where
  | refl : Reach next a a
  | step {b c : M} : Reach next a b → c ∈ next b → Reach next a c

/-- Push every glob target of the popped module that is not yet visited, marking it visited AT
    PUSH TIME (so every module enters the worklist at most once). -/
def pushFresh [DecidableEq M] : List M → List M × List M → List M × List M
  | [], st => st
  | g :: gs, (vis, stk) =>
      if g ∈ vis then pushFresh gs (vis, stk) else pushFresh gs (g :: vis, g :: stk)

/-- The worklist glob walk: `fuel` pops, `vis` = visited set, `stk` = worklist, `k` = visits.
    Returns `(visited, visits, drained)`. Structural recursion on `fuel`. -/
def walk [DecidableEq M] (next : M → List M) : Nat → List M → List M → Nat → List M × Nat × Bool
  | _, vis, [], k => (vis, k, true)
  | 0, vis, _ :: _, k => (vis, k, false)
  | n + 1, vis, m :: rest, k =>
      let p := pushFresh (next m) (vis, rest)
      walk next n p.1 p.2 (k + 1)

/-- `resolve_glob(m)`: fuel = |module table|. -/
def globWalk [DecidableEq M] (univ : List M) (next : M → List M) (start : M) : List M × Nat × Bool :=
  walk next univ.length [start] [start] 0

theorem pushFresh_spec [DecidableEq M] :
    ∀ (l vis stk : List M),
      let r := pushFresh l (vis, stk)
      (∀ x, x ∈ r.1 ↔ x ∈ vis ∨ x ∈ l) ∧
      (∀ x, x ∈ r.2 ↔ x ∈ stk ∨ (x ∈ l ∧ x ∉ vis)) ∧
      r.1.length + stk.length = vis.length + r.2.length ∧
      (vis.Nodup → r.1.Nodup) := by
  intro l
  induction l with
  | nil => intro vis stk; simp [pushFresh]
  | cons g gs ih =>
      intro vis stk
      by_cases hg : g ∈ vis
      · simp only [pushFresh, hg, ↓reduceIte]
        obtain ⟨h1, h2, h3, h4⟩ := ih vis stk
        refine ⟨?_, ?_, h3, h4⟩
        · intro x; rw [h1]; simp only [List.mem_cons]
          constructor
          · rintro (h | h)
            · exact Or.inl h
            · exact Or.inr (Or.inr h)
          · rintro (h | h | h)
            · exact Or.inl h
            · exact Or.inl (h ▸ hg)
            · exact Or.inr h
        · intro x; rw [h2]; simp only [List.mem_cons]
          constructor
          · rintro (h | ⟨h, h'⟩)
            · exact Or.inl h
            · exact Or.inr ⟨Or.inr h, h'⟩
          · rintro (h | ⟨h | h, h'⟩)
            · exact Or.inl h
            · exact absurd (h ▸ hg) h'
            · exact Or.inr ⟨h, h'⟩
      · simp only [pushFresh, hg, ↓reduceIte]
        obtain ⟨h1, h2, h3, h4⟩ := ih (g :: vis) (g :: stk)
        refine ⟨?_, ?_, ?_, ?_⟩
        · intro x; rw [h1]; simp only [List.mem_cons]
          constructor
          · rintro ((h | h) | h)
            · exact Or.inr (Or.inl h)
            · exact Or.inl h
            · exact Or.inr (Or.inr h)
          · rintro (h | h | h)
            · exact Or.inl (Or.inr h)
            · exact Or.inl (Or.inl h)
            · exact Or.inr h
        · intro x; rw [h2]; simp only [List.mem_cons, not_or]
          constructor
          · rintro ((h | h) | ⟨h, h', h''⟩)
            · exact Or.inr ⟨Or.inl h, h ▸ hg⟩
            · exact Or.inl h
            · exact Or.inr ⟨Or.inr h, h''⟩
          · rintro (h | ⟨h | h, h'⟩)
            · exact Or.inl (Or.inr h)
            · exact Or.inl (Or.inl h)
            · by_cases hxg : x = g
              · exact Or.inl (Or.inl hxg)
              · exact Or.inr ⟨h, hxg, h'⟩
        · simp only [List.length_cons] at h3; omega
        · intro hnd; exact h4 (List.nodup_cons.mpr ⟨hg, hnd⟩)

/-- The walk invariant. -/
structure WalkInv [DecidableEq M] (univ : List M) (next : M → List M) (start : M)
    (fuel : Nat) (vis stk : List M) (k : Nat) : Prop where
  nodup : vis.Nodup
  stkSub : ∀ x ∈ stk, x ∈ vis
  sound : ∀ x ∈ vis, Reach next start x
  closed : ∀ v ∈ vis, v ∉ stk → ∀ g ∈ next v, g ∈ vis
  startIn : start ∈ vis
  count : k + stk.length = vis.length
  fuelOk : vis.length + fuel = univ.length + stk.length

theorem walkInv_init [DecidableEq M] (univ : List M) (next : M → List M) (start : M) :
    WalkInv univ next start univ.length [start] [start] 0 where
  nodup := List.nodup_cons.mpr ⟨by simp, List.nodup_nil⟩
  stkSub := fun _ h => h
  sound := fun x h => by simp at h; subst h; exact .refl
  closed := fun v hv hn => absurd hv hn
  startIn := by simp
  count := by simp
  fuelOk := by simp; omega

theorem walkInv_step [DecidableEq M] {univ : List M} {next : M → List M} {start : M}
    {n : Nat} {vis rest : List M} {m : M} {k : Nat}
    (hI : WalkInv univ next start (n + 1) vis (m :: rest) k) :
    WalkInv univ next start n (pushFresh (next m) (vis, rest)).1
      (pushFresh (next m) (vis, rest)).2 (k + 1) := by
  obtain ⟨h1, h2, h3, h4⟩ := pushFresh_spec (next m) vis rest
  have hm : m ∈ vis := hI.stkSub m (by simp)
  have hreachm : Reach next start m := hI.sound m hm
  refine ⟨h4 hI.nodup, ?_, ?_, ?_, (h1 start).mpr (Or.inl hI.startIn), ?_, ?_⟩
  · intro x hx
    rcases (h2 x).mp hx with h | ⟨h, _⟩
    · exact (h1 x).mpr (Or.inl (hI.stkSub x (List.mem_cons_of_mem _ h)))
    · exact (h1 x).mpr (Or.inr h)
  · intro x hx
    rcases (h1 x).mp hx with h | h
    · exact hI.sound x h
    · exact .step hreachm h
  · intro v hv hn g hg
    have hnr : v ∉ rest := fun h => hn ((h2 v).mpr (Or.inl h))
    by_cases hvm : v = m
    · subst hvm; exact (h1 g).mpr (Or.inr hg)
    · rcases (h1 v).mp hv with h | h
      · have hns : v ∉ m :: rest := by
          simp only [List.mem_cons, not_or]; exact ⟨hvm, hnr⟩
        exact (h1 g).mpr (Or.inl (hI.closed v h hns g hg))
      · by_cases hvv : v ∈ vis
        · have hns : v ∉ m :: rest := by
            simp only [List.mem_cons, not_or]; exact ⟨hvm, hnr⟩
          exact (h1 g).mpr (Or.inl (hI.closed v hvv hns g hg))
        · exact absurd ((h2 v).mpr (Or.inr ⟨h, hvv⟩)) hn
  · have := hI.count; simp at this; omega
  · have := hI.fuelOk; simp at this; omega

/-- Pigeonhole: a duplicate-free list of table entries is no longer than the table. -/
theorem nodup_length_le [DecidableEq M] :
    ∀ (l univ : List M), l.Nodup → (∀ m ∈ l, m ∈ univ) → l.length ≤ univ.length := by
  intro l
  induction l with
  | nil => intro _ _ _; simp
  | cons a l ih =>
      intro univ hnd hsub
      have hnd' := List.nodup_cons.mp hnd
      have ha : a ∈ univ := hsub a (List.mem_cons_self ..)
      have hl := ih (univ.erase a) hnd'.2 (fun m hm => by
        have hne : m ≠ a := fun e => hnd'.1 (e ▸ hm)
        exact (List.mem_erase_of_ne hne).mpr (hsub m (List.mem_cons_of_mem _ hm)))
      rw [List.length_erase_of_mem ha] at hl
      have : 0 < univ.length := List.length_pos_of_mem ha
      simp; omega

theorem walk_correct [DecidableEq M] (univ : List M) (next : M → List M) (start : M)
    (hUniv : ∀ m : M, m ∈ univ) :
    ∀ (fuel : Nat) (vis stk : List M) (k : Nat), WalkInv univ next start fuel vis stk k →
      let r := walk next fuel vis stk k
      r.2.2 = true ∧ r.2.1 = r.1.length ∧ r.1.Nodup ∧ (∀ x, x ∈ r.1 ↔ Reach next start x) := by
  intro fuel
  induction fuel with
  | zero =>
      intro vis stk k hI
      cases stk with
      | nil =>
          simp only [walk]
          refine ⟨trivial, by have := hI.count; simpa using this, hI.nodup, ?_⟩
          intro x
          refine ⟨hI.sound x, fun hr => ?_⟩
          induction hr with
          | refl => exact hI.startIn
          | step _ hc ih => exact hI.closed _ ih (by simp) _ hc
      | cons m rest =>
          exfalso
          have h1 := hI.fuelOk
          have h2 := nodup_length_le vis univ hI.nodup (fun m _ => hUniv m)
          simp at h1; omega
  | succ n ih =>
      intro vis stk k hI
      cases stk with
      | nil =>
          simp only [walk]
          refine ⟨trivial, by have := hI.count; simpa using this, hI.nodup, ?_⟩
          intro x
          refine ⟨hI.sound x, fun hr => ?_⟩
          induction hr with
          | refl => exact hI.startIn
          | step _ hc ih => exact hI.closed _ ih (by simp) _ hc
      | cons m rest =>
          simp only [walk]
          exact ih _ _ _ (walkInv_step hI)

/-- **Theorem 1b (Cycle-Safe Glob Resolution Terminates, Is Bounded and Exact):** for EVERY glob
    graph `next` (arbitrary cycles `A ↔ B`, `A → B → C → A`, diamonds, any branching) over a module
    table `univ` listing every module, the visited-set worklist walk (a total function: structural
    recursion on `fuel = |univ|`) DRAINS its worklist (the fuel never runs out), pops each module at
    most once (`visits = |visited| ≤ |univ|`, never `b^d`), and visits EXACTLY the modules reachable
    from the query module along `use m::*` edges. -/
theorem glob_resolve_terminates_bounded_exact [DecidableEq M] (univ : List M) (next : M → List M)
    (start : M) (hUniv : ∀ m : M, m ∈ univ) :
    let r := globWalk univ next start
    r.2.2 = true ∧ r.2.1 = r.1.length ∧ r.2.1 ≤ univ.length ∧ r.1.Nodup ∧
    (∀ x, x ∈ r.1 ↔ Reach next start x) := by
  obtain ⟨h1, h2, h3, h4⟩ :=
    walk_correct univ next start hUniv univ.length [start] [start] 0 (walkInv_init univ next start)
  refine ⟨h1, h2, ?_, h3, h4⟩
  show (walk next univ.length [start] [start] 0).2.1 ≤ univ.length
  rw [h2]
  exact nodup_length_le _ univ h3 (fun m _ => hUniv m)

/-! ### Grouped `CrateIndex` -/

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- `CrateIndex::build`: group the live symbols by `container_id` in ONE pass (O(S)). -/
def groupIndex [DecidableEq M] (live : S → Bool) (loc : S → M) : List S → M → List S
  | [] => fun _ => []
  | x :: rest =>
      let g := groupIndex live loc rest
      if live x then upd g (loc x) (x :: g (loc x)) else g

/-- The naive O(C × S) per-module rescan. -/
def naiveIndex [DecidableEq M] (live : S → Bool) (loc : S → M) (syms : List S) (m : M) : List S :=
  syms.filter (fun x => live x && decide (loc x = m))

/-- **Theorem 1a (Grouped CrateIndex ≡ Naive Rescan):** for EVERY symbol table, the one-pass grouped
    index yields, for every module, exactly the naive rescan's item list (same items, same order). -/
theorem crate_index_grouped_eq_naive [DecidableEq M] (live : S → Bool) (loc : S → M) :
    ∀ (syms : List S) (m : M), groupIndex live loc syms m = naiveIndex live loc syms m := by
  intro syms
  induction syms with
  | nil => intro m; rfl
  | cons x rest ih =>
      intro m
      simp only [groupIndex, naiveIndex, List.filter_cons]
      by_cases hl : live x = true
      · by_cases hc : loc x = m
        · subst hc; simp [hl, upd_same, ih, naiveIndex]
        · have hc' : m ≠ loc x := fun e => hc e.symm
          simp [hl, hc, upd_other _ _ hc', ih, naiveIndex]
      · simp [hl, ih, naiveIndex]

/-- The items a glob query binds: the grouped index of every visited module. -/
def globItems [DecidableEq M] (univ : List M) (next : M → List M) (live : S → Bool) (loc : S → M)
    (syms : List S) (start : M) : List S :=
  (globWalk univ next start).1.flatMap (groupIndex live loc syms)

/-- **Theorem 1c (Glob-Bound Items Are Exact):** a symbol is bound by `use start::*` (transitively)
    iff it is a live symbol of the table whose module is glob-reachable from `start`. -/
theorem glob_items_exact [DecidableEq M] (univ : List M) (next : M → List M) (live : S → Bool)
    (loc : S → M) (syms : List S) (start : M) (hUniv : ∀ m : M, m ∈ univ) (x : S) :
    x ∈ globItems univ next live loc syms start ↔
      x ∈ syms ∧ live x = true ∧ Reach next start (loc x) := by
  obtain ⟨_, _, _, _, hR⟩ := glob_resolve_terminates_bounded_exact univ next start hUniv
  unfold globItems
  rw [List.mem_flatMap]
  constructor
  · rintro ⟨m, hm, hx⟩
    rw [crate_index_grouped_eq_naive] at hx
    simp only [naiveIndex, List.mem_filter, Bool.and_eq_true, decide_eq_true_eq] at hx
    obtain ⟨hxs, hl, hloc⟩ := hx
    exact ⟨hxs, hl, hloc ▸ (hR m).mp hm⟩
  · rintro ⟨hxs, hl, hr⟩
    refine ⟨loc x, (hR _).mpr hr, ?_⟩
    rw [crate_index_grouped_eq_naive]
    simp [naiveIndex, hxs, hl]

/-! ### Counter-witness: no visited set -/

/-- BUG 1: the walk without a visited set (only `gm ≠ m`, the module being expanded). -/
def walkNoVisited [DecidableEq M] (next : M → List M) : Nat → List M → Nat → Nat × Bool
  | _, [], k => (k, true)
  | 0, _ :: _, k => (k, false)
  | n + 1, m :: rest, k => walkNoVisited next n (rest ++ (next m).filter (fun g => decide (g ≠ m))) (k + 1)

inductive DMod where
  | a
  | b
  deriving DecidableEq

def twoCycle : DMod → List DMod
  | .a => [.b]
  | .b => [.a]

example : globWalk [DMod.a, .b] twoCycle .a = ([.b, .a], 2, true) := by decide

theorem noVisited_spins : ∀ (n k : Nat),
    walkNoVisited twoCycle n [DMod.a] k = (k + n, false) ∧
    walkNoVisited twoCycle n [DMod.b] k = (k + n, false) := by
  intro n
  induction n with
  | zero => intro k; simp [walkNoVisited]
  | succ n ih =>
      intro k
      have ha := (ih (k + 1)).2
      have hb := (ih (k + 1)).1
      refine ⟨?_, ?_⟩
      · simp only [walkNoVisited, twoCycle, List.nil_append]
        have : List.filter (fun g => decide (g ≠ DMod.a)) [DMod.b] = [DMod.b] := by decide
        rw [this, ha]; simp; omega
      · simp only [walkNoVisited, twoCycle, List.nil_append]
        have : List.filter (fun g => decide (g ≠ DMod.b)) [DMod.a] = [DMod.a] := by decide
        rw [this, hb]; simp; omega

/-- **Theorem 1d (Counter-witness: Dropping `visited` Spins on `A ↔ B`):** on the 2-module cycle,
    the visited-less walk NEVER drains its worklist: with fuel `n` it makes exactly `n` visits, so
    any fuel `n ≥ 3` exceeds `|univ| = 2` — while the real walk drains after 2 visits. -/
theorem counter_witness_no_visited_revisits :
    (∀ n, (walkNoVisited twoCycle (n + 1) [DMod.a] 0).2 = false ∧
          (walkNoVisited twoCycle (n + 1) [DMod.a] 0).1 = n + 1) ∧
    (walkNoVisited twoCycle 3 [DMod.a] 0).1 > [DMod.a, .b].length ∧
    globWalk [DMod.a, .b] twoCycle .a = ([.b, .a], 2, true) := by
  refine ⟨fun n => ?_, ?_, by decide⟩
  · have := (noVisited_spins (n + 1) 0).1
    rw [this]; simp
  · have := (noVisited_spins 3 0).1
    rw [this]; decide

end Glob

/-! ## 2. Multi-workspace Cargo manifest routing -/

section Workspace

variable {D : Type}

/-- Directory paths are stored innermost-component first (`src :: core :: crates :: []`), so the
    parent directory is `List.tail` and the repo / import root is `[]`. `Anc a p`: `a` is an
    ancestor-or-self of `p`. -/
inductive Anc : List D → List D → Prop where
  | self (p : List D) : Anc p p
  | up {a p : List D} (d : D) : Anc a p → Anc a (d :: p)

theorem anc_length {a p : List D} (h : Anc a p) : a.length ≤ p.length := by
  induction h with
  | self => exact Nat.le_refl _
  | up _ _ ih => simp; omega

theorem anc_trans {a b c : List D} (h1 : Anc a b) (h2 : Anc b c) : Anc a c := by
  induction h2 with
  | self => exact h1
  | up d _ ih => exact .up d ih

theorem anc_antisymm {a b : List D} (h1 : Anc a b) (h2 : Anc b a) : a = b := by
  cases h1 with
  | self => rfl
  | up d h =>
      have := anc_length h
      have := anc_length h2
      simp at *; omega

theorem anc_tail {a : List D} {d : D} {p : List D} (h : Anc a (d :: p)) : a = d :: p ∨ Anc a p := by
  cases h with
  | self => exact Or.inl rfl
  | up _ h => exact Or.inr h

/-- Walk UP from `p` to the nearest ancestor-or-self satisfying `P`. -/
def nearest (P : List D → Bool) : List D → Option (List D)
  | [] => if P [] then some [] else none
  | d :: rest => if P (d :: rest) then some (d :: rest) else nearest P rest

/-- `c` is the nearest `P`-ancestor of `p`: every `P`-ancestor of `p` is an ancestor of `c`. -/
def IsNearest (P : List D → Bool) (c p : List D) : Prop :=
  Anc c p ∧ P c = true ∧ ∀ c', Anc c' p → P c' = true → Anc c' c

theorem nearest_some (P : List D → Bool) :
    ∀ (p c : List D), nearest P p = some c → IsNearest P c p := by
  intro p
  induction p with
  | nil =>
      intro c h
      unfold nearest at h
      split at h
      · next hp =>
          cases h
          exact ⟨.self _, hp, fun c' hc' _ => hc'⟩
      · cases h
  | cons d rest ih =>
      intro c h
      unfold nearest at h
      split at h
      · next hp =>
          cases h
          exact ⟨.self _, hp, fun c' hc' _ => hc'⟩
      · next hp =>
          obtain ⟨h1, h2, h3⟩ := ih c h
          refine ⟨.up d h1, h2, fun c' hc' hpc' => ?_⟩
          rcases anc_tail hc' with e | hc'
          · subst e; rw [hpc'] at hp; exact absurd rfl hp
          · exact h3 c' hc' hpc'

theorem nearest_none (P : List D → Bool) :
    ∀ (p : List D), nearest P p = none → ∀ c', Anc c' p → P c' = false := by
  intro p
  induction p with
  | nil =>
      intro h c' hc'
      unfold nearest at h
      split at h
      · cases h
      · next hp => cases hc'; simpa using hp
  | cons d rest ih =>
      intro h c' hc'
      unfold nearest at h
      split at h
      · cases h
      · next hp =>
          rcases anc_tail hc' with e | hc'
          · subst e; simpa using hp
          · exact ih h c' hc'

theorem nearest_unique {P : List D → Bool} {c c' p : List D} (h : IsNearest P c p)
    (h' : IsNearest P c' p) : c = c' :=
  anc_antisymm (h'.2.2 c h.1 h.2.1) (h.2.2 c' h'.1 h'.2.1)

theorem nearest_of_isNearest (P : List D → Bool) {c p : List D} (h : IsNearest P c p) :
    nearest P p = some c := by
  cases hn : nearest P p with
  | none => have := nearest_none P p hn c h.1; rw [h.2.1] at this; cases this
  | some c' => rw [nearest_unique (nearest_some P p c' hn) h]

/-- The Cargo layout: which directories hold a `Cargo.toml`, which of those carry a
    `[workspace]` table, and each workspace's `members` / `exclude` lists. -/
structure Cargo (D : Type) where
  manifest : List D → Bool
  hasWs : List D → Bool
  member : List D → List D → Bool
  excluded : List D → List D → Bool

/-- The manifest router, walking up from directory `dir`: nearest `Cargo.toml` = the crate `c`;
    `c` itself if it has a `[workspace]` table; else the nearest strictly-enclosing `[workspace]`
    iff it lists `c` as a member and does not exclude it; else `c`'s own manifest. -/
def route (cfg : Cargo D) (dir : List D) : Option (List D) :=
  match nearest cfg.manifest dir with
  | none => none
  | some c =>
      if cfg.hasWs c then some c
      else match nearest cfg.hasWs c.tail with
        | some w => if cfg.member w c && !cfg.excluded w c then some w else some c
        | none => some c

theorem route_some_of (cfg : Cargo D) {dir c : List D} (hc : nearest cfg.manifest dir = some c) :
    ∃ w, route cfg dir = some w := by
  unfold route
  rw [hc]
  simp only
  by_cases hw : cfg.hasWs c = true
  · exact ⟨c, by rw [ite_eq_left hw]⟩
  · rw [ite_eq_right hw]
    cases he : nearest cfg.hasWs c.tail with
    | none => exact ⟨c, rfl⟩
    | some e =>
        simp only
        by_cases hm : (cfg.member e c && !cfg.excluded e c) = true
        · exact ⟨e, by rw [ite_eq_left hm]⟩
        · exact ⟨c, by rw [ite_eq_right hm]⟩

/-- Ground truth (Cargo's ownership rule), stated declaratively. -/
def Owns (cfg : Cargo D) (dir w : List D) : Prop :=
  ∃ c, IsNearest cfg.manifest c dir ∧
    ((cfg.hasWs c = true ∧ w = c) ∨
     (cfg.hasWs c = false ∧ ∃ e, IsNearest cfg.hasWs e c.tail ∧
        cfg.member e c = true ∧ cfg.excluded e c = false ∧ w = e) ∨
     (cfg.hasWs c = false ∧ w = c ∧
        ∀ e, IsNearest cfg.hasWs e c.tail → ¬ (cfg.member e c = true ∧ cfg.excluded e c = false)))

/-- **Theorem 2a (Manifest Routing From the Edited File Is Exact):** for EVERY directory tree and
    EVERY Cargo layout (root workspaces with members / excludes, nested standalone `[workspace]`
    crates, plain non-member crates), walking up from the EDITED FILE's directory routes to `w`
    iff Cargo's ownership rule assigns the file to `w`, and routes nowhere iff no `Cargo.toml`
    encloses the file. -/
theorem manifest_route_exact (cfg : Cargo D) (dir w : List D) :
    (route cfg dir = some w ↔ Owns cfg dir w) ∧
    (route cfg dir = none ↔ ∀ c, Anc c dir → cfg.manifest c = false) := by
  constructor
  · constructor
    · intro h
      unfold route at h
      split at h
      · cases h
      · next c hc =>
          have hN := nearest_some _ _ _ hc
          refine ⟨c, hN, ?_⟩
          by_cases hw : cfg.hasWs c = true
          · simp only [hw, ↓reduceIte, Option.some.injEq] at h
            exact Or.inl ⟨hw, h.symm⟩
          · have hw' : cfg.hasWs c = false := by simpa using hw
            simp only [hw', Bool.false_eq_true, ↓reduceIte] at h
            split at h
            · next e he =>
                have hE := nearest_some _ _ _ he
                by_cases hm : (cfg.member e c && !cfg.excluded e c) = true
                · simp only [hm, ↓reduceIte, Option.some.injEq] at h
                  simp only [Bool.and_eq_true, Bool.not_eq_true'] at hm
                  exact Or.inr (Or.inl ⟨hw', e, hE, hm.1, hm.2, h.symm⟩)
                · simp only [hm, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
                  refine Or.inr (Or.inr ⟨hw', h.symm, fun e' hE' ⟨h1, h2⟩ => hm ?_⟩)
                  rw [nearest_unique hE hE']; simp [h1, h2]
            · next he =>
                cases h
                refine Or.inr (Or.inr ⟨hw', rfl, fun e' hE' _ => ?_⟩)
                rw [nearest_of_isNearest _ hE'] at he; cases he
    · rintro ⟨c, hN, hcase⟩
      unfold route
      rw [nearest_of_isNearest _ hN]
      simp only
      rcases hcase with ⟨hw, hwc⟩ | ⟨hw, e, hE, hm, hx, hwe⟩ | ⟨hw, hwc, hno⟩
      · rw [hwc]; simp [hw]
      · rw [hwe]; simp [hw, nearest_of_isNearest _ hE, hm, hx]
      · rw [hwc]
        simp only [hw, Bool.false_eq_true, ↓reduceIte]
        cases he : nearest cfg.hasWs c.tail with
        | none => rfl
        | some e =>
            have hE := nearest_some _ _ _ he
            have : ¬ (cfg.member e c && !cfg.excluded e c) = true := by
              intro h; simp only [Bool.and_eq_true, Bool.not_eq_true'] at h; exact hno e hE h
            simp only
            rw [ite_eq_right this]
  · constructor
    · intro h
      cases hc : nearest cfg.manifest dir with
      | none => exact nearest_none _ _ hc
      | some c =>
          obtain ⟨w', hw'⟩ := route_some_of cfg hc
          rw [hw'] at h; cases h
    · intro h
      cases hc : nearest cfg.manifest dir with
      | none => unfold route; rw [hc]
      | some c =>
          have hN := nearest_some _ _ _ hc
          have := h c hN.1
          rw [hN.2.1] at this; cases this

/-- A concrete layout (the field-trial shape): root `[workspace]` with member `crates/core`,
    `tools/agent-context` a nested standalone `[workspace]` crate. -/
inductive Dir where
  | crates | core | tools | agentCtx | src
  deriving DecidableEq

def fieldCargo : Cargo Dir where
  manifest p := p == [] || p == [.core, .crates] || p == [.agentCtx, .tools]
  hasWs p := p == [] || p == [.agentCtx, .tools]
  member w c := w == [] && c == [.core, .crates]
  excluded _ _ := false

/-- **Theorem 2b (Counter-witness: Walking From the Import Root Misroutes):** the edited file
    `tools/agent-context/src/main.rs` is owned by the nested standalone workspace
    `tools/agent-context`, which the real router finds, but a walk starting at the import root
    lands on the root workspace. A member crate (`crates/core`) routes to the root either way. -/
theorem counter_witness_route_from_import_root :
    route fieldCargo [.src, .agentCtx, .tools] = some [.agentCtx, .tools] ∧
    route fieldCargo [] = some [] ∧
    ¬ Owns fieldCargo [.src, .agentCtx, .tools] [] ∧
    route fieldCargo [.src, .core, .crates] = some [] := by
  refine ⟨by decide, by decide, fun h => ?_, by decide⟩
  have := ((manifest_route_exact fieldCargo [.src, .agentCtx, .tools] []).1).mpr h
  revert this; decide

inductive XDir where
  | workspaces | store | src
  deriving DecidableEq

/-- Root `[workspace]` with `members = ["workspaces/*"]` and `exclude = ["workspaces/worth-store"]`;
    `workspaces/worth-store` is a plain crate (no `[workspace]` table of its own). -/
def exclCargo : Cargo XDir where
  manifest p := p == [] || p == [.store, .workspaces]
  hasWs p := p == []
  member w c := w == [] && c == [.store, .workspaces]
  excluded w c := w == [] && c == [.store, .workspaces]

/-- **Theorem 2b' (`exclude` Is Load-Bearing):** a crate matched by the root's `members` glob but
    listed in its `exclude` routes to its OWN manifest; ignoring `exclude` would route it to the
    root workspace, which Cargo's ownership rule does not assign it to. -/
theorem exclude_routes_to_own_manifest :
    route exclCargo [.src, .store, .workspaces] = some [.store, .workspaces] ∧
    route { exclCargo with excluded := fun _ _ => false } [.src, .store, .workspaces] = some [] ∧
    ¬ Owns exclCargo [.src, .store, .workspaces] [] := by
  refine ⟨by decide, by decide, fun h => ?_⟩
  have := ((manifest_route_exact exclCargo [.src, .store, .workspaces] []).1).mpr h
  revert this; decide

/-- A multi-workspace commit: every touched file is routed, and the commit is accepted iff EVERY
    routed workspace's check passes (conjunction, fail-closed). -/
def acceptAll {F W : Type} (routeF : F → W) (pass : W → Bool) (touched : List F) : Bool :=
  touched.all (fun f => pass (routeF f))

/-- BUG (extra): one passing workspace accepts the commit. -/
def acceptAny {F W : Type} (routeF : F → W) (pass : W → Bool) (touched : List F) : Bool :=
  touched.any (fun f => pass (routeF f))

/-- **Theorem 2c (Multi-Workspace Commit Is Fail-Closed):** if every file is routed to its owning
    workspace and a passing workspace check is sound for the files it owns, then an accepted
    multi-workspace commit has NO broken touched file — in ANY number of workspaces — and a
    single failing touched workspace rejects it. -/
theorem multi_workspace_commit_fail_closed {F W : Type} (routeF owner : F → W) (pass : W → Bool)
    (ok : F → Prop) (touched : List F) (hRoute : ∀ f, routeF f = owner f)
    (hSound : ∀ w, pass w = true → ∀ f, owner f = w → ok f) :
    (acceptAll routeF pass touched = true → ∀ f ∈ touched, ok f) ∧
    (∀ f ∈ touched, pass (routeF f) = false → acceptAll routeF pass touched = false) := by
  refine ⟨fun h f hf => ?_, fun f hf hp => ?_⟩
  · have := (List.all_eq_true.mp h) f hf
    exact hSound _ this f (hRoute f).symm
  · cases h : acceptAll routeF pass touched with
    | false => rfl
    | true => have := (List.all_eq_true.mp h) f hf; rw [hp] at this; cases this

/-- **Theorem 2d (Counter-witness: Disjunctive Acceptance):** with a passing root workspace and a
    failing nested workspace, `any` accepts the commit that `all` rejects. -/
theorem counter_witness_any_workspace_passes :
    acceptAny (fun b : Bool => b) (fun b => b) [true, false] = true ∧
    acceptAll (fun b : Bool => b) (fun b => b) [true, false] = false := by
  decide

end Workspace

/-! ## 3. Mirror executable-bit preservation -/

section Mirror

variable {P B : Type}

/-- A file's bytes and its executable bit. -/
structure FileSt (B : Type) where
  bytes : B
  exec : Bool
  deriving DecidableEq

/-- One path of the incremental refresh: write the bytes only when they differ (a fresh file is
    created `0644`), then ALWAYS `set_permissions` to the repo's mode. -/
def refreshOne [DecidableEq B] (r : FileSt B) (m : Option (FileSt B)) : FileSt B :=
  let w : FileSt B := match m with
    | none => { bytes := r.bytes, exec := false }
    | some m => if m.bytes = r.bytes then m else { m with bytes := r.bytes }
  { w with exec := r.exec }

/-- BUG 3: `fs::write` only. -/
def refreshOneWriteOnly [DecidableEq B] (r : FileSt B) (m : Option (FileSt B)) : FileSt B :=
  match m with
  | none => { bytes := r.bytes, exec := false }
  | some m => if m.bytes = r.bytes then m else { m with bytes := r.bytes }

def refreshWith (f : FileSt B → Option (FileSt B) → FileSt B) [DecidableEq P] (repo : P → FileSt B)
    (paths : List P) (mirror : P → Option (FileSt B)) : P → Option (FileSt B) :=
  paths.foldl (fun mir p => upd mir p (some (f (repo p) (mir p)))) mirror

theorem refreshOne_eq [DecidableEq B] (r : FileSt B) (m : Option (FileSt B)) : refreshOne r m = r := by
  unfold refreshOne
  cases m with
  | none => rfl
  | some m =>
      simp only
      split
      · next h => cases r; cases m; simp_all
      · cases r; rfl

theorem refreshWith_spec [DecidableEq P] (f : FileSt B → Option (FileSt B) → FileSt B)
    (repo : P → FileSt B) (hf : ∀ r m, f r m = r) :
    ∀ (paths : List P) (mirror : P → Option (FileSt B)) (p : P),
      refreshWith f repo paths mirror p = if p ∈ paths then some (repo p) else mirror p := by
  intro paths
  induction paths with
  | nil => intro mirror p; simp [refreshWith]
  | cons q rest ih =>
      intro mirror p
      have : refreshWith f repo (q :: rest) mirror =
          refreshWith f repo rest (upd mirror q (some (f (repo q) (mirror q)))) := rfl
      rw [this, ih]
      by_cases hr : p ∈ rest
      · simp [hr]
      · by_cases hq : p = q
        · subst hq; simp [hr, upd_same, hf]
        · simp [hr, hq, upd_other _ _ hq]

/-- **Theorem 3a (Mirror Preserves Executable Bits):** for EVERY repo, EVERY prior mirror state
    (missing files, stale bytes, stale `0644` files whose bytes ALREADY match) and EVERY path list,
    the refreshed mirror holds exactly the repo's bytes AND executable bit on every mirrored path
    and leaves every other path untouched; refreshing again changes nothing. -/
theorem mirror_preserves_exec_bits [DecidableEq P] [DecidableEq B] (repo : P → FileSt B)
    (paths : List P) (mirror : P → Option (FileSt B)) :
    (∀ p ∈ paths, refreshWith refreshOne repo paths mirror p = some (repo p)) ∧
    (∀ p ∈ paths, ((refreshWith refreshOne repo paths mirror p).map FileSt.exec) = some (repo p).exec) ∧
    (∀ p, p ∉ paths → refreshWith refreshOne repo paths mirror p = mirror p) ∧
    refreshWith refreshOne repo paths (refreshWith refreshOne repo paths mirror) =
      refreshWith refreshOne repo paths mirror := by
  have hs := refreshWith_spec refreshOne repo refreshOne_eq paths
  refine ⟨fun p hp => by rw [hs, ite_eq_left hp], fun p hp => by rw [hs, ite_eq_left hp]; rfl,
    fun p hp => by rw [hs, ite_eq_right hp], ?_⟩
  funext p
  rw [hs, hs]
  by_cases hp : p ∈ paths <;> simp [hp]

/-- **Theorem 3b (Counter-witness: `fs::write` Only Drops `+x`):** the repo's linker script is
    executable; the stale mirror copy has the same bytes but mode `0644`. The write-only refresh
    skips it (bytes match) and the linker stays non-executable; a fresh write-only copy is
    `0644` too. -/
theorem counter_witness_write_only_drops_exec :
    refreshOneWriteOnly ({ bytes := 7, exec := true } : FileSt Nat) (some { bytes := 7, exec := false }) =
      { bytes := 7, exec := false } ∧
    refreshOneWriteOnly ({ bytes := 7, exec := true } : FileSt Nat) none = { bytes := 7, exec := false } ∧
    refreshOne ({ bytes := 7, exec := true } : FileSt Nat) (some { bytes := 7, exec := false }) =
      { bytes := 7, exec := true } := by
  decide

end Mirror

/-! ## 4. Tracked-file precedence over the heuristic `target/` skip -/

section Tracked

variable {F : Type}

/-- The git view of the working tree. -/
structure GitView (F : Type) where
  tracked : F → Bool      -- in the index (`--cached`)
  ignored : F → Bool      -- matched by `.gitignore` after re-includes (`!path`)

/-- `git ls-files --cached --others --exclude-standard`. -/
def gitListing (files : List F) (g : GitView F) : List F :=
  files.filter (fun f => g.tracked f || !g.ignored f)

/-- The shared source filter of import AND mirror: only `SACE_EXCLUDE` removes a listed file.
    BUG 4 additionally drops every path with a `target` component. -/
def sourceFiles (bugTargetSkip : Bool) (inTargetDir : F → Bool) (userExcl : F → Bool)
    (files : List F) (g : GitView F) : List F :=
  (gitListing files g).filter (fun f => !userExcl f && !(bugTargetSkip && inTargetDir f))

def importFiles (inTargetDir userExcl : F → Bool) (files : List F) (g : GitView F) : List F :=
  sourceFiles false inTargetDir userExcl files g

def mirrorFiles (inTargetDir userExcl : F → Bool) (files : List F) (g : GitView F) : List F :=
  sourceFiles false inTargetDir userExcl files g

/-- **Theorem 4a (Tracked Files Beat the `target/` Heuristic):** for EVERY file set, git view,
    `SACE_EXCLUDE` and `target/`-component predicate, import and mirror select EXACTLY the same
    files: those git lists (tracked, or untracked and not ignored) that the user did not exclude —
    independent of whether the path has a `target/` component. In particular a tracked
    `src/.../target/*.rs` is imported and mirrored, and an ignored untracked build artifact never is. -/
theorem tracked_target_preserved (inTargetDir userExcl : F → Bool) (files : List F) (g : GitView F) :
    importFiles inTargetDir userExcl files g = mirrorFiles inTargetDir userExcl files g ∧
    (∀ f, f ∈ importFiles inTargetDir userExcl files g ↔
      f ∈ files ∧ (g.tracked f = true ∨ g.ignored f = false) ∧ userExcl f = false) ∧
    (∀ inTargetDir', importFiles inTargetDir' userExcl files g = importFiles inTargetDir userExcl files g) ∧
    (∀ f ∈ files, g.tracked f = true → userExcl f = false → f ∈ mirrorFiles inTargetDir userExcl files g) ∧
    (∀ f, g.tracked f = false → g.ignored f = true → f ∉ importFiles inTargetDir userExcl files g) := by
  have hmem : ∀ f, f ∈ importFiles inTargetDir userExcl files g ↔
      f ∈ files ∧ (g.tracked f = true ∨ g.ignored f = false) ∧ userExcl f = false := by
    intro f
    simp [importFiles, sourceFiles, gitListing, List.mem_filter]
    intro _
    exact And.comm
  refine ⟨rfl, hmem, fun _ => rfl, fun f hf ht hu => (hmem f).mpr ⟨hf, Or.inl ht, hu⟩, ?_⟩
  intro f ht hi h
  rcases ((hmem f).mp h).2.1 with h' | h'
  · rw [ht] at h'; cases h'
  · rw [hi] at h'; cases h'

inductive TFile where
  | nativeBasis   -- src/target/native_basis.rs (tracked via `!` re-include)
  | buildOut      -- target/debug/out.rs (ignored build artifact)
  deriving DecidableEq

def fieldGit : GitView TFile where
  tracked f := f == .nativeBasis
  ignored f := f == .buildOut

/-- **Theorem 4b (Counter-witness: Hard-Coded `target` Skip Drops Tracked Source):** the tracked
    `src/target/native_basis.rs` is imported by the real filter but dropped by the heuristic skip;
    the ignored artifact is excluded by both. -/
theorem counter_witness_target_skip_drops_tracked :
    importFiles (fun _ => true) (fun _ => false) [.nativeBasis, .buildOut] fieldGit = [.nativeBasis] ∧
    sourceFiles true (fun _ => true) (fun _ => false) [TFile.nativeBasis, .buildOut] fieldGit = [] := by
  decide

end Tracked

/-! ## 5. Inline `mod` scope, local `use super::*` and `#[cfg(test)]` validation -/

section InlineMod

variable {N S : Type}

/-- Module paths are innermost-segment first (`tests :: m :: []` is `crate::m::tests`). Entering an
    inline `mod child { ... }` pushes the child scope; `super` is the enclosing module. -/
def enterMod (scope : List N) (child : N) : List N := child :: scope

def superOf (scope : List N) : List N := scope.tail

/-- A name reference in a function body: `super::x`, or bare `x` bound by a local `use super::*;`. -/
inductive Ref (N : Type) where
  | super : N → Ref N
  | glob : N → Ref N

/-- Name resolution in `scope` against the per-module item table `items` (local items shadow the
    glob import). -/
def resolveRef (items : List N → N → Option S) (scope : List N) : Ref N → Option S
  | .super x => items (superOf scope) x
  | .glob x => match items scope x with
    | some s => some s
    | none => items (superOf scope) x

/-- The `Calls` / `References` edges of a body visited in `scope`. -/
def edgesOf (items : List N → N → Option S) (scope : List N) (refs : List (Ref N)) : List S :=
  refs.filterMap (resolveRef items scope)

def refName : Ref N → N
  | .super x => x
  | .glob x => x

/-- **Theorem 5a (Inline `mod` Scope Resolves to the File Module):** for EVERY module `m`, inline
    child `c`, item table and body, visiting the body of `mod c { ... }` in the pushed scope
    `m.child(c)` resolves `super::x` to `m`'s item `x`, and a local `use super::*;` binds `m`'s
    item `x` whenever the child declares no `x` of its own; hence every reference to a sibling
    function `f` of `m` yields the edge to `f` (exact `Calls` edges from `#[cfg(test)] mod tests`). -/
theorem inline_mod_scope_resolves (items : List N → N → Option S) (m : List N) (c : N)
    (refs : List (Ref N)) (hNoShadow : ∀ x, items (enterMod m c) x = none) :
    (∀ x, resolveRef items (enterMod m c) (.super x) = items m x) ∧
    (∀ x, resolveRef items (enterMod m c) (.glob x) = items m x) ∧
    (∀ r ∈ refs, ∀ f, items m (refName r) = some f → f ∈ edgesOf items (enterMod m c) refs) := by
  have hs : ∀ x, resolveRef items (enterMod m c) (.super x) = items m x := fun _ => rfl
  have hg : ∀ x, resolveRef items (enterMod m c) (.glob x) = items m x := by
    intro x
    have h := hNoShadow x
    simp only [enterMod] at h
    simp [resolveRef, h, superOf, enterMod]
  refine ⟨hs, hg, fun r hr f hf => ?_⟩
  unfold edgesOf
  rw [List.mem_filterMap]
  refine ⟨r, hr, ?_⟩
  cases r with
  | super x => rw [hs]; exact hf
  | glob x => rw [hg]; exact hf

/-- BUG 5a (variant): a resolver that ignores the local `use super::*;` glob. -/
def resolveRefNoGlob (items : List N → N → Option S) (scope : List N) : Ref N → Option S
  | .super x => items (superOf scope) x
  | .glob x => items scope x

/-- Module segments and item names share one name type. -/
inductive MSeg where
  | m
  | tests
  | helperName
  deriving DecidableEq

inductive TSym where
  | helper
  deriving DecidableEq

/-- `crate::m` defines `helper`; the crate root and `crate::m::tests` define nothing named
    `helper`. -/
def fieldItems : List MSeg → MSeg → Option TSym
  | [.m], .helperName => some .helper
  | _, _ => none

/-- **Theorem 5b (Counter-witness: Not Pushing the Inline Scope Drops the Test Edge):** visiting
    `mod tests` in the scope of `m` itself makes `super` the CRATE ROOT, so `super::helper()`
    resolves to nothing; a resolver that ignores the local `use super::*;` resolves the bare
    `helper()` to nothing — either way the test caller's edge is dropped, while the pushed scope
    with the local glob finds both. -/
theorem counter_witness_no_scope_push_drops_edge :
    edgesOf fieldItems (enterMod [MSeg.m] .tests) [.super .helperName, .glob .helperName] =
      [TSym.helper, TSym.helper] ∧
    edgesOf fieldItems [MSeg.m] [.super .helperName] = [] ∧
    ([Ref.glob MSeg.helperName].filterMap (resolveRefNoGlob fieldItems (enterMod [MSeg.m] .tests))) = [] := by
  decide

/-- Test targets are enabled iff `to_check` holds a `#[cfg(test)]` / aux-test-target symbol;
    a test symbol is compiled only when test targets are enabled. BUG 5b: `testsOn = false`. -/
def testsOn (isTest : S → Bool) (toCheck : List S) : Bool := toCheck.any isTest

def compiledSet (isTest : S → Bool) (on : Bool) (toCheck : List S) : List S :=
  toCheck.filter (fun s => !isTest s || on)

def acceptWith (isTest : S → Bool) (broken : S → Bool) (on : Bool) (toCheck : List S) : Bool :=
  (compiledSet isTest on toCheck).all (fun s => !broken s)

/-- **Theorem 5c (`cfg(test)` Validation Is Sound):** for EVERY `to_check` (direct edits AND
    impacted callers), with test targets enabled exactly when `to_check` holds a test symbol, an
    accepted commit has NO broken symbol in `to_check` — test-only ones included; and whenever
    `to_check` holds a test symbol, the test targets are compiled. -/
theorem cfg_test_validation_sound (isTest broken : S → Bool) (toCheck : List S) :
    (acceptWith isTest broken (testsOn isTest toCheck) toCheck = true → ∀ s ∈ toCheck, broken s = false) ∧
    (∀ s ∈ toCheck, isTest s = true → testsOn isTest toCheck = true) := by
  refine ⟨fun h s hs => ?_, fun s hs ht => List.any_eq_true.mpr ⟨s, hs, ht⟩⟩
  have hin : s ∈ compiledSet isTest (testsOn isTest toCheck) toCheck := by
    unfold compiledSet
    rw [List.mem_filter]
    refine ⟨hs, ?_⟩
    cases ht : isTest s with
    | false => rfl
    | true =>
        have : testsOn isTest toCheck = true := List.any_eq_true.mpr ⟨s, hs, ht⟩
        rw [this]; rfl
  have := (List.all_eq_true.mp h) s hin
  simpa using this

/-- **Theorem 5d (Complete Edges + `cfg(test)` ⇒ No Half-Done Rename Lands):** if the resolver's
    caller set of the edited definition `d` contains every true caller (Theorem 5a), the validator
    checks `to_check = written ++ callers(d)` with test targets enabled as in 5c, and a caller that
    still uses `d`'s old name is broken, then an accepted commit leaves NO true caller of `d` —
    test-only callers in `#[cfg(test)] mod tests` included — broken. -/
theorem complete_edges_reject_half_done_rename [DecidableEq S] (isTest broken : S → Bool)
    (trueCaller : S → Prop) (edgeCallers written : List S)
    (hComplete : ∀ c, trueCaller c → c ∈ edgeCallers) :
    acceptWith isTest broken (testsOn isTest (written ++ edgeCallers)) (written ++ edgeCallers) = true →
      ∀ c, trueCaller c → broken c = false := by
  intro h c hc
  exact (cfg_test_validation_sound isTest broken _).1 h c (List.mem_append_right _ (hComplete c hc))

/-- **Theorem 5e (Counter-witness: Skipping `cfg(test)` Lands a Test-Only Error):** a `to_check`
    holding only a broken `#[cfg(test)]` symbol is accepted when test targets are skipped and
    rejected by the real validator. -/
theorem counter_witness_skip_cfg_test :
    acceptWith (fun _ : Unit => true) (fun _ => true) false [()] = true ∧
    acceptWith (fun _ : Unit => true) (fun _ => true) (testsOn (fun _ : Unit => true) [()]) [()] = false := by
  decide

end InlineMod

/-! ## 6. Parent-death / stdin-EOF sidecar watchdog -/

section Sidecar

inductive Reader where
  | blocked   -- in `read(stdin)`
  | woken     -- the kernel returned EOF
  | gone
  deriving DecidableEq

structure Sc where
  parentAlive : Bool
  alive : Bool
  reader : Reader
  running : Bool
  pending : Bool
  children : Nat
  ticks : Nat

def sc0 : Sc :=
  { parentAlive := true, alive := true, reader := .blocked, running := false, pending := false,
    children := 0, ticks := 0 }

/-- The real two-thread sidecar (dedicated reader + worker), any number of child processes per job.
    Scheduling assumption (urgency): time does not advance while a thread woken by EOF is
    runnable. -/
inductive Step : Sc → Sc → Prop where
  | send (s : Sc) : s.parentAlive = true → s.alive = true → Step s { s with pending := true }
  | start (s : Sc) (k : Nat) : s.alive = true → s.running = false → s.pending = true →
      Step s { s with running := true, pending := false, children := k }
  | finish (s : Sc) : s.alive = true → s.running = true → Step s { s with running := false, children := 0 }
  | parentDies (s : Sc) : s.parentAlive = true →
      Step s { s with parentAlive := false,
                      reader := if s.alive && s.reader == .blocked then .woken else s.reader }
  | readerExit (s : Sc) : s.alive = true → s.reader = .woken →
      Step s { s with alive := false, reader := .gone, running := false, pending := false, children := 0 }
  | tick (s : Sc) : s.parentAlive = false → (s.alive = true ∨ s.children > 0) →
      ¬ (s.alive = true ∧ s.reader = .woken) → Step s { s with ticks := s.ticks + 1 }

inductive Reachable (step : Sc → Sc → Prop) : Sc → Prop where
  | init : Reachable step sc0
  | step {s t : Sc} : Reachable step s → step s t → Reachable step t

/-- The watchdog invariant. -/
def ScInv (s : Sc) : Prop :=
  s.ticks = 0 ∧
  (s.parentAlive = true → s.alive = true ∧ s.reader = .blocked) ∧
  (s.parentAlive = false → s.alive = true → s.reader = .woken) ∧
  (s.alive = false → s.children = 0 ∧ s.reader = .gone)

theorem scInv_step {s t : Sc} (hI : ScInv s) (h : Step s t) : ScInv t := by
  obtain ⟨h0, h1, h2, h3⟩ := hI
  cases h with
  | send hp ha => exact ⟨h0, h1, h2, h3⟩
  | start k ha _ _ =>
      refine ⟨h0, h1, h2, fun hd => ?_⟩
      simp at hd; rw [ha] at hd; cases hd
  | finish ha _ => exact ⟨h0, h1, h2, fun hd => by simp at hd; rw [ha] at hd; cases hd⟩
  | parentDies hp =>
      obtain ⟨ha, hr⟩ := h1 hp
      refine ⟨h0, fun h => by simp at h, fun _ _ => by simp [ha, hr], fun hd => ?_⟩
      simp at hd; rw [ha] at hd; cases hd
  | readerExit ha hr =>
      refine ⟨h0, fun hp => ?_, fun _ h => by simp at h, fun _ => ⟨rfl, rfl⟩⟩
      exact absurd hr (by rw [(h1 hp).2]; decide)
  | tick hp hlive hnw =>
      exfalso
      rcases hlive with ha | hc
      · exact hnw ⟨ha, h2 hp ha⟩
      · cases hal : s.alive with
        | true => exact hnw ⟨hal, h2 hp hal⟩
        | false => have := (h3 hal).1; omega

/-- **Theorem 6 (Zero Orphans on Parent Death):** along EVERY execution of the two-thread sidecar
    (any number of requests, jobs of any length — runaway jobs included — and any number of child
    processes per job), time never advances past parent death while the sidecar or a child lives
    (`ticks = 0`), a dead sidecar leaves no child process, the sidecar never exits while the parent
    lives, and after parent death the EOF exit is ALWAYS enabled for a live sidecar. -/
theorem no_orphan_on_parent_death :
    ∀ s, Reachable Step s →
      s.ticks = 0 ∧ (s.alive = false → s.children = 0) ∧ (s.parentAlive = true → s.alive = true) ∧
      (s.parentAlive = false → s.alive = true →
        Step s { s with alive := false, reader := .gone, running := false, pending := false, children := 0 }) := by
  intro s hR
  have hI : ScInv s := by
    induction hR with
    | init => exact ⟨rfl, fun _ => ⟨rfl, rfl⟩, fun h => by simp [sc0] at h, fun h => by simp [sc0] at h⟩
    | step _ hst ih => exact scInv_step ih hst
  obtain ⟨h0, h1, h2, h3⟩ := hI
  exact ⟨h0, fun h => (h3 h).1, fun h => (h1 h).1, fun hp ha => .readerExit s ha (h2 hp ha)⟩

/-- BUG 6: the single-threaded sidecar reads stdin only between jobs: parent death wakes nobody
    while a job runs, and time may advance. -/
inductive StepST : Sc → Sc → Prop where
  | send (s : Sc) : s.parentAlive = true → s.alive = true → s.running = false → StepST s { s with pending := true }
  | start (s : Sc) (k : Nat) : s.alive = true → s.running = false → s.pending = true →
      StepST s { s with running := true, pending := false, children := k }
  | finish (s : Sc) : s.alive = true → s.running = true → StepST s { s with running := false, children := 0 }
  | parentDies (s : Sc) : s.parentAlive = true → StepST s { s with parentAlive := false }
  | eofBetweenJobs (s : Sc) : s.alive = true → s.running = false → s.parentAlive = false →
      StepST s { s with alive := false, reader := .gone, pending := false }
  | tick (s : Sc) : s.parentAlive = false → (s.alive = true ∨ s.children > 0) →
      ¬ (s.alive = true ∧ s.running = false) → StepST s { s with ticks := s.ticks + 1 }

def orphanState (n : Nat) : Sc :=
  { parentAlive := false, alive := true, reader := .blocked, running := true, pending := false,
    children := 1, ticks := n }

theorem orphan_reachable : ∀ n, Reachable StepST (orphanState n) := by
  intro n
  induction n with
  | zero =>
      have h1 : Reachable StepST { sc0 with pending := true } := .step .init (.send sc0 rfl rfl rfl)
      have h2 : Reachable StepST { sc0 with pending := false, running := true, children := 1 } :=
        .step h1 (.start _ 1 rfl rfl rfl)
      exact .step h2 (.parentDies _ rfl)
  | succ n ih =>
      exact .step ih (.tick (orphanState n) rfl (Or.inl rfl) (by simp [orphanState]))

/-- **Theorem 6b (Counter-witness: Single-Threaded Sidecar Is Orphaned):** for EVERY bound `n`, the
    single-threaded sidecar reaches a state where the parent is dead, the sidecar and its child are
    still running (a runaway job at 100% CPU) and `n` ticks have elapsed. -/
theorem counter_witness_single_thread_orphan :
    ∀ n, ∃ s, Reachable StepST s ∧ s.parentAlive = false ∧ s.alive = true ∧ s.children = 1 ∧ s.ticks = n :=
  fun n => ⟨orphanState n, orphan_reachable n, rfl, rfl, rfl, rfl⟩

end Sidecar

end SACE.RustScaleAndSafety
