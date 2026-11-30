/-!
# SACE.MergeResolutions — Unbounded Proofs for N-Way Merge with Manual Conflict Resolutions

`merge_commits_with_resolutions` / `merge_into_ref_with_resolutions` (the `resolutions` argument
of `merge_branches`, issue #57). The theorems hold for ALL symbol and body types (with decidable
equality), ALL base snapshots, ALL lists of parent snapshots (N = 0, 1, 2, 3, ... parents), ALL
resolution lists, ALL finite symbol universes and ALL semantic validators. Lean 4 core only
(no Mathlib), zero `sorry`, standard axioms only.

## Model

* `causalMerge base ps s` — per-symbol N-way causal merge against the common base: the bodies of
  the parents that edited `s` (differ from `base s`); none → `clean (base s)`; all editors agree
  → `clean b`; two editors disagree → `conflict` (a genuine `SymbolConflict`).
* `mergeWithResolutions valid syms base ps res` — the resolution protocol:
  1. reject (`none`) if some resolution key is not a genuine conflict;
  2. reject if some conflicting symbol of `syms` has no resolution;
  3. `merged s` = the resolution for conflicts, the causal-merge value otherwise;
  4. reject unless `valid merged = true`; otherwise commit `merged`.

## Theorems

1. `resolution_preserves_orthogonal_symbols` — applying ANY resolution list (in particular one
   restricted to conflicting symbols) leaves every non-conflicting symbol's merged value equal to
   the standard causal merge; a committed merge does the same.
2. `extraneous_resolution_rejected` — a resolution key outside the genuine conflict set makes
   `mergeWithResolutions` return `none`.
3. `unresolved_conflict_rejected` — an unresolved conflict in `syms` makes it return `none`.
4. `resolved_merge_sound` — an accepted merge resolves every conflict of `syms` (with exactly the
   supplied body), has only conflict keys, passes `valid`, and preserves every non-conflicting
   edit of every parent.
5. `counter_witness_*` — the two planted Quint bugs (apply extraneous keys; skip validation of
   resolved symbols) really break the corresponding guarantee on a concrete instance.
-/

namespace SACE.MergeResolutions

/-- Per-symbol outcome of the standard causal merge. -/
inductive Outcome (Body : Type) where
  | clean (b : Body)
  | conflict
  deriving DecidableEq, Repr

def Outcome.isConflict {Body : Type} : Outcome Body → Bool
  | .clean _ => false
  | .conflict => true

variable {Sym Body : Type} [DecidableEq Sym] [DecidableEq Body]

/-- Bodies written by the parents that edited `s` (i.e. differ from the base). -/
def edits (base : Sym → Body) (ps : List (Sym → Body)) (s : Sym) : List Body :=
  (ps.map (fun p => p s)).filter (fun b => decide (b ≠ base s))

/-- Standard N-way causal merge of one symbol. -/
def causalMerge (base : Sym → Body) (ps : List (Sym → Body)) (s : Sym) : Outcome Body :=
  match edits base ps s with
  | [] => .clean (base s)
  | b :: rest => if rest.all (fun x => decide (x = b)) then .clean b else .conflict

/-- Resolution lookup (first binding wins). -/
def lookupRes (res : List (Sym × Body)) (s : Sym) : Option Body :=
  match res with
  | [] => none
  | (k, v) :: rest => if k = s then some v else lookupRes rest s

/-- The merged snapshot: resolutions for conflicts, causal-merge value otherwise. -/
def applyRes (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (s : Sym) : Body :=
  match causalMerge base ps s with
  | .clean b => b
  | .conflict => (lookupRes res s).getD (base s)

/-- `merge_into_ref_with_resolutions`: `none` = rejected, `some snap` = committed `snap`. -/
def mergeWithResolutions (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body)) :
    Option (Sym → Body) :=
  if res.all (fun kv => (causalMerge base ps kv.1).isConflict) then
    if syms.all (fun s => !(causalMerge base ps s).isConflict || (lookupRes res s).isSome) then
      if valid (applyRes base ps res) then some (applyRes base ps res) else none
    else none
  else none

/-! ### Lemmas -/

omit [DecidableEq Sym] in
theorem mem_edits {base : Sym → Body} {ps : List (Sym → Body)} {s : Sym} {p : Sym → Body}
    (hp : p ∈ ps) (hne : p s ≠ base s) : p s ∈ edits base ps s := by
  unfold edits
  rw [List.mem_filter]
  exact ⟨List.mem_map.mpr ⟨p, hp, rfl⟩, by simpa using hne⟩

omit [DecidableEq Sym] in
/-- A parent's edit of a cleanly merged symbol IS the merged value (orthogonal edits survive). -/
theorem clean_eq_parent_edit {base : Sym → Body} {ps : List (Sym → Body)} {s : Sym}
    {b : Body} (hclean : causalMerge base ps s = .clean b)
    {p : Sym → Body} (hp : p ∈ ps) (hne : p s ≠ base s) : b = p s := by
  have hmem := mem_edits hp hne
  unfold causalMerge at hclean
  revert hmem
  cases he : edits base ps s with
  | nil => intro hmem; cases hmem
  | cons b0 rest =>
    intro hmem
    rw [he] at hclean
    simp only at hclean
    by_cases hall : (rest.all fun x => decide (x = b0)) = true
    · simp only [hall, ↓reduceIte] at hclean
      cases hclean
      cases List.mem_cons.mp hmem with
      | inl h => exact h.symm
      | inr h =>
        have := List.all_eq_true.mp hall _ h
        simp at this
        exact this.symm
    · simp only [hall] at hclean
      cases hclean

omit [DecidableEq Body] in
theorem lookupRes_some_mem {res : List (Sym × Body)} {s : Sym} {v : Body}
    (h : lookupRes res s = some v) : (s, v) ∈ res := by
  induction res with
  | nil => cases h
  | cons kv rest ih =>
    obtain ⟨k, w⟩ := kv
    unfold lookupRes at h
    by_cases hk : k = s
    · simp only [hk, ↓reduceIte] at h
      cases h; subst hk
      exact List.mem_cons_self
    · simp only [hk, ↓reduceIte] at h
      exact List.mem_cons_of_mem _ (ih h)

/-- Shape of an accepted merge. -/
theorem accepted_inv {valid : (Sym → Body) → Bool} {syms : List Sym} {base : Sym → Body}
    {ps : List (Sym → Body)} {res : List (Sym × Body)} {snap : Sym → Body}
    (h : mergeWithResolutions valid syms base ps res = some snap) :
    (∀ kv ∈ res, (causalMerge base ps kv.1).isConflict = true) ∧
    (∀ s ∈ syms, (causalMerge base ps s).isConflict = true → (lookupRes res s).isSome = true) ∧
    valid (applyRes base ps res) = true ∧
    snap = applyRes base ps res := by
  unfold mergeWithResolutions at h
  by_cases h1 : (res.all fun kv => (causalMerge base ps kv.1).isConflict) = true
  · simp only [h1, ↓reduceIte] at h
    by_cases h2 : (syms.all fun s =>
        !(causalMerge base ps s).isConflict || (lookupRes res s).isSome) = true
    · simp only [h2, ↓reduceIte] at h
      by_cases h3 : valid (applyRes base ps res) = true
      · simp only [h3, ↓reduceIte] at h
        cases h
        refine ⟨fun kv hkv => List.all_eq_true.mp h1 kv hkv, ?_, h3, rfl⟩
        intro s hs hc
        have := List.all_eq_true.mp h2 s hs
        rw [hc] at this
        simpa using this
      · simp only [h3] at h; cases h
    · simp only [h2] at h; cases h
  · simp only [h1] at h; cases h

/-! ### Theorem 1: orthogonal symbols are untouched by resolutions -/

/-- **`resolution_preserves_orthogonal_symbols`**: for ANY resolution list (in particular one
    restricted to conflicting symbols), every non-conflicting symbol's merged value is exactly
    the standard causal merge value — and so is a committed merge's. -/
theorem resolution_preserves_orthogonal_symbols (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (_hrestricted : ∀ kv ∈ res, (causalMerge base ps kv.1).isConflict = true)
    (s : Sym) (b : Body) (hclean : causalMerge base ps s = .clean b) :
    applyRes base ps res s = b ∧
    (∀ snap, mergeWithResolutions valid syms base ps res = some snap → snap s = b) := by
  have happ : applyRes base ps res s = b := by
    unfold applyRes; rw [hclean]
  refine ⟨happ, fun snap h => ?_⟩
  rw [(accepted_inv h).2.2.2]
  exact happ

/-! ### Theorem 2: extraneous keys are rejected -/

/-- **`extraneous_resolution_rejected`**: a resolution key that is not a genuine conflict makes
    the merge reject — it can never silently overwrite a non-conflicting symbol. -/
theorem extraneous_resolution_rejected (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (h : ∃ kv ∈ res, (causalMerge base ps kv.1).isConflict = false) :
    mergeWithResolutions valid syms base ps res = none := by
  obtain ⟨kv, hkv, hnc⟩ := h
  cases hm : mergeWithResolutions valid syms base ps res with
  | none => rfl
  | some snap =>
    have := (accepted_inv hm).1 kv hkv
    rw [hnc] at this
    cases this

/-- An unresolved genuine conflict makes the merge reject (no silent conflict drop). -/
theorem unresolved_conflict_rejected (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (s : Sym) (hs : s ∈ syms) (hc : causalMerge base ps s = .conflict)
    (hnone : lookupRes res s = none) :
    mergeWithResolutions valid syms base ps res = none := by
  cases hm : mergeWithResolutions valid syms base ps res with
  | none => rfl
  | some snap =>
    have := (accepted_inv hm).2.1 s hs (by rw [hc]; rfl)
    rw [hnone] at this
    cases this

/-- A failing validator makes the merge reject, whatever the resolutions. -/
theorem invalid_resolution_rejected (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (hinv : valid (applyRes base ps res) = false) :
    mergeWithResolutions valid syms base ps res = none := by
  cases hm : mergeWithResolutions valid syms base ps res with
  | none => rfl
  | some snap =>
    have := (accepted_inv hm).2.2.1
    rw [hinv] at this
    cases this

/-! ### Theorem 3: soundness of a committed resolved merge -/

/-- **`resolved_merge_sound`**: if the merge commits `snap`, then
    (a) every resolution key is a genuine conflict,
    (b) every conflict of `syms` has a resolution and `snap` holds exactly that body,
    (c) `valid snap = true`, and
    (d) every non-conflicting edit of every parent is preserved verbatim. -/
theorem resolved_merge_sound (valid : (Sym → Body) → Bool) (syms : List Sym)
    (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body)) (snap : Sym → Body)
    (h : mergeWithResolutions valid syms base ps res = some snap) :
    (∀ kv ∈ res, (causalMerge base ps kv.1).isConflict = true) ∧
    (∀ s ∈ syms, causalMerge base ps s = .conflict →
      ∃ b, lookupRes res s = some b ∧ (s, b) ∈ res ∧ snap s = b) ∧
    valid snap = true ∧
    (∀ p ∈ ps, ∀ s, causalMerge base ps s ≠ .conflict → p s ≠ base s → snap s = p s) := by
  obtain ⟨hkeys, hres, hvalid, hsnap⟩ := accepted_inv h
  subst hsnap
  refine ⟨hkeys, ?_, hvalid, ?_⟩
  · intro s hs hc
    have hsome := hres s hs (by rw [hc]; rfl)
    cases hl : lookupRes res s with
    | none => rw [hl] at hsome; cases hsome
    | some b =>
      refine ⟨b, rfl, lookupRes_some_mem hl, ?_⟩
      unfold applyRes; rw [hc, hl]; rfl
  · intro p hp s hnc hne
    cases hcm : causalMerge base ps s with
    | conflict => exact absurd hcm hnc
    | clean b =>
      have : applyRes base ps res s = b := by unfold applyRes; rw [hcm]
      rw [this]
      exact clean_eq_parent_edit hcm hp hne

/-! ### Counter-witnesses for the planted Quint bugs -/

/-- Bug `merge_res_bug_allow_extraneous`: apply every resolution key, conflicting or not. -/
def applyResBuggy (base : Sym → Body) (ps : List (Sym → Body)) (res : List (Sym × Body))
    (s : Sym) : Body :=
  match lookupRes res s with
  | some v => v
  | none => applyRes base ps res s

/-- Two parents; parent 1 edits symbol 0 to 1, parent 2 leaves it alone: clean merge = 1.
    An extraneous resolution `0 ↦ 7` silently overwrites the orthogonal edit under the bug,
    while the real protocol rejects it. -/
theorem counter_witness_allow_extraneous :
    let base : Nat → Nat := fun _ => 0
    let p1 : Nat → Nat := fun s => if s = 0 then 1 else 0
    let p2 : Nat → Nat := fun _ => 0
    causalMerge base [p1, p2] 0 = .clean 1 ∧
    applyResBuggy base [p1, p2] [(0, 7)] 0 = 7 ∧
    mergeWithResolutions (fun _ => true) [0] base [p1, p2] [(0, 7)] = none := by
  decide

/-- Bug `merge_res_bug_skip_validation`: commit the resolved snapshot without validating it. -/
def mergeSkipValidation (syms : List Sym) (base : Sym → Body) (ps : List (Sym → Body))
    (res : List (Sym × Body)) : Option (Sym → Body) :=
  if res.all (fun kv => (causalMerge base ps kv.1).isConflict) then
    if syms.all (fun s => !(causalMerge base ps s).isConflict || (lookupRes res s).isSome) then
      some (applyRes base ps res)
    else none
  else none

/-- Symbol 0 conflicts (1 vs 2); the validator forbids body 1 for symbol 0. Resolving to 1 is
    committed by the buggy merge although `valid` fails; the real protocol rejects it. -/
theorem counter_witness_skip_validation :
    let base : Nat → Nat := fun _ => 0
    let p1 : Nat → Nat := fun s => if s = 0 then 1 else 0
    let p2 : Nat → Nat := fun s => if s = 0 then 2 else 0
    let valid : (Nat → Nat) → Bool := fun snap => snap 0 != 1
    (mergeSkipValidation [0] base [p1, p2] [(0, 1)]).map (fun snap => valid snap) = some false ∧
    mergeWithResolutions valid [0] base [p1, p2] [(0, 1)] = none := by
  decide

end SACE.MergeResolutions
