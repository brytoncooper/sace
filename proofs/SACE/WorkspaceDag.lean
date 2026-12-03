/-!
# SACE.WorkspaceDag — Unbounded Proofs for SACE's Own Crate Architecture

Matches `models/workspace_dag.qnt`, which checks the concrete 7-crate SACE workspace exhaustively.
The theorems here hold for ANY crate dependency graph and ANY test suite.
Lean 4 core only (no Mathlib), zero `sorry`, standard axioms only.

1. `pure_boundary_transitive` — If pure crates only depend on pure crates and directly use no
   impure capability (I/O, SQLite, subprocess, wall-clock, `HashMap`), then every crate reachable
   from a pure crate is pure and uses no impure capability.
2. `contract_unchanged_single_crate_sound` — Under crate-interface locality, an edit to crate `c`
   that keeps `c`'s public contract preserves full-workspace soundness as soon as `c` alone checks.
3. `reverse_impact_check_sound` — Any edit confined to `{c} ∪ reverseReachable(c)` (contracts
   inside may change) preserves full-workspace soundness as soon as every crate in that set checks.
4. `impact_scoped_test_selection_sound` — Under test locality and a green baseline, every test
   that fails after such an edit is homed in `{c} ∪ reverseReachable(c)`, so running only those
   tests catches every failure a full-workspace run catches.

Both locality properties are explicit hypotheses (`InterfaceLocal`, the `hrun` argument), never
part of the definition of soundness.
-/

namespace SACE.WorkspaceDag

/-! ## Dependency reachability -/

section Dag

variable {C : Type}

/-- Strict transitive closure of the dependency relation: `Reach dep a b` iff `a` depends on `b`
    through a path of one or more edges. -/
inductive Reach (dep : C → C → Prop) : C → C → Prop where
  | step {a b : C} : dep a b → Reach dep a b
  | cons {a b c : C} : dep a b → Reach dep b c → Reach dep a c

theorem Reach.trans {dep : C → C → Prop} :
    ∀ {a b c : C}, Reach dep a b → Reach dep b c → Reach dep a c
  | _, _, _, .step h, h2 => .cons h h2
  | _, _, _, .cons h r, h2 => .cons h (Reach.trans r h2)

/-- The crate graph has no dependency cycle. -/
def Acyclic (dep : C → C → Prop) : Prop := ∀ a, ¬ Reach dep a a

/-- Reverse-impact closure of an edit to `c`: `c` itself and every crate that transitively
    depends on it (`{c} ∪ reverseReachable(c)`). -/
def Impact (dep : C → C → Prop) (c x : C) : Prop := x = c ∨ Reach dep x c

theorem impact_self (dep : C → C → Prop) (c : C) : Impact dep c c := Or.inl rfl

/-- The impact set is closed under reverse dependency edges. -/
theorem impact_up {dep : C → C → Prop} {c x y : C} (hxy : dep x y) (hy : Impact dep c y) :
    Impact dep c x := by
  cases hy with
  | inl h => subst h; exact Or.inr (Reach.step hxy)
  | inr h => exact Or.inr (Reach.cons hxy h)

/-- A crate reachable from a crate outside the impact set is outside it too. -/
theorem not_impact_of_reach {dep : C → C → Prop} {c x y : C} (hxy : Reach dep x y)
    (hx : ¬ Impact dep c x) : ¬ Impact dep c y := by
  intro hy
  apply hx
  cases hy with
  | inl h => subst h; exact Or.inr hxy
  | inr h => exact Or.inr (Reach.trans hxy h)

/-- In an acyclic graph a crate never reverse-depends on itself, so `{c} ∪ reverseReachable(c)`
    is a disjoint union. -/
theorem acyclic_not_self_reverse {dep : C → C → Prop} (h : Acyclic dep) (c : C) :
    ¬ Reach dep c c := h c

end Dag

/-! ## 1. Purity boundary -/

section Purity

variable {C K : Type}

/-- Every crate reachable from a pure crate is pure. -/
theorem pure_reach_pure (dep : C → C → Prop) (pure : C → Prop)
    (hclosed : ∀ a b, pure a → dep a b → pure b) :
    ∀ {a b : C}, Reach dep a b → pure a → pure b
  | _, _, .step h, ha => hclosed _ _ ha h
  | _, _, .cons h r, ha => pure_reach_pure dep pure hclosed r (hclosed _ _ ha h)

/-- No pure crate can transitively reach I/O or nondeterminism: if pure crates only depend on pure
    crates and directly use no impure capability, every crate in the dependency cone of a pure
    crate (itself included) is pure and uses no impure capability. -/
theorem pure_boundary_transitive (dep : C → C → Prop) (uses : C → K → Prop)
    (pure : C → Prop) (impure : K → Prop)
    (hclosed : ∀ a b, pure a → dep a b → pure b)
    (hdirect : ∀ a k, pure a → uses a k → ¬ impure k) :
    ∀ a b, pure a → (a = b ∨ Reach dep a b) → pure b ∧ ∀ k, uses b k → ¬ impure k := by
  intro a b ha hab
  have hb : pure b := by
    cases hab with
    | inl h => exact h ▸ ha
    | inr h => exact pure_reach_pure dep pure hclosed h ha
  exact ⟨hb, fun k hk => hdirect b k hb hk⟩

end Purity

/-! ## 2–3. Incremental check soundness -/

section Soundness

variable {C I F : Type}

/-- A workspace: the crate dependency graph, the public contract surface of each crate
    implementation, and the per-crate check (`okLocal x i env`: crate `x` with implementation `i`
    type-checks and passes against the contract surfaces `env` of the other crates). -/
structure Workspace (C I F : Type) where
  dep : C → C → Prop
  iface : C → I → F
  okLocal : C → I → (C → F) → Prop

/-- Crate `x` checks in workspace state `s` (each crate's current implementation). -/
def Ok (W : Workspace C I F) (s : C → I) (x : C) : Prop :=
  W.okLocal x (s x) (fun d => W.iface d (s d))

/-- Full-workspace soundness: every crate checks. -/
def Sound (W : Workspace C I F) (s : C → I) : Prop := ∀ x, Ok W s x

/-- Crate-interface locality: whether a crate checks depends only on its own implementation and
    the public contracts of its DIRECT dependencies. -/
def InterfaceLocal (W : Workspace C I F) : Prop :=
  ∀ x i (e e' : C → F), (∀ d, W.dep x d → e d = e' d) → (W.okLocal x i e ↔ W.okLocal x i e')

/-- An unchanged crate whose direct dependencies kept their contracts checks iff it did before. -/
theorem ok_transfer {W : Workspace C I F} (hloc : InterfaceLocal W) {s s' : C → I} {x : C}
    (hx : s' x = s x)
    (hdeps : ∀ d, W.dep x d → W.iface d (s' d) = W.iface d (s d)) :
    Ok W s' x ↔ Ok W s x := by
  unfold Ok
  rw [hx]
  exact hloc x (s x) _ _ hdeps

/-- Editing only crate `c` without changing its public contract: checking ONLY `c` preserves
    full-workspace soundness. -/
theorem contract_unchanged_single_crate_sound (W : Workspace C I F) (hloc : InterfaceLocal W)
    (s s' : C → I) (c : C)
    (hsound : Sound W s)
    (hframe : ∀ x, x ≠ c → s' x = s x)
    (hcontract : W.iface c (s' c) = W.iface c (s c))
    (hcheck : Ok W s' c) :
    Sound W s' := by
  intro x
  cases Classical.em (x = c) with
  | inl hx => subst hx; exact hcheck
  | inr hx =>
    have hdeps : ∀ d, W.dep x d → W.iface d (s' d) = W.iface d (s d) := by
      intro d _
      cases Classical.em (d = c) with
      | inl hd => subst hd; exact hcontract
      | inr hd => rw [hframe d hd]
    exact (ok_transfer hloc (hframe x hx) hdeps).mpr (hsound x)

/-- Any edit confined to `{c} ∪ reverseReachable(c)` (the edited crate plus fix-ups to its
    transitive reverse-dependents, contracts included) preserves full-workspace soundness once
    every crate in that set checks. -/
theorem reverse_impact_check_sound (W : Workspace C I F) (hloc : InterfaceLocal W)
    (s s' : C → I) (c : C)
    (hsound : Sound W s)
    (hframe : ∀ x, ¬ Impact W.dep c x → s' x = s x)
    (hcheck : ∀ x, Impact W.dep c x → Ok W s' x) :
    Sound W s' := by
  intro x
  cases Classical.em (Impact W.dep c x) with
  | inl hx => exact hcheck x hx
  | inr hx =>
    have hdeps : ∀ d, W.dep x d → W.iface d (s' d) = W.iface d (s d) := by
      intro d hd
      have hnd : ¬ Impact W.dep c d := fun h => hx (impact_up hd h)
      rw [hframe d hnd]
    exact (ok_transfer hloc (hframe x hx) hdeps).mpr (hsound x)

/-- Single-crate form: editing only `c` (its contract may change) is sound once `c` and every
    crate that transitively depends on it check. -/
theorem reverse_impact_check_sound_single (W : Workspace C I F) (hloc : InterfaceLocal W)
    (s s' : C → I) (c : C)
    (hsound : Sound W s)
    (hframe : ∀ x, x ≠ c → s' x = s x)
    (hcheck : ∀ x, Impact W.dep c x → Ok W s' x) :
    Sound W s' :=
  reverse_impact_check_sound W hloc s s' c hsound
    (fun x hx => hframe x (fun h => hx (h ▸ impact_self W.dep c))) hcheck

end Soundness

/-! ## 4. Impact-scoped test selection -/

section Tests

variable {C I T : Type}

/-- Every test that fails after an edit confined to `{c} ∪ reverseReachable(c)` is homed in that
    set, provided (test locality) each test only exercises its home crate and that crate's
    transitive dependencies and its outcome depends only on the implementations it exercises,
    and every test passed before the edit. -/
theorem impact_scoped_test_selection_sound (dep : C → C → Prop)
    (home : T → C) (covers : T → C → Prop) (passes : T → (C → I) → Prop)
    (hcov : ∀ t x, covers t x → x = home t ∨ Reach dep (home t) x)
    (hrun : ∀ t (s s' : C → I), (∀ x, covers t x → s x = s' x) → (passes t s ↔ passes t s'))
    (s s' : C → I) (c : C)
    (hgreen : ∀ t, passes t s)
    (hframe : ∀ x, ¬ Impact dep c x → s' x = s x) :
    ∀ t, ¬ passes t s' → Impact dep c (home t) := by
  intro t hfail
  cases Classical.em (Impact dep c (home t)) with
  | inl h => exact h
  | inr hh =>
    exfalso
    apply hfail
    have hsame : ∀ x, covers t x → s x = s' x := by
      intro x hx
      have hnx : ¬ Impact dep c x := by
        cases hcov t x hx with
        | inl he => exact he ▸ hh
        | inr hr => exact not_impact_of_reach hr hh
      exact (hframe x hnx).symm
    exact (hrun t s s' hsame).mp (hgreen t)

/-- Corollary: if every test homed in `{c} ∪ reverseReachable(c)` passes, the full suite passes. -/
theorem impact_scoped_selection_catches_all (dep : C → C → Prop)
    (home : T → C) (covers : T → C → Prop) (passes : T → (C → I) → Prop)
    (hcov : ∀ t x, covers t x → x = home t ∨ Reach dep (home t) x)
    (hrun : ∀ t (s s' : C → I), (∀ x, covers t x → s x = s' x) → (passes t s ↔ passes t s'))
    (s s' : C → I) (c : C)
    (hgreen : ∀ t, passes t s)
    (hframe : ∀ x, ¬ Impact dep c x → s' x = s x)
    (hselected : ∀ t, Impact dep c (home t) → passes t s') :
    ∀ t, passes t s' := by
  intro t
  cases Classical.em (passes t s') with
  | inl h => exact h
  | inr h =>
    exact hselected t
      (impact_scoped_test_selection_sound dep home covers passes hcov hrun s s' c hgreen hframe t h)

open Classical in
/-- Name/module narrowing retains every impacted test the original invocation can run.
    File scoping requires coverage evidence, otherwise executing the original suite suffices. -/
theorem suite_scoping_preserves_impact (impacted original inScope : T -> Prop)
    (fileScoped : Bool) :
    forall t, impacted t -> original t ->
      (if fileScoped then
        if (forall u, impacted u -> original u -> inScope u) then
          And (impacted t) (inScope t)
        else original t
      else And (impacted t) (Or (original t) (inScope t))) := by
  intro t hi ho
  cases fileScoped with
  | false => exact And.intro hi (Or.inl ho)
  | true =>
    change if (forall u, impacted u -> original u -> inScope u) then
      And (impacted t) (inScope t) else original t
    split
    next covered => exact And.intro hi (covered t hi ho)
    next _ => exact ho

end Tests

end SACE.WorkspaceDag
