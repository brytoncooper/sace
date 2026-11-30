/-!
# SACE.TextAndWarmRunner — Unbounded Proofs for the Text-Fallback Router, Passthrough Text
# Containers and Warm `CARGO_TARGET_DIR` Test Slots

The theorems here hold for ALL language, adapter, container, content, contract, path, data, run,
slot and environment-key types, ALL adapter registries (with or without a text fallback), ALL
snapshots, ALL staged write lists, ALL commit sequences and ALL interleavings of concurrent test
runs. Lean 4 core only (no Mathlib), zero `sorry`, standard axioms only.

## Router priority (`RouterAdapter` + optional text fallback)

A registry maps a language to its specific adapter (`get?`) and may carry ONE passthrough text
adapter (`textFallback`). Resolution is `get? lang <|> textFallback`.

1. `specific_dominates_text_fallback` — a registered language always resolves to its specific
   adapter, whatever the fallback is.
2. `fallback_only_for_unregistered` — the fallback is used only when no specific adapter exists.
3. `absent_fallback_fail_closed` — with no fallback, resolution is exactly `get?`, and
   `routeOne` rejects every live item of an unregistered language (the original fail-closed rule).
4. `adding_fallback_conservative` — adding a fallback never changes the verdict for an item of a
   registered language, and every batch the fallback-free router accepts is still accepted (with
   the SAME per-item verdicts) once a fallback is installed.

## Passthrough text containers

Containers are `text` or `code`; a code contract reads only code containers.

5. `text_write_preserves_code_contracts` — committing ANY write list that touches only text
   containers leaves every code container record (hence every code contract verdict) unchanged.
6. `text_commit_preserves_sound` — `CodeSound` is preserved by text commits, and along every
   sequence of accepted commits (text commits, or code commits whose Phase 1 passed on the
   result).
7. `text_code_commits_commute` — a text-only and a code-only write list commute.
8. `passthrough_text_validate_accepts` — the passthrough adapter accepts every text-only batch.

## Warm `CARGO_TARGET_DIR` slots

9. `with_default_target_dir_spec` — `with_default_cargo_target_dir` keeps a caller-supplied
   `CARGO_TARGET_DIR` and otherwise installs the slot's warm dir.
10. `warm_slots_reachable_inv` — on every reachable state of any interleaving of
    acquire / write / release steps of any number of concurrent runs: slots are held
    exclusively and every `repo_root` path still holds its original data.
11. `warm_slot_write_isolated` — a write by one active run never lands in `repo_root` nor in the
    warm target dir of any other active run's slot.
12. `counter_witness_in_tree_target_dir_mutates_repo_root` — a target dir inside `repo_root`
    (the guard dropped) lets a single test write change `repo_root`.
-/

namespace SACE.TextAndWarmRunner

/-! ## Router priority with an optional text fallback -/

section Router

variable {L A I : Type}

/-- The router's adapter registry: specific adapters per language, plus an optional passthrough
    text adapter used for languages no specific adapter claims. -/
structure Registry (L A : Type) where
  get? : L → Option A
  textFallback : Option A

/-- Priority resolution: the specific adapter first, the text fallback second. -/
def resolve (reg : Registry L A) (l : L) : Option A :=
  match reg.get? l with
  | some a => some a
  | none => reg.textFallback

/-- The same registry with its text fallback replaced. -/
def Registry.withFallback (reg : Registry L A) (t : Option A) : Registry L A :=
  { reg with textFallback := t }

theorem specific_dominates_text_fallback (reg : Registry L A) {l : L} {a : A}
    (h : reg.get? l = some a) : resolve reg l = some a := by
  simp [resolve, h]

theorem specific_dominates_any_fallback (reg : Registry L A) (t : Option A) {l : L} {a : A}
    (h : reg.get? l = some a) : resolve (reg.withFallback t) l = some a := by
  simp [resolve, Registry.withFallback, h]

theorem fallback_only_for_unregistered (reg : Registry L A) {l : L} {a : A}
    (h : resolve reg l = some a) (hne : reg.get? l ≠ some a) :
    reg.get? l = none ∧ reg.textFallback = some a := by
  unfold resolve at h
  cases hg : reg.get? l with
  | none => rw [hg] at h; exact ⟨rfl, h⟩
  | some b =>
      rw [hg] at h
      exact absurd (hg.trans h) hne

theorem resolve_unregistered (reg : Registry L A) {l : L} (h : reg.get? l = none) :
    resolve reg l = reg.textFallback := by
  simp [resolve, h]

/-- An item to validate: its language, liveness and payload. -/
structure Item (L I : Type) where
  lang : L
  live : Bool
  payload : I

/-- Dispatch one item; no adapter resolved → reject (fail closed). Dead items pass. -/
def routeOne (reg : Registry L A) (run : A → I → Bool) (it : Item L I) : Bool :=
  match resolve reg it.lang with
  | none => false
  | some a => !it.live || run a it.payload

def routerValidate (reg : Registry L A) (run : A → I → Bool) (items : List (Item L I)) : Bool :=
  items.all (routeOne reg run)

theorem absent_fallback_resolve (reg : Registry L A) (h : reg.textFallback = none) (l : L) :
    resolve reg l = reg.get? l := by
  unfold resolve
  cases reg.get? l <;> simp [h]

theorem absent_fallback_fail_closed (reg : Registry L A) (run : A → I → Bool)
    (hf : reg.textFallback = none) {it : Item L I} (hl : reg.get? it.lang = none) :
    routeOne reg run it = false := by
  unfold routeOne
  rw [absent_fallback_resolve reg hf, hl]

theorem absent_fallback_validate_rejects (reg : Registry L A) (run : A → I → Bool)
    (hf : reg.textFallback = none) {items : List (Item L I)} {it : Item L I}
    (hm : it ∈ items) (hl : reg.get? it.lang = none) :
    routerValidate reg run items = false := by
  unfold routerValidate
  cases hv : items.all (routeOne reg run) with
  | false => rfl
  | true =>
      have := List.all_eq_true.mp hv it hm
      rw [absent_fallback_fail_closed reg run hf hl] at this
      cases this

theorem route_registered_eq (reg : Registry L A) (run : A → I → Bool) (t : Option A)
    {it : Item L I} {a : A} (h : reg.get? it.lang = some a) :
    routeOne (reg.withFallback t) run it = routeOne reg run it := by
  unfold routeOne
  rw [specific_dominates_any_fallback reg t h, specific_dominates_text_fallback reg h]

theorem routeOne_true_resolves (reg : Registry L A) (run : A → I → Bool) {it : Item L I}
    (h : routeOne reg run it = true) : ∃ a, resolve reg it.lang = some a := by
  unfold routeOne at h
  cases hr : resolve reg it.lang with
  | none => rw [hr] at h; cases h
  | some a => exact ⟨a, rfl⟩

/-- Adding a text fallback is conservative: every item of a registered language gets the same
    verdict, and every batch accepted without a fallback is accepted with any fallback, item by
    item with the same verdict. -/
theorem adding_fallback_conservative (reg : Registry L A) (run : A → I → Bool)
    (hf : reg.textFallback = none) (t : Option A) (items : List (Item L I))
    (h : routerValidate reg run items = true) :
    routerValidate (reg.withFallback t) run items = true ∧
    ∀ it ∈ items, routeOne (reg.withFallback t) run it = routeOne reg run it := by
  have hall := List.all_eq_true.mp h
  have heq : ∀ it ∈ items, routeOne (reg.withFallback t) run it = routeOne reg run it := by
    intro it hm
    obtain ⟨a, ha⟩ := routeOne_true_resolves reg run (hall it hm)
    rw [absent_fallback_resolve reg hf] at ha
    exact route_registered_eq reg run t ha
  refine ⟨List.all_eq_true.mpr fun it hm => ?_, heq⟩
  rw [heq it hm]; exact hall it hm

/-- With a fallback installed, an item of an unregistered language is decided by the fallback. -/
theorem fallback_decides_unregistered (reg : Registry L A) (run : A → I → Bool) (t : A)
    {it : Item L I} (h : reg.get? it.lang = none) :
    routeOne (reg.withFallback (some t)) run it = (!it.live || run t it.payload) := by
  unfold routeOne
  rw [resolve_unregistered _ (by simpa [Registry.withFallback] using h)]
  rfl

end Router

/-! ## Passthrough text containers: locality and commit preservation -/

section Text

variable {C V K : Type}

inductive Kind where
  | text
  | code
  deriving DecidableEq

abbrev Snap (C V : Type) := C → V

/-- Staged container writes; lookup is first-wins. -/
abbrev Writes (C V : Type) := List (C × V)

def lookup [DecidableEq C] : Writes C V → C → Option V
  | [], _ => none
  | (y, v) :: rest, x => if y = x then some v else lookup rest x

def written (ws : Writes C V) : List C := ws.map Prod.fst

def commit [DecidableEq C] (s : Snap C V) (ws : Writes C V) : Snap C V :=
  fun x => (lookup ws x).getD (s x)

theorem lookup_none_of_not_mem [DecidableEq C] (ws : Writes C V) (x : C)
    (h : x ∉ written ws) : lookup ws x = none := by
  induction ws with
  | nil => rfl
  | cons hd rest ih =>
      obtain ⟨y, v⟩ := hd
      have hyx : y ≠ x := fun e => h (by simp [written, e])
      have hr : x ∉ written rest := fun hm => h (by simp [written] at hm ⊢; exact Or.inr hm)
      simp [lookup, hyx, ih hr]

theorem commit_unwritten [DecidableEq C] (s : Snap C V) (ws : Writes C V) {x : C}
    (h : x ∉ written ws) : commit s ws x = s x := by
  simp [commit, lookup_none_of_not_mem ws x h]

/-- A write list touches only containers of kind `k`. -/
def OnlyKind (kind : C → Kind) (k : Kind) (ws : Writes C V) : Prop :=
  ∀ x ∈ written ws, kind x = k

/-- Two snapshots agree on every code container. -/
def CodeAgree (kind : C → Kind) (s s' : Snap C V) : Prop :=
  ∀ x, kind x = .code → s x = s' x

/-- A code contract: a consumer and a producer container and a structural compatibility check. -/
structure Contract (C V : Type) where
  consumer : C
  producer : C
  compat : V → V → Bool

/-- A contract is a code contract when both its endpoints are code containers. -/
def IsCode (kind : C → Kind) (k : Contract C V) : Prop :=
  kind k.consumer = .code ∧ kind k.producer = .code

def contractOk (s : Snap C V) (k : Contract C V) : Bool := k.compat (s k.producer) (s k.consumer)

/-- Every code contract in the contract table `ks` holds. -/
def CodeSound (kind : C → Kind) (ks : K → Contract C V) (s : Snap C V) : Prop :=
  ∀ k, IsCode kind (ks k) → contractOk s (ks k) = true

theorem text_write_code_agree [DecidableEq C] (kind : C → Kind) (s : Snap C V) (ws : Writes C V)
    (h : OnlyKind kind .text ws) : CodeAgree kind s (commit s ws) := by
  intro x hx
  have hn : x ∉ written ws := fun hm => by
    have := h x hm
    rw [hx] at this; cases this
  exact (commit_unwritten s ws hn).symm

theorem contract_local {kind : C → Kind} {s s' : Snap C V} (h : CodeAgree kind s s')
    {k : Contract C V} (hk : IsCode kind k) : contractOk s k = contractOk s' k := by
  simp [contractOk, h _ hk.1, h _ hk.2]

/-- Locality: committing a text-only write list leaves every code container unchanged, so every
    code contract has exactly the same verdict before and after. -/
theorem text_write_preserves_code_contracts [DecidableEq C] (kind : C → Kind) (s : Snap C V)
    (ws : Writes C V) (h : OnlyKind kind .text ws) :
    (∀ x, kind x = .code → commit s ws x = s x) ∧
    ∀ k : Contract C V, IsCode kind k → contractOk (commit s ws) k = contractOk s k := by
  have ha := text_write_code_agree kind s ws h
  exact ⟨fun x hx => (ha x hx).symm, fun k hk => (contract_local ha hk).symm⟩

theorem code_sound_of_agree {kind : C → Kind} {ks : K → Contract C V} {s s' : Snap C V}
    (h : CodeAgree kind s s') (hs : CodeSound kind ks s) : CodeSound kind ks s' := by
  intro k hk
  rw [← contract_local h hk]; exact hs k hk

/-- A code commit's Phase 1: every code contract touching a written container holds on the
    overlay. -/
def CodePhase1 [DecidableEq C] (kind : C → Kind) (ks : K → Contract C V) (s : Snap C V)
    (ws : Writes C V) : Prop :=
  ∀ k, IsCode kind (ks k) →
    ((ks k).consumer ∈ written ws ∨ (ks k).producer ∈ written ws) →
    contractOk (commit s ws) (ks k) = true

/-- Accepted commits: text-only commits need no code validation; any other commit must pass the
    code Phase 1 on its overlay of HEAD. -/
inductive Accepted [DecidableEq C] (kind : C → Kind) (ks : K → Contract C V) :
    Snap C V → Snap C V → Prop where
  | text (s : Snap C V) (ws : Writes C V) (h : OnlyKind kind .text ws) :
      Accepted kind ks s (commit s ws)
  | code (s : Snap C V) (ws : Writes C V) (h : CodePhase1 kind ks s ws) :
      Accepted kind ks s (commit s ws)

inductive Steps {α : Type} (R : α → α → Prop) : α → α → Prop where
  | refl (a : α) : Steps R a a
  | step {a b c : α} : R a b → Steps R b c → Steps R a c

theorem text_commit_preserves_sound [DecidableEq C] (kind : C → Kind) (ks : K → Contract C V)
    (s : Snap C V) (ws : Writes C V) (h : OnlyKind kind .text ws) (hs : CodeSound kind ks s) :
    CodeSound kind ks (commit s ws) :=
  code_sound_of_agree (text_write_code_agree kind s ws h) hs

theorem accepted_preserves_sound [DecidableEq C] {kind : C → Kind} {ks : K → Contract C V}
    {s s' : Snap C V} (h : Accepted kind ks s s') (hs : CodeSound kind ks s) :
    CodeSound kind ks s' := by
  cases h with
  | text ws ht => exact text_commit_preserves_sound kind ks s ws ht hs
  | code ws hp =>
      intro k hk
      by_cases hw : (ks k).consumer ∈ written ws ∨ (ks k).producer ∈ written ws
      · exact hp k hk hw
      · have hc : (ks k).consumer ∉ written ws := fun m => hw (Or.inl m)
        have hpd : (ks k).producer ∉ written ws := fun m => hw (Or.inr m)
        simp only [contractOk, commit_unwritten s ws hc, commit_unwritten s ws hpd]
        exact hs k hk

/-- Along every sequence of accepted commits (text commits interleaved with validated code
    commits) every code contract keeps holding. -/
theorem commit_sequence_preserves_code_sound [DecidableEq C] {kind : C → Kind}
    {ks : K → Contract C V} {s s' : Snap C V} (h : Steps (Accepted kind ks) s s')
    (hs : CodeSound kind ks s) : CodeSound kind ks s' := by
  induction h with
  | refl _ => exact hs
  | step hab _ ih => exact ih (accepted_preserves_sound hab hs)

theorem commit_append [DecidableEq C] (s : Snap C V) (ws ws' : Writes C V) :
    commit (commit s ws') ws = commit s (ws ++ ws') := by
  funext x
  induction ws with
  | nil => rfl
  | cons hd rest ih =>
      obtain ⟨y, v⟩ := hd
      by_cases hy : y = x
      · simp [commit, lookup, hy]
      · simp only [commit, lookup, hy, ↓reduceIte, List.cons_append] at ih ⊢
        exact ih

/-- A text-only write list and a code-only write list commute: landing them in either order
    yields the same HEAD. -/
theorem text_code_commits_commute [DecidableEq C] (kind : C → Kind) (s : Snap C V)
    (wt wc : Writes C V) (ht : OnlyKind kind .text wt) (hc : OnlyKind kind .code wc) :
    commit (commit s wt) wc = commit (commit s wc) wt := by
  funext x
  by_cases hx : kind x = .code
  · have hnt : x ∉ written wt := fun m => by have := ht x m; rw [hx] at this; cases this
    simp only [commit, lookup_none_of_not_mem wt x hnt, Option.getD_none]
  · have hnc : x ∉ written wc := fun m => hx (hc x m)
    simp only [commit, lookup_none_of_not_mem wc x hnc, Option.getD_none]

/-- The passthrough text adapter accepts every payload. -/
def passthrough {I : Type} : I → Bool := fun _ => true

theorem passthrough_text_validate_accepts {L A I : Type} (reg : Registry L A) (t : A)
    (run : A → I → Bool) (hrun : ∀ i, run t i = passthrough i) (items : List (Item L I))
    (hun : ∀ it ∈ items, reg.get? it.lang = none) :
    routerValidate (reg.withFallback (some t)) run items = true := by
  refine List.all_eq_true.mpr fun it hm => ?_
  rw [fallback_decides_unregistered reg run t (hun it hm), hrun]
  simp [passthrough]

end Text

/-! ## Warm `CARGO_TARGET_DIR` slots -/

section Warm

variable {Key Val P D R Sl : Type}

/-- A process environment. -/
abbrev Env (Key Val : Type) := List (Key × Val)

def envGet [DecidableEq Key] : Env Key Val → Key → Option Val
  | [], _ => none
  | (k, v) :: rest, x => if k = x then some v else envGet rest x

/-- `TestRunSpec::with_default_cargo_target_dir`: keep a caller-supplied `CARGO_TARGET_DIR`,
    otherwise add the slot's dir. -/
def withDefaultTargetDir [DecidableEq Key] (ct : Key) (env : Env Key Val) (dir : Val) :
    Env Key Val :=
  match envGet env ct with
  | some _ => env
  | none => (ct, dir) :: env

theorem with_default_target_dir_spec [DecidableEq Key] (ct : Key) (env : Env Key Val) (dir : Val) :
    envGet (withDefaultTargetDir ct env dir) ct = some ((envGet env ct).getD dir) ∧
    (∀ v, envGet env ct = some v → withDefaultTargetDir ct env dir = env) ∧
    (∀ k, k ≠ ct → envGet (withDefaultTargetDir ct env dir) k = envGet env k) := by
  unfold withDefaultTargetDir
  cases h : envGet env ct with
  | some v => exact ⟨by simp [h], fun _ _ => rfl, fun _ _ => rfl⟩
  | none =>
      refine ⟨by simp [envGet], ⟨(fun _ hv => nomatch hv), fun k hk => ?_⟩⟩
      have : ct ≠ k := fun e => hk e.symm
      simp [envGet, this]

/-- Filesystem layout: the `repo_root` region, each slot's warm target dir, each run's scratch
    sandbox. -/
structure Layout (P R Sl : Type) where
  repoRoot : P → Prop
  slotDir : Sl → P → Prop
  sandbox : R → P → Prop

/-- The layout guard the runner relies on: warm target dirs and sandboxes live outside
    `repo_root`, and distinct slots have disjoint target dirs. -/
structure LayoutOk (lay : Layout P R Sl) : Prop where
  slot_outside : ∀ k p, lay.slotDir k p → ¬ lay.repoRoot p
  sandbox_outside : ∀ r p, lay.sandbox r p → ¬ lay.repoRoot p
  slots_disjoint : ∀ k k' p, k ≠ k' → lay.slotDir k p → ¬ lay.slotDir k' p
  sandbox_slot_disjoint : ∀ r k p, lay.sandbox r p → ¬ lay.slotDir k p

/-- Runner state: the filesystem and the slot each run holds (warm dirs persist across holders). -/
structure WState (P D R Sl : Type) where
  fs : P → D
  held : R → Option Sl

/-- A run may write `p` iff it lies in its own sandbox or in the warm dir of the slot it holds. -/
def MayWrite (lay : Layout P R Sl) (st : WState P D R Sl) (r : R) (p : P) : Prop :=
  lay.sandbox r p ∨ ∃ k, st.held r = some k ∧ lay.slotDir k p

inductive WStep [DecidableEq P] [DecidableEq R] (lay : Layout P R Sl) :
    WState P D R Sl → WState P D R Sl → Prop where
  /-- Acquire a free slot (no run holds it) for a run holding none. -/
  | acquire (st : WState P D R Sl) (r : R) (k : Sl)
      (hnone : st.held r = none) (hfree : ∀ r', st.held r' ≠ some k) :
      WStep lay st { st with held := fun x => if x = r then some k else st.held x }
  /-- Release whatever slot the run holds (its warm dir keeps its contents). -/
  | release (st : WState P D R Sl) (r : R) :
      WStep lay st { st with held := fun x => if x = r then none else st.held x }
  /-- One write by a test process of run `r`. -/
  | write (st : WState P D R Sl) (r : R) (p : P) (d : D) (h : MayWrite lay st r p) :
      WStep lay st { st with fs := fun x => if x = p then d else st.fs x }

/-- Slots are held exclusively. -/
def SlotExclusive (st : WState P D R Sl) : Prop :=
  ∀ r r' k, st.held r = some k → st.held r' = some k → r = r'

def Inv (lay : Layout P R Sl) (fs0 : P → D) (st : WState P D R Sl) : Prop :=
  SlotExclusive st ∧ ∀ p, lay.repoRoot p → st.fs p = fs0 p

theorem may_write_outside {lay : Layout P R Sl} (hl : LayoutOk lay) {st : WState P D R Sl}
    {r : R} {p : P} (h : MayWrite lay st r p) : ¬ lay.repoRoot p := by
  rcases h with hs | ⟨k, _, hk⟩
  · exact hl.sandbox_outside r p hs
  · exact hl.slot_outside k p hk

theorem wstep_preserves_inv [DecidableEq P] [DecidableEq R] {lay : Layout P R Sl}
    (hl : LayoutOk lay) {fs0 : P → D} {st st' : WState P D R Sl} (h : WStep lay st st')
    (hi : Inv lay fs0 st) : Inv lay fs0 st' := by
  obtain ⟨hx, hr⟩ := hi
  cases h with
  | acquire r k hnone hfree =>
      refine ⟨fun a b j ha hb => ?_, hr⟩
      simp only at ha hb
      by_cases har : a = r <;> by_cases hbr : b = r
      · rw [har, hbr]
      · simp only [har, hbr, ↓reduceIte] at ha hb
        cases ha; exact absurd hb (hfree b)
      · simp only [har, hbr, ↓reduceIte] at ha hb
        cases hb; exact absurd ha (hfree a)
      · simp only [har, hbr, ↓reduceIte] at ha hb
        exact hx a b j ha hb
  | release r =>
      refine ⟨fun a b j ha hb => ?_, hr⟩
      simp only at ha hb
      by_cases har : a = r
      · simp only [har, ↓reduceIte] at ha; cases ha
      · by_cases hbr : b = r
        · simp only [hbr, ↓reduceIte] at hb; cases hb
        · simp only [har, hbr, ↓reduceIte] at ha hb
          exact hx a b j ha hb
  | write r p d hw =>
      refine ⟨hx, fun q hq => ?_⟩
      have hne : q ≠ p := fun e => may_write_outside hl hw (e ▸ hq)
      simp only [hne, ↓reduceIte]
      exact hr q hq

/-- On every reachable state of every interleaving of concurrent runs (any number of runs and
    slots), slots are held exclusively and `repo_root` is byte-for-byte unchanged. -/
theorem warm_slots_reachable_inv [DecidableEq P] [DecidableEq R] {lay : Layout P R Sl}
    (hl : LayoutOk lay) (fs0 : P → D) {st : WState P D R Sl}
    (h : Steps (WStep lay) ⟨fs0, fun _ => none⟩ st) : Inv lay fs0 st := by
  have h0 : Inv lay fs0 ⟨fs0, fun _ => none⟩ := ⟨(fun _ _ _ ha _ => by cases ha), fun _ _ => rfl⟩
  suffices ∀ a b, Steps (WStep lay) a b → Inv lay fs0 a → Inv lay fs0 b from this _ _ h h0
  intro a b hab
  induction hab with
  | refl _ => exact id
  | step hs _ ih => exact fun hi => ih (wstep_preserves_inv hl hs hi)

theorem repo_root_immutable [DecidableEq P] [DecidableEq R] {lay : Layout P R Sl}
    (hl : LayoutOk lay) (fs0 : P → D) {st : WState P D R Sl}
    (h : Steps (WStep lay) ⟨fs0, fun _ => none⟩ st) {p : P} (hp : lay.repoRoot p) :
    st.fs p = fs0 p :=
  (warm_slots_reachable_inv hl fs0 h).2 p hp

/-- Write isolation: on a reachable state, a path a run may write is outside `repo_root` and
    outside the warm target dir of every slot held by a DIFFERENT run. -/
theorem warm_slot_write_isolated [DecidableEq P] [DecidableEq R] {lay : Layout P R Sl}
    (hl : LayoutOk lay) (fs0 : P → D) {st : WState P D R Sl}
    (h : Steps (WStep lay) ⟨fs0, fun _ => none⟩ st) {r r' : R} {k' : Sl} {p : P}
    (hw : MayWrite lay st r p) (hrr : r ≠ r') (hk' : st.held r' = some k') :
    ¬ lay.repoRoot p ∧ ¬ lay.slotDir k' p := by
  refine ⟨may_write_outside hl hw, fun hp => ?_⟩
  have hx := (warm_slots_reachable_inv hl fs0 h).1
  rcases hw with hs | ⟨k, hk, hkp⟩
  · exact hl.sandbox_slot_disjoint r k' p hs hp
  · by_cases hkk : k = k'
    · subst hkk; exact hrr (hx r r' k hk hk')
    · exact hl.slots_disjoint k k' p hkk hkp hp

/-- The default `CARGO_TARGET_DIR` a slot holder builds into is outside `repo_root`. -/
theorem default_target_dir_outside [DecidableEq Key] {lay : Layout P R Sl} (hl : LayoutOk lay)
    (ct : Key) (env : Env Key P) (k : Sl) (dir : P) (hd : lay.slotDir k dir)
    (hnone : envGet env ct = none) :
    envGet (withDefaultTargetDir ct env dir) ct = some dir ∧ ¬ lay.repoRoot dir := by
  refine ⟨?_, hl.slot_outside k dir hd⟩
  have := (with_default_target_dir_spec ct env dir).1
  rw [hnone] at this; exact this

/-! ### Counter-witness: an in-tree target dir mutates `repo_root` -/

/-- Paths: a source file in `repo_root`, and `repo_root/target` (also inside `repo_root`). -/
inductive CPath where
  | src
  | target
  deriving DecidableEq

def badLayout : Layout CPath Unit Unit where
  repoRoot := fun _ => True
  slotDir := fun _ p => p = .target
  sandbox := fun _ _ => False

def cfs0 : CPath → Nat := fun _ => 0

theorem bad_layout_not_ok : ¬ LayoutOk badLayout :=
  fun h => h.slot_outside () .target rfl trivial

theorem counter_witness_in_tree_target_dir_mutates_repo_root :
    ∃ st, Steps (WStep badLayout) ⟨cfs0, fun _ => none⟩ st ∧
      badLayout.repoRoot .target ∧ st.fs .target ≠ cfs0 .target := by
  let st1 : WState CPath Nat Unit Unit :=
    { fs := cfs0, held := fun x => if x = () then some () else (fun _ => none) x }
  have s1 : WStep badLayout ⟨cfs0, fun _ => none⟩ st1 :=
    WStep.acquire _ () () rfl (fun _ h => by cases h)
  let st2 : WState CPath Nat Unit Unit :=
    { st1 with fs := fun x => if x = CPath.target then 1 else st1.fs x }
  have s2 : WStep badLayout st1 st2 :=
    WStep.write st1 () .target 1 (Or.inr ⟨(), rfl, rfl⟩)
  exact ⟨st2, Steps.step s1 (Steps.step s2 (Steps.refl _)), trivial, by decide⟩

end Warm

end SACE.TextAndWarmRunner
