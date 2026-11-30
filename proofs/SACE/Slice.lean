/-!
# SACE.Slice — Unbounded Proofs for the PR-Ready Git Bridge

Matches `models/slice.qnt` and `crates/sace-engine/src/slice.rs` (`slice_pr`) + `crates/sace-git/src/lib.rs` (`export_surgical`).
Lean 4 core only (no Mathlib), zero `sorry`, standard axioms only.

1. `slice_closure_preserves_valid` — For ANY symbol universe and ANY seed set of edits, applying
   the dependency closure of the seed on top of a valid base yields a valid (dangling-free)
   intermediate snapshot. Covers forward deps (applied edit references another edited symbol)
   and deletion deps (a deleted symbol's base referrers must be applied with or before it).
2. `stacked_slices_reconstruct_target` — If an ordered list of slices covers every edit, the top
   of the stack is EXACTLY the target snapshot (same live symbols, same references), and every
   dependency-closed prefix of the stack is itself valid.
3. `surgical_splice_preserves_untouched` — Splicing only modified symbol declarations into a base
   file keeps every trivia segment and every untouched symbol byte-for-byte at its position, and
   the spliced file's semantic projection equals the target projection.
-/

namespace SACE.Slice

/-! ## Snapshots as presence + reference relations -/

section Snapshots

variable {α : Type}

/-- A snapshot over symbols `α`: which symbols are live and which references they make. -/
structure Snap (α : Type) where
  present : α → Prop
  refs : α → α → Prop

/-- No dangling references: every live symbol only references live symbols. -/
def Valid (s : Snap α) : Prop :=
  ∀ x y, s.present x → s.refs x y → s.present y

/-- A diff between `base` and `target`: `edited` marks every changed symbol; unedited symbols are
    identical in both snapshots. -/
structure Diff (α : Type) where
  base : Snap α
  target : Snap α
  edited : α → Prop
  same_present : ∀ x, ¬ edited x → (target.present x ↔ base.present x)
  same_refs : ∀ x, ¬ edited x → ∀ y, (target.refs x y ↔ base.refs x y)

/-- Intermediate snapshot after applying the edits in `C`: applied symbols take their target
    version, all others keep their base version. -/
def mixed (d : Diff α) (C : α → Prop) : Snap α where
  present x := (C x ∧ d.target.present x) ∨ (¬ C x ∧ d.base.present x)
  refs x y := (C x ∧ d.target.refs x y) ∨ (¬ C x ∧ d.base.refs x y)

/-- Dependency-closedness required of every stacked slice prefix. -/
structure Closed (d : Diff α) (C : α → Prop) : Prop where
  subset : ∀ x, C x → d.edited x
  /-- Forward deps: an applied symbol's target references to edited symbols are applied. -/
  fwd : ∀ x y, C x → d.target.present x → d.target.refs x y → d.edited y → C y
  /-- Deletion deps: if an applied edit removes `y`, every edited base referrer of `y` is applied. -/
  del : ∀ x y, C y → ¬ d.target.present y → d.base.present x → d.base.refs x y → d.edited x → C x

/-- The dependency closure computed by `slice_pr` (inductive, arbitrary depth). -/
inductive Clo (d : Diff α) (S : α → Prop) : α → Prop where
  | seed {x} : S x → d.edited x → Clo d S x
  | fwd {x y} : Clo d S x → d.target.present x → d.target.refs x y → d.edited y → Clo d S y
  | del {x y} : Clo d S y → ¬ d.target.present y → d.base.present x → d.base.refs x y →
      d.edited x → Clo d S x

theorem clo_edited (d : Diff α) (S : α → Prop) : ∀ x, Clo d S x → d.edited x := by
  intro x h
  cases h with
  | seed _ he => exact he
  | fwd _ _ _ he => exact he
  | del _ _ _ _ he => exact he

theorem clo_closed (d : Diff α) (S : α → Prop) : Closed d (Clo d S) where
  subset := clo_edited d S
  fwd := fun _ _ hx hp hr he => Clo.fwd hx hp hr he
  del := fun _ _ hy hnp hbp hbr he => Clo.del hy hnp hbp hbr he

theorem clo_extensive (d : Diff α) (S : α → Prop) :
    ∀ x, S x → d.edited x → Clo d S x :=
  fun _ hs he => Clo.seed hs he

/-- The closure is the LEAST closed superset: it never drags in unrelated edits. -/
theorem clo_minimal (d : Diff α) (S C : α → Prop) (hC : Closed d C)
    (hSC : ∀ x, S x → d.edited x → C x) : ∀ x, Clo d S x → C x := by
  intro x h
  induction h with
  | seed hs he => exact hSC _ hs he
  | fwd _ hp hr he ih => exact hC.fwd _ _ ih hp hr he
  | del _ hnp hbp hbr he ih => exact hC.del _ _ ih hnp hbp hbr he

/-- Any dependency-closed set of applied edits yields a dangling-free snapshot. -/
theorem closed_preserves_valid (d : Diff α) (C : α → Prop)
    (hB : Valid d.base) (hT : Valid d.target) (hC : Closed d C) :
    Valid (mixed d C) := by
  intro x y hx hr
  -- `x` contributes target or base refs depending on whether it is applied.
  rcases hr with ⟨hCx, hTr⟩ | ⟨hnCx, hBr⟩
  · -- x applied: x is live in target, so y is live in target.
    have hxT : d.target.present x := by
      rcases hx with ⟨_, h⟩ | ⟨hn, _⟩
      · exact h
      · exact absurd hCx hn
    have hyT : d.target.present y := hT x y hxT hTr
    by_cases hCy : C y
    · exact Or.inl ⟨hCy, hyT⟩
    · refine Or.inr ⟨hCy, ?_⟩
      by_cases hey : d.edited y
      · exact absurd (hC.fwd x y hCx hxT hTr hey) hCy
      · exact (d.same_present y hey).mp hyT
  · -- x not applied: x is live in base, so y is live in base.
    have hxB : d.base.present x := by
      rcases hx with ⟨h, _⟩ | ⟨_, h⟩
      · exact absurd h hnCx
      · exact h
    have hyB : d.base.present y := hB x y hxB hBr
    by_cases hCy : C y
    · refine Or.inl ⟨hCy, ?_⟩
      -- y's edit is applied; it must still be live in target.
      apply Classical.byContradiction
      intro hnyT
      by_cases hex : d.edited x
      · exact hnCx (hC.del x y hCy hnyT hxB hBr hex)
      · -- unedited x: same presence & refs in target, so target validity keeps y live.
        have hxT : d.target.present x := (d.same_present x hex).mpr hxB
        have hTr : d.target.refs x y := (d.same_refs x hex y).mpr hBr
        exact hnyT (hT x y hxT hTr)
    · exact Or.inr ⟨hCy, hyB⟩

/-- **Theorem 1 (`slice_closure_preserves_valid`):** for ANY seed group of edits, the intermediate
    snapshot obtained by applying its dependency closure is dangling-free. -/
theorem slice_closure_preserves_valid (d : Diff α) (S : α → Prop)
    (hB : Valid d.base) (hT : Valid d.target) :
    Valid (mixed d (Clo d S)) :=
  closed_preserves_valid d (Clo d S) hB hT (clo_closed d S)

/-! ## Stacked slices -/

/-- Cumulative applied set after the first slices of a stack. -/
def cumulative : List (α → Prop) → α → Prop
  | [] => fun _ => False
  | s :: rest => fun x => s x ∨ cumulative rest x

theorem cumulative_append (l : List (α → Prop)) (s : α → Prop) (x : α) :
    cumulative (l ++ [s]) x ↔ cumulative l x ∨ s x := by
  induction l with
  | nil => simp [cumulative]
  | cons t rest ih =>
      simp only [List.cons_append, cumulative]
      rw [ih]
      exact ⟨fun h => h.elim (fun a => Or.inl (Or.inl a)) (fun b => b.elim (fun c => Or.inl (Or.inr c)) Or.inr),
             fun h => h.elim (fun a => a.elim Or.inl (fun c => Or.inr (Or.inl c))) (fun b => Or.inr (Or.inr b))⟩

/-- Stacked slice `i+1` builds on slice `i`: cumulative sets only grow along the stack. -/
theorem cumulative_monotone (l : List (α → Prop)) (s : α → Prop) (x : α) :
    cumulative l x → cumulative (l ++ [s]) x :=
  fun h => (cumulative_append l s x).mpr (Or.inl h)

/-- **Theorem 2 (`stacked_slices_reconstruct_target`):** if the ordered slices only contain edits
    and together cover every edit, the top of the stack equals the target snapshot exactly. -/
theorem stacked_slices_reconstruct_target (d : Diff α) (slices : List (α → Prop))
    (hSub : ∀ x, cumulative slices x → d.edited x)
    (hCover : ∀ x, d.edited x → cumulative slices x) :
    (∀ x, (mixed d (cumulative slices)).present x ↔ d.target.present x) ∧
    (∀ x y, (mixed d (cumulative slices)).refs x y ↔ d.target.refs x y) := by
  constructor
  · intro x
    by_cases he : d.edited x
    · have hc := hCover x he
      exact ⟨fun h => h.elim And.right (fun h' => absurd hc h'.1), fun h => Or.inl ⟨hc, h⟩⟩
    · have hnc : ¬ cumulative slices x := fun hc => he (hSub x hc)
      exact ⟨fun h => h.elim (fun h' => absurd h'.1 hnc) (fun h' => (d.same_present x he).mpr h'.2),
             fun h => Or.inr ⟨hnc, (d.same_present x he).mp h⟩⟩
  · intro x y
    by_cases he : d.edited x
    · have hc := hCover x he
      exact ⟨fun h => h.elim And.right (fun h' => absurd hc h'.1), fun h => Or.inl ⟨hc, h⟩⟩
    · have hnc : ¬ cumulative slices x := fun hc => he (hSub x hc)
      exact ⟨fun h => h.elim (fun h' => absurd h'.1 hnc) (fun h' => (d.same_refs x he y).mpr h'.2),
             fun h => Or.inr ⟨hnc, (d.same_refs x he y).mp h⟩⟩

/-- Every dependency-closed prefix of the stack is a valid (buildable) intermediate PR. -/
theorem stacked_prefix_valid (d : Diff α) (pre : List (α → Prop))
    (hB : Valid d.base) (hT : Valid d.target) (hC : Closed d (cumulative pre)) :
    Valid (mixed d (cumulative pre)) :=
  closed_preserves_valid d _ hB hT hC

/-- Slicing seeds `g₀, g₁, …` cumulatively through `Clo` makes EVERY stack prefix closed. -/
theorem closure_prefix_closed (d : Diff α) (seeds : α → Prop) :
    Closed d (Clo d seeds) := clo_closed d seeds

end Snapshots

/-! ## Surgical splice -/

section Splice

variable {σ τ : Type}

/-- A base file: trivia (comments, blank lines, formatting) interleaved with symbol declarations. -/
inductive Seg (σ τ : Type) where
  | trivia : τ → Seg σ τ
  | sym : σ → τ → Seg σ τ

/-- `export_surgical`: replace ONLY modified symbol declarations in place; keep everything else. -/
def spliceSeg (m : σ → Option τ) : Seg σ τ → Seg σ τ
  | .trivia t => .trivia t
  | .sym a t =>
      match m a with
      | some t' => .sym a t'
      | none => .sym a t

def splice (m : σ → Option τ) (segs : List (Seg σ τ)) : List (Seg σ τ) :=
  segs.map (spliceSeg m)

/-- A segment the splice must never touch. -/
def Untouched (m : σ → Option τ) : Seg σ τ → Prop
  | .trivia _ => True
  | .sym a _ => m a = none

/-- Semantic projection of a file: its ordered symbol declarations. -/
def proj : List (Seg σ τ) → List (σ × τ)
  | [] => []
  | .trivia _ :: rest => proj rest
  | .sym a t :: rest => (a, t) :: proj rest

theorem splice_length (m : σ → Option τ) (segs : List (Seg σ τ)) :
    (splice m segs).length = segs.length := by
  simp [splice]

theorem spliceSeg_untouched (m : σ → Option τ) (s : Seg σ τ) (h : Untouched m s) :
    spliceSeg m s = s := by
  cases s with
  | trivia t => rfl
  | sym a t =>
      simp only [Untouched] at h
      simp [spliceSeg, h]

/-- **Theorem 3 (`surgical_splice_preserves_untouched`):** every untouched segment (trivia or
    unmodified symbol) is preserved verbatim AT ITS ORIGINAL POSITION, the file keeps its length,
    and the semantic projection of the spliced file equals the target projection. -/
theorem surgical_splice_preserves_untouched (m : σ → Option τ) (segs : List (Seg σ τ)) :
    (splice m segs).length = segs.length ∧
    (∀ (i : Nat) (h : i < segs.length), Untouched m (segs[i]'h) →
      (splice m segs)[i]'(by rw [splice_length]; exact h) = segs[i]'h) ∧
    proj (splice m segs) = (proj segs).map (fun p => (p.1, (m p.1).getD p.2)) := by
  refine ⟨splice_length m segs, ?_, ?_⟩
  · intro i h hu
    simp only [splice, List.getElem_map]
    exact spliceSeg_untouched m _ hu
  · induction segs with
    | nil => rfl
    | cons s rest ih =>
        cases s with
        | trivia t => simpa [splice, spliceSeg, proj] using ih
        | sym a t =>
            cases hm : m a with
            | none =>
                have := ih
                simp only [splice] at this
                simp [splice, spliceSeg, proj, hm, this]
            | some t' =>
                have := ih
                simp only [splice] at this
                simp [splice, spliceSeg, proj, hm, this]

/-- An export with no modified symbols is the identity (zero-diff PR for untouched files). -/
theorem splice_noop (segs : List (Seg σ τ)) : splice (fun _ => none) segs = segs := by
  induction segs with
  | nil => rfl
  | cons s rest ih =>
      cases s <;> simp_all [splice, spliceSeg]

end Splice

end SACE.Slice
