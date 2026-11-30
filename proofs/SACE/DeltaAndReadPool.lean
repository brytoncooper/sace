/-!
# SACE.DeltaAndReadPool — Unbounded Proofs for VM Delta Bundles and the SQLite ReadPool (Model 18)

Matches Model 18 (`crates/sace-server/src/delta.rs`: `compute_snapshot_delta`,
`compute_tx_delta`, `diff_projections`, `apply_delta_to_dir`, `GET /tx/{tx_id}/delta`; and
`crates/sace-store-sqlite/src/lib.rs`: `ReadPool`, `read_conn`, `leased_search_ref`,
`backfill_search_fts`). The bounded model checks three containers, one symbol, three workspace
paths, two readers and two threads; the theorems here hold for ALL container, symbol, path, body,
name, content, digest, ETag, agent, transaction, snapshot and resource types, ALL repository sizes
(any finite container universe and symbol universe), ALL snapshot histories, ALL bundles, ALL
interleavings of concurrent writer commits, ANY number of reader threads and pool slots, and ALL
traces of any length. Lean 4 core only (no Mathlib), no unproved goals, no extra assumptions
beyond Lean's standard foundations.

1. **Snapshot delta soundness & completeness.**
   `delta_sound_of_seeds` — for ANY candidate predicate that contains every container whose
   rendering differs between `base` and `target`, and per-snapshot path uniqueness,
   `applyDelta(project(base), diff over the candidates) = project(target)`.
   `snapshot_delta_sound` — the `changed_containers_between` seeds (changed containers, touched
   symbols' containers at BOTH ends, live callers of every symbol whose face changed; any path
   change → full diff) satisfy that premise for every well-formed pair of snapshots.
   `delta_disjoint` (no path is both written and deleted), `applyDelta_idem` (re-applying a
   delta is a no-op), `delta_support` (the delta only mentions candidate containers' paths: `O(k)`).
2. **Tx delta soundness (cross-container reference rewrites).**
   `tx_delta_sound` — the `compute_tx_delta` seeds (touched containers, staged symbols' base and
   staged containers, base callers of staged symbols and of base members of touched containers)
   give `applyDelta(project(base), txDelta) = project(overlay(base, tx))`.
   `counter_witness_tx_delta_without_refs` — dropping the callers' containers leaves a caller's
   rendered import stale after a rename.
3. **Hard-link base preservation & atomic precheck safety.**
   `apply_rejected_unchanged` — a bundle failing validation (ETag, digests, path safety, duplicate
   paths) leaves the workspace bit-for-bit unchanged. `exec_preserves_base_image` — temp-file +
   rename application never mutates the shared base image. `apply_validated_stays_in_root`,
   `apply_validated_integrity`, `apply_validated_exact` (written / deleted / untouched paths),
   `apply_retry_after_partial` (an I/O failure after ANY prefix, then a full retry, gives exactly
   the full result). Counter-witnesses: `counter_witness_inplace_write_corrupts_base`,
   `counter_witness_inline_validation_partial`, `counter_witness_no_path_check_escapes`.
4. **Tx delta authorization isolation.**
   `tx_delta_noninterference` — along ANY run of tx-store states and requests, the observations of
   an agent that owns none of the transactions and is not an admin are identical for any two runs
   that agree on which transactions exist and who owns them, whatever is staged; it never receives
   a delta body. `owner_reads_own_tx_delta`. `counter_witness_tx_delta_no_owner_check`.
5. **ReadPool single-snapshot consistency.**
   `pooled_read_single_snapshot` — along EVERY interleaving of writer commits with the queries of
   one pooled call, the call's results are `qs.map (· (db v))` for ONE committed version `v` with
   `head-at-lease ≤ v ≤ head-at-return`. `fallback_read_single_snapshot` (writer-mutex fallback).
   `counter_witness_readpool_without_tx` — without the read transaction, `[v, v+1]` is observable.
6. **ReadPool deadlock freedom.**
   `waitfor_acyclic` — under the rank discipline (a thread only requests a resource of strictly
   higher rank than everything it holds), the wait-for graph has no cycle; `waitfor_progress` —
   among any finite set of threads, if one is blocked some thread is not blocked.
   `readpool_protocol_acyclic` — the ReadPool protocol (slot leases and the writer lock share rank
   0, so no nested lease and no writer request under a lease; the cache mutex is rank 1, `stats()`)
   preserves the discipline on every trace, for any number of threads and slots.
   `readpool_slot_steps_readonly` — steps on read-only pooled connections never change the
   committed database. `counter_witness_backfill_holds_lease` (`:memory:` self-deadlock) and
   `counter_witness_read_conn_writes`.
-/

namespace SACE.DeltaAndReadPool

/-! ## Point update and closures -/

def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- Reflexive-transitive closure of a step relation. -/
inductive Star {σ : Type} (R : σ → σ → Prop) : σ → σ → Prop where
  | refl (s : σ) : Star R s s
  | tail {s t u : σ} : Star R s t → R t u → Star R s u

theorem Star.induct_inv {σ : Type} {R : σ → σ → Prop} (P : σ → Prop)
    (hstep : ∀ s t, R s t → P s → P t) : ∀ {s t}, Star R s t → P s → P t := by
  intro s t h
  induction h with
  | refl => exact id
  | tail _ hr ih => exact fun hp => hstep _ _ hr (ih hp)

/-- Transitive closure (paths of length ≥ 1). -/
inductive Plus {σ : Type} (R : σ → σ → Prop) : σ → σ → Prop where
  | single {s t : σ} : R s t → Plus R s t
  | tail {s t u : σ} : Plus R s t → R t u → Plus R s u

/-! ## 1. Generic delta soundness over a candidate superset -/

section DeltaCore

variable {C P X : Type} [DecidableEq P] [DecidableEq X]

/-- The files projected by the containers `cs` of a snapshot whose container `c` renders to
    `r c = some (path, text)` (`none`: absent or deleted). -/
def filesOf (r : C → Option (P × X)) : List C → P → Option X
  | [], _ => none
  | c :: cs, p =>
    match r c with
    | some (q, x) => if q = p then some x else filesOf r cs p
    | none => filesOf r cs p

/-- Per-snapshot path uniqueness among the containers `U`. -/
def UniqueOn (r : C → Option (P × X)) (U : List C) : Prop :=
  ∀ c ∈ U, ∀ c' ∈ U, ∀ p x x', r c = some (p, x) → r c' = some (p, x') → c = c'

omit [DecidableEq P] [DecidableEq X] in
theorem UniqueOn.mono {r : C → Option (P × X)} {U V : List C} (h : UniqueOn r U)
    (hsub : ∀ c ∈ V, c ∈ U) : UniqueOn r V :=
  fun c hc c' hc' p x x' h1 h2 => h c (hsub c hc) c' (hsub c' hc') p x x' h1 h2

omit [DecidableEq X] in
theorem filesOf_some {r : C → Option (P × X)} :
    ∀ {cs : List C} {p : P} {x : X}, filesOf r cs p = some x → ∃ c ∈ cs, r c = some (p, x) := by
  intro cs
  induction cs with
  | nil => intro p x h; simp [filesOf] at h
  | cons d ds ih =>
    intro p x h
    simp only [filesOf] at h
    split at h
    · rename_i q y hd
      split at h
      · rename_i hq
        subst hq
        cases h
        exact ⟨d, List.mem_cons_self .., hd⟩
      · obtain ⟨c, hc, hr⟩ := ih h
        exact ⟨c, List.mem_cons_of_mem _ hc, hr⟩
    · obtain ⟨c, hc, hr⟩ := ih h
      exact ⟨c, List.mem_cons_of_mem _ hc, hr⟩

omit [DecidableEq X] in
theorem filesOf_of_mem {r : C → Option (P × X)} :
    ∀ {cs : List C}, UniqueOn r cs → ∀ {c : C} {p : P} {x : X}, c ∈ cs → r c = some (p, x) →
      filesOf r cs p = some x := by
  intro cs
  induction cs with
  | nil => intro _ c p x hc; simp at hc
  | cons d ds ih =>
    intro hu c p x hc hr
    have hu' : UniqueOn r ds := hu.mono (fun c hc => List.mem_cons_of_mem _ hc)
    simp only [filesOf]
    split
    · rename_i q y hd
      split
      · rename_i hq
        subst hq
        have := hu d (List.mem_cons_self ..) c hc q y x hd hr
        subst this
        rw [hd] at hr
        cases hr
        rfl
      · rename_i hq
        rcases List.mem_cons.mp hc with rfl | hc'
        · rw [hd] at hr; cases hr; exact absurd rfl hq
        · exact ih hu' hc' hr
    · rename_i hd
      rcases List.mem_cons.mp hc with rfl | hc'
      · rw [hd] at hr; cases hr
      · exact ih hu' hc' hr

omit [DecidableEq X] in
theorem filesOf_none_of {r : C → Option (P × X)} {cs : List C} {p : P}
    (h : ∀ c ∈ cs, ∀ x, r c ≠ some (p, x)) : filesOf r cs p = none := by
  cases hf : filesOf r cs p with
  | none => rfl
  | some x =>
    obtain ⟨c, hc, hr⟩ := filesOf_some hf
    exact absurd hr (h c hc x)

/-- A delta bundle as path-indexed maps: `w p = some x` writes `x` at `p`, `d p` deletes `p`. -/
structure Delta (P X : Type) where
  w : P → Option X
  d : P → Bool

/-- `diff_projections`: write a target file unless identical at base; delete a base file only if
    no target file has its path. -/
def diff (old new : P → Option X) : Delta P X where
  w p := match new p with
    | some x => if old p = some x then none else some x
    | none => none
  d p := (old p).isSome && (new p).isNone

/-- `apply_delta_to_dir` at the level of paths: deletes, then writes. -/
def applyDelta (F : P → Option X) (δ : Delta P X) : P → Option X :=
  fun p => match δ.w p with
    | some x => some x
    | none => if δ.d p then none else F p

/-- The delta over the candidate containers `k` of the universe `U`. -/
def deltaOver (rb rt : C → Option (P × X)) (U : List C) (k : C → Bool) : Delta P X :=
  diff (filesOf rb (U.filter k)) (filesOf rt (U.filter k))

theorem filter_sub (U : List C) (k : C → Bool) : ∀ c ∈ U.filter k, c ∈ U :=
  fun _ hc => (List.mem_filter.mp hc).1

omit [DecidableEq P] in
/-- Pointwise meaning of applying a `diff`. -/
theorem applyDelta_diff (F old new : P → Option X) (p : P) :
    applyDelta F (diff old new) p =
      match new p with
      | some x => if old p = some x then F p else some x
      | none => if (old p).isSome then none else F p := by
  rcases Option.eq_none_or_eq_some (new p) with hn | ⟨x, hn⟩
  · rcases Option.eq_none_or_eq_some (old p) with ho | ⟨y, ho⟩ <;> simp [applyDelta, diff, hn, ho]
  · by_cases h : old p = some x <;> simp [applyDelta, diff, hn, h]

/-- **Theorem 1a (Delta Soundness over Any Candidate Superset):** if every container outside the
    candidate set renders identically in `base` and `target` (the candidates are a SUPERSET of the
    containers whose projection changed) and paths are unique per snapshot, then applying the
    candidate-only delta to the full projection of `base` yields EXACTLY the full projection of
    `target`, at every path. -/
theorem delta_sound_of_seeds (rb rt : C → Option (P × X)) (U : List C) (k : C → Bool)
    (hub : UniqueOn rb U) (hut : UniqueOn rt U)
    (hsame : ∀ c ∈ U, k c = false → rb c = rt c) :
    applyDelta (filesOf rb U) (deltaOver rb rt U k) = filesOf rt U := by
  funext p
  have hsub := filter_sub U k
  have hubK : UniqueOn rb (U.filter k) := hub.mono hsub
  have hutK : UniqueOn rt (U.filter k) := hut.mono hsub
  -- a path is owned in `target` by a non-candidate iff it is owned by it in `base`
  have hT_of_B : ∀ c ∈ U, k c = false → ∀ z, rb c = some (p, z) → filesOf rt U p = some z :=
    fun c hc hk z h => filesOf_of_mem hut hc ((hsame c hc hk).symm.trans h)
  rw [deltaOver, applyDelta_diff]
  rcases Option.eq_none_or_eq_some (filesOf rt (U.filter k) p) with hn | ⟨x, hn⟩
  · -- no candidate owns `p` in the target
    simp only [hn]
    rcases Option.eq_none_or_eq_some (filesOf rb (U.filter k) p) with ho | ⟨y, ho⟩
    · simp only [ho, Option.isSome_none, Bool.false_eq_true, ite_false]
      rcases Option.eq_none_or_eq_some (filesOf rb U p) with hB | ⟨y, hB⟩
      · rw [hB]; symm
        apply filesOf_none_of
        intro c hc z hrz
        cases hk : k c with
        | true =>
          have := filesOf_of_mem hutK (List.mem_filter.mpr ⟨hc, hk⟩) hrz
          rw [hn] at this; cases this
        | false =>
          have := filesOf_of_mem hub hc ((hsame c hc hk).trans hrz)
          rw [hB] at this; cases this
      · rw [hB]
        obtain ⟨c, hc, hr⟩ := filesOf_some hB
        cases hk : k c with
        | true =>
          have := filesOf_of_mem hubK (List.mem_filter.mpr ⟨hc, hk⟩) hr
          rw [ho] at this; cases this
        | false => exact (hT_of_B c hc hk y hr).symm
    · simp only [ho, Option.isSome_some, ite_true]
      obtain ⟨c', hc'K, hc'⟩ := filesOf_some ho
      symm
      apply filesOf_none_of
      intro c hc z hrz
      cases hk : k c with
      | true =>
        have := filesOf_of_mem hutK (List.mem_filter.mpr ⟨hc, hk⟩) hrz
        rw [hn] at this; cases this
      | false =>
        have := hub c hc c' (hsub c' hc'K) p z y ((hsame c hc hk).trans hrz) hc'
        subst this
        rw [(List.mem_filter.mp hc'K).2] at hk; cases hk
  · -- a candidate owns `p` in the target with text `x`
    simp only [hn]
    obtain ⟨c, hcK, hc⟩ := filesOf_some hn
    have hT : filesOf rt U p = some x := filesOf_of_mem hut (hsub c hcK) hc
    rw [hT]
    split
    · rename_i hox
      obtain ⟨c', hc'K, hc'⟩ := filesOf_some hox
      exact filesOf_of_mem hub (hsub c' hc'K) hc'
    · rfl

omit [DecidableEq P] in
/-- **Theorem 1b (Disjointness):** no path of a delta is both written and deleted. -/
theorem delta_disjoint (old new : P → Option X) (p : P) :
    (diff old new).w p ≠ none → (diff old new).d p = false := by
  simp only [diff]
  cases new p with
  | some x => intro _; simp
  | none => intro h; exact absurd rfl h

omit [DecidableEq P] [DecidableEq X] in
/-- **Theorem 1c (Idempotent Re-apply):** re-applying a delta to its own result is a no-op. -/
theorem applyDelta_idem (F : P → Option X) (δ : Delta P X) :
    applyDelta (applyDelta F δ) δ = applyDelta F δ := by
  funext p
  simp only [applyDelta]
  cases δ.w p with
  | some x => rfl
  | none => cases δ.d p <;> rfl

/-- **Theorem 1d (`O(k)` Support):** a delta only writes paths of candidate containers in the
    target and only deletes paths of candidate containers in the base. -/
theorem delta_support (rb rt : C → Option (P × X)) (U : List C) (k : C → Bool) (p : P) :
    (∀ x, (deltaOver rb rt U k).w p = some x → ∃ c ∈ U, k c = true ∧ rt c = some (p, x)) ∧
    ((deltaOver rb rt U k).d p = true → ∃ c ∈ U, k c = true ∧ ∃ y, rb c = some (p, y)) := by
  constructor
  · intro x hx
    simp only [deltaOver, diff] at hx
    split at hx
    · rename_i z hz
      split at hx
      · cases hx
      · cases hx
        obtain ⟨c, hc, hr⟩ := filesOf_some hz
        exact ⟨c, (List.mem_filter.mp hc).1, (List.mem_filter.mp hc).2, hr⟩
    · cases hx
  · intro hd
    simp only [deltaOver, diff, Bool.and_eq_true] at hd
    obtain ⟨h1, _⟩ := hd
    cases ho : filesOf rb (U.filter k) p with
    | none => rw [ho] at h1; cases h1
    | some y =>
      obtain ⟨c, hc, hr⟩ := filesOf_some ho
      exact ⟨c, (List.mem_filter.mp hc).1, (List.mem_filter.mp hc).2, y, hr⟩

end DeltaCore

/-! ## 1'. Repositories, rendering and the snapshot / tx seeds -/

section Repo

variable {C S P B N D : Type} [DecidableEq C] [DecidableEq S] [DecidableEq P] [DecidableEq B]
  [DecidableEq N] [DecidableEq D]

/-- A snapshot: live containers `(path, body)` and live symbols `(name, home container, body)`. -/
structure Repo (C S P B N D : Type) where
  ctr : C → Option (P × B)
  sym : S → Option (N × C × D)

/-- A rendered file: the container body, its members `(id, name, body)`, and the import every
    referenced symbol renders to (`(name, path of its home container)`, `none` when deleted). -/
structure Text (S P B N D : Type) where
  body : B
  members : List (S × N × D)
  imports : List (S × Option (N × Option P))
  deriving DecidableEq

def memberAt (r : Repo C S P B N D) (c : C) (s : S) : Option (S × N × D) :=
  match r.sym s with
  | some (n, h, d) => if h = c then some (s, n, d) else none
  | none => none

def importOf (r : Repo C S P B N D) (s : S) : S × Option (N × Option P) :=
  (s, match r.sym s with
      | some (n, h, _) => some (n, (r.ctr h).map Prod.fst)
      | none => none)

/-- `project_files` of one container; `SU` is the symbol universe, `calls b` the symbols the code
    `b` references. -/
def render (SU : List S) (calls : B → List S) (r : Repo C S P B N D) (c : C) :
    Option (P × Text S P B N D) :=
  (r.ctr c).map (fun pb => (pb.1, ⟨pb.2, SU.filterMap (memberAt r c), (calls pb.2).map (importOf r)⟩))

/-- The full projection over the container universe `U`. -/
def project (SU : List S) (calls : B → List S) (U : List C) (r : Repo C S P B N D) :
    P → Option (Text S P B N D) :=
  filesOf (render SU calls r) U

def homeIs (r : Repo C S P B N D) (s : S) (c : C) : Bool :=
  match r.sym s with
  | some (_, h, _) => decide (h = c)
  | none => false

def face (r : Repo C S P B N D) (s : S) : Option (N × C) := (r.sym s).map (fun v => (v.1, v.2.1))

def pathOf (r : Repo C S P B N D) (c : C) : Option P := (r.ctr c).map Prod.fst

theorem filterMap_congr' {α β : Type} (f g : α → Option β) :
    ∀ (l : List α), (∀ a ∈ l, f a = g a) → l.filterMap f = l.filterMap g := by
  intro l
  induction l with
  | nil => intro _; rfl
  | cons a l ih =>
    intro h
    simp only [List.filterMap_cons, h a (List.mem_cons_self ..),
      ih (fun x hx => h x (List.mem_cons_of_mem _ hx))]

theorem map_congr' {α β : Type} (f g : α → β) :
    ∀ (l : List α), (∀ a ∈ l, f a = g a) → l.map f = l.map g := by
  intro l
  induction l with
  | nil => intro _; rfl
  | cons a l ih =>
    intro h
    simp only [List.map_cons, h a (List.mem_cons_self ..),
      ih (fun x hx => h x (List.mem_cons_of_mem _ hx))]

/-- `changed_containers_between` (`true` everywhere = `None`, the full diff, on any path change
    of a container live at both ends). -/
def snapSeeds (SU : List S) (calls : B → List S) (U : List C) (rb rt : Repo C S P B N D) (c : C) :
    Bool :=
  let pathMoved := U.any (fun c' =>
    match rb.ctr c', rt.ctr c' with
    | some (p, _), some (p', _) => !decide (p = p')
    | _, _ => false)
  pathMoved ||
    -- 2. every delta-touched container
    !decide (rb.ctr c = rt.ctr c) ||
    -- 3a. every touched symbol's container at BOTH ends
    SU.any (fun s => !decide (rb.sym s = rt.sym s) && (homeIs rb s c || homeIs rt s c)) ||
    -- 3b. the containers of live callers of every symbol whose face changed
    (match rt.ctr c with
     | some (_, b) => (calls b).any (fun s => !decide (face rb s = face rt s))
     | none => false)

/-- Snapshot well-formedness: every live symbol's home container is live. -/
def WF (r : Repo C S P B N D) : Prop := ∀ s n h d, r.sym s = some (n, h, d) → (r.ctr h).isSome

/-- The containers `U` cover every live container. -/
def Covers (U : List C) (r : Repo C S P B N D) : Prop := ∀ c, (r.ctr c).isSome → c ∈ U

omit [DecidableEq S] in
theorem snapSeeds_same (SU : List S) (calls : B → List S) (U : List C) (rb rt : Repo C S P B N D)
    (hwb : WF rb) (hwt : WF rt) (hcb : Covers U rb) (_hct : Covers U rt)
    (c : C) (hk : snapSeeds SU calls U rb rt c = false) :
    render SU calls rb c = render SU calls rt c := by
  simp only [snapSeeds, Bool.or_eq_false_iff] at hk
  obtain ⟨⟨⟨hpm, hctr⟩, hsym⟩, hcall⟩ := hk
  have hctr' : rb.ctr c = rt.ctr c := by simpa using hctr
  have hpath : ∀ h, (rb.ctr h).isSome → (rt.ctr h).isSome → pathOf rb h = pathOf rt h := by
    intro h h1 h2
    rw [List.any_eq_false] at hpm
    have := hpm h (hcb h h1)
    simp only [pathOf]
    cases e1 : rb.ctr h with
    | none => rw [e1] at h1; cases h1
    | some v1 =>
      cases e2 : rt.ctr h with
      | none => rw [e2] at h2; cases h2
      | some v2 =>
        rw [e1, e2] at this
        obtain ⟨p1, _⟩ := v1
        obtain ⟨p2, _⟩ := v2
        simp only [Bool.not_eq_true', decide_eq_false_iff_not, Classical.not_not] at this
        simp [this]
  simp only [render, ← hctr']
  cases e : rb.ctr c with
  | none => rfl
  | some pb =>
    obtain ⟨p, b⟩ := pb
    rw [← hctr', e] at hcall
    have hm : SU.filterMap (memberAt rb c) = SU.filterMap (memberAt rt c) := by
      apply filterMap_congr'
      intro s hs
      rw [List.any_eq_false] at hsym
      have := hsym s hs
      by_cases heq : rb.sym s = rt.sym s
      · simp only [memberAt, heq]
      · simp only [heq, decide_false, Bool.not_false, Bool.true_and, Bool.or_eq_true,
          not_or, Bool.not_eq_true] at this
        obtain ⟨h1, h2⟩ := this
        simp only [memberAt]
        cases e1 : rb.sym s with
        | none =>
          cases e2 : rt.sym s with
          | none => rfl
          | some v =>
            obtain ⟨n, h, d⟩ := v
            simp only [homeIs, e2, decide_eq_false_iff_not] at h2
            simp [h2]
        | some v =>
          obtain ⟨n, h, d⟩ := v
          simp only [homeIs, e1, decide_eq_false_iff_not] at h1
          simp only [h1, ite_false]
          cases e2 : rt.sym s with
          | none => rfl
          | some v' =>
            obtain ⟨n', h', d'⟩ := v'
            simp only [homeIs, e2, decide_eq_false_iff_not] at h2
            simp [h2]
    have hi : (calls b).map (importOf rb) = (calls b).map (importOf rt) := by
      apply map_congr'
      intro s hs
      rw [List.any_eq_false] at hcall
      have hf : face rb s = face rt s := by simpa using hcall s hs
      simp only [importOf]
      cases e1 : rb.sym s with
      | none =>
        cases e2 : rt.sym s with
        | none => rfl
        | some v => simp [face, e1, e2] at hf
      | some v =>
        obtain ⟨n, h, d⟩ := v
        cases e2 : rt.sym s with
        | none => simp [face, e1, e2] at hf
        | some v' =>
          obtain ⟨n', h', d'⟩ := v'
          simp only [face, e1, e2, Option.map_some, Option.some.injEq, Prod.mk.injEq] at hf
          obtain ⟨rfl, rfl⟩ := hf
          have hb := hwb s n h d e1
          have ht := hwt s n h d' e2
          have := hpath h hb ht
          simp only [pathOf] at this
          simp [this]
    simp [hm, hi]

/-- **Theorem 1e (Snapshot Delta Soundness & Completeness):** for every pair of well-formed
    snapshots (any number of containers and symbols, any call graph), the `changed_containers_between`
    seeds give `applyDelta(project(base), computeSnapshotDelta(base, target)) = project(target)`.
    Granularity: `sym s = none` models both "tombstoned" and "never existed", so these seeds also
    expand the callers of a symbol id that has no base record; the store skips that case
    (`old_meta.is_some_and`), which is sound exactly when every resolved reference at base targets
    an id with a base record (live or tombstoned). -/
theorem snapshot_delta_sound (SU : List S) (calls : B → List S) (U : List C)
    (rb rt : Repo C S P B N D)
    (hub : UniqueOn (render SU calls rb) U) (hut : UniqueOn (render SU calls rt) U)
    (hwb : WF rb) (hwt : WF rt) (hcb : Covers U rb) (hct : Covers U rt) :
    applyDelta (project SU calls U rb)
        (deltaOver (render SU calls rb) (render SU calls rt) U (snapSeeds SU calls U rb rt)) =
      project SU calls U rt :=
  delta_sound_of_seeds _ _ U _ hub hut
    (fun c _ hk => snapSeeds_same SU calls U rb rt hwb hwt hcb hct c hk)

/-- A staged tx: per-symbol staged value (`some none` = staged delete) and per-container staged
    record (`some none` = staged container delete). -/
structure Tx (C S P B N D : Type) where
  ws : S → Option (Option (N × C × D))
  cw : C → Option (Option (P × B))

/-- `apply_overlay_full`: the staged overlay of `tx` on `base`. -/
def overlay (rb : Repo C S P B N D) (tx : Tx C S P B N D) : Repo C S P B N D where
  ctr c := (tx.cw c).getD (rb.ctr c)
  sym s := (tx.ws s).getD (rb.sym s)

/-- The symbols whose rendering a tx may change for their callers: staged symbols and the base
    members of touched containers. -/
def referenced (rb : Repo C S P B N D) (tx : Tx C S P B N D) (s : S) : Bool :=
  (tx.ws s).isSome ||
    (match rb.sym s with
     | some (_, h, _) => (tx.cw h).isSome
     | none => false)

/-- `compute_tx_delta`'s seeds. `withRefs = false` is the buggy variant that never seeds the
    callers' containers. -/
def txSeedsW (withRefs : Bool) (SU : List S) (calls : B → List S) (rb : Repo C S P B N D)
    (tx : Tx C S P B N D) (c : C) : Bool :=
  (tx.cw c).isSome ||
    SU.any (fun s => (tx.ws s).isSome && (homeIs rb s c || homeIs (overlay rb tx) s c)) ||
    (withRefs &&
      match rb.ctr c with
      | some (_, b) => (calls b).any (referenced rb tx)
      | none => false)

def txSeeds (SU : List S) (calls : B → List S) (rb : Repo C S P B N D) (tx : Tx C S P B N D) :
    C → Bool := txSeedsW true SU calls rb tx

omit [DecidableEq S] [DecidableEq P] [DecidableEq B] [DecidableEq N] [DecidableEq D] in
theorem txSeeds_same (SU : List S) (calls : B → List S) (rb : Repo C S P B N D)
    (tx : Tx C S P B N D) (c : C) (hk : txSeeds SU calls rb tx c = false) :
    render SU calls rb c = render SU calls (overlay rb tx) c := by
  simp only [txSeeds, txSeedsW, Bool.true_and, Bool.or_eq_false_iff] at hk
  obtain ⟨⟨hcw, hsym⟩, hcall⟩ := hk
  have hcw' : tx.cw c = none := by
    cases e : tx.cw c with
    | none => rfl
    | some _ => rw [e] at hcw; cases hcw
  have hctr : (overlay rb tx).ctr c = rb.ctr c := by simp [overlay, hcw']
  simp only [render, hctr]
  cases e : rb.ctr c with
  | none => rfl
  | some pb =>
    obtain ⟨p, b⟩ := pb
    rw [e] at hcall
    have hm : SU.filterMap (memberAt rb c) = SU.filterMap (memberAt (overlay rb tx) c) := by
      apply filterMap_congr'
      intro s hs
      rw [List.any_eq_false] at hsym
      have := hsym s hs
      cases ew : tx.ws s with
      | none => simp [memberAt, overlay, ew]
      | some v =>
        simp only [ew, Option.isSome_some, Bool.true_and, Bool.or_eq_true, not_or,
          Bool.not_eq_true] at this
        obtain ⟨h1, h2⟩ := this
        simp only [memberAt]
        have hov : (overlay rb tx).sym s = v := by simp [overlay, ew]
        cases e1 : rb.sym s with
        | none =>
          rw [hov]
          cases v with
          | none => rfl
          | some w =>
            obtain ⟨n, h, d⟩ := w
            simp only [homeIs, hov, decide_eq_false_iff_not] at h2
            simp [h2]
        | some w =>
          obtain ⟨n, h, d⟩ := w
          simp only [homeIs, e1, decide_eq_false_iff_not] at h1
          simp only [h1, ite_false, hov]
          cases v with
          | none => rfl
          | some w' =>
            obtain ⟨n', h', d'⟩ := w'
            simp only [homeIs, hov, decide_eq_false_iff_not] at h2
            simp [h2]
    have hi : (calls b).map (importOf rb) = (calls b).map (importOf (overlay rb tx)) := by
      apply map_congr'
      intro s hs
      rw [List.any_eq_false] at hcall
      have hr := hcall s hs
      simp only [referenced, Bool.or_eq_true, not_or, Bool.not_eq_true] at hr
      obtain ⟨hws, hmem⟩ := hr
      have hws' : tx.ws s = none := by
        cases e : tx.ws s with
        | none => rfl
        | some _ => rw [e] at hws; cases hws
      have hsym' : (overlay rb tx).sym s = rb.sym s := by simp [overlay, hws']
      simp only [importOf, hsym']
      cases e1 : rb.sym s with
      | none => rfl
      | some w =>
        obtain ⟨n, h, d⟩ := w
        rw [e1] at hmem
        have hcwh : tx.cw h = none := by
          cases e : tx.cw h with
          | none => rfl
          | some _ => simp [e] at hmem
        simp [overlay, hcwh]
    simp [hm, hi]

/-- **Theorem 2a (Tx Delta Soundness, incl. Cross-Container Reference Rewrites):** for ANY base
    snapshot and ANY staged tx (symbol writes / deletes / moves / renames, container creates /
    updates / path moves / deletes), with unique paths in the base and in the overlay,
    `applyDelta(project(base), computeTxDelta(base, tx)) = project(overlay(base, tx))`. No
    well-formedness of either side is needed. -/
theorem tx_delta_sound (SU : List S) (calls : B → List S) (U : List C)
    (rb : Repo C S P B N D) (tx : Tx C S P B N D)
    (hub : UniqueOn (render SU calls rb) U) (huo : UniqueOn (render SU calls (overlay rb tx)) U) :
    applyDelta (project SU calls U rb)
        (deltaOver (render SU calls rb) (render SU calls (overlay rb tx)) U (txSeeds SU calls rb tx)) =
      project SU calls U (overlay rb tx) :=
  delta_sound_of_seeds _ _ U _ hub huo (fun c _ hk => txSeeds_same SU calls rb tx c hk)

/-! ### Counter-witness: a tx delta without the referencing containers -/

/-- Containers `0` (A, holds `f`, path 10) and `1` (B, path 20, body `1` calls symbol `0` = `f`). -/
def cwCalls : Nat → List Nat := fun b => if b = 1 then [0] else []
def cwBase : Repo Nat Nat Nat Nat Nat Nat where
  ctr := fun c => if c = 0 then some (10, 0) else if c = 1 then some (20, 1) else none
  sym := fun s => if s = 0 then some (7, 0, 0) else none
/-- The tx renames `f` (name 7 → 8). -/
def cwTx : Tx Nat Nat Nat Nat Nat Nat where
  ws := fun s => if s = 0 then some (some (8, 0, 0)) else none
  cw := fun _ => none

/-- **Theorem 2b (Counter-witness: Tx Delta Without Referencing Containers):** renaming `f` in
    container A changes the import rendered by its caller container B. Seeding only the touched
    and staged containers ships A alone: B's file on the VM keeps the old name, so the delta is
    NOT equivalent to the overlay projection; the real seeds (with base callers) re-project B. -/
theorem counter_witness_tx_delta_without_refs :
    applyDelta (project [0] cwCalls [0, 1] cwBase)
        (deltaOver (render [0] cwCalls cwBase) (render [0] cwCalls (overlay cwBase cwTx)) [0, 1]
          (txSeedsW false [0] cwCalls cwBase cwTx)) 20 ≠
      project [0] cwCalls [0, 1] (overlay cwBase cwTx) 20 ∧
    txSeedsW false [0] cwCalls cwBase cwTx 1 = false ∧
    txSeeds [0] cwCalls cwBase cwTx 1 = true := by
  refine ⟨?_, by decide, by decide⟩
  decide

end Repo

/-! ## 3. Hard-link base preservation & atomic precheck safety -/

section Apply

variable {P X Dg E : Type} [DecidableEq P]

/-- A workspace entry: a hard link to the shared base image's inode, or an inode of its own
    (`none`: no file). -/
inductive Ent (X : Type) where
  | link
  | own (v : Option X)

/-- The VM side: workspace entries, the shared base image (the hard links' target inodes) and
    everything outside the workspace root (where a `..` or symlinked-ancestor path would land). -/
structure FS (P X : Type) where
  ws : P → Ent X
  img : P → Option X
  out : P → Option X

def contentAt (fs : FS P X) (p : P) : Option X :=
  match fs.ws p with
  | .link => fs.img p
  | .own v => v

inductive FOp (P X : Type) where
  | put (p : P) (x : X)
  | del (p : P)

def FOp.path : FOp P X → P
  | .put p _ => p
  | .del p => p

def FOp.val : FOp P X → Option X
  | .put _ x => some x
  | .del _ => none

/-- One op of `apply_delta_to_dir`: unlink, or write a same-directory temp file and rename it
    over the destination — either way the entry becomes a FRESH inode. `safe p`: relative, no
    `..` / `.` / absolute component, no symlinked existing ancestor; an unsafe path resolves
    outside the root. -/
def stepFS (safe : P → Bool) (fs : FS P X) (op : FOp P X) : FS P X :=
  if safe op.path then { fs with ws := upd fs.ws op.path (.own op.val) }
  else { fs with out := upd fs.out op.path op.val }

def exec (safe : P → Bool) (ops : List (FOp P X)) (fs : FS P X) : FS P X :=
  ops.foldl (stepFS safe) fs

/-- BUG: write in place through an existing hard link (`open(O_TRUNC)` on the destination). -/
def stepInPlace (safe : P → Bool) (fs : FS P X) (op : FOp P X) : FS P X :=
  match fs.ws op.path, op with
  | .link, .put p x => if safe p then { fs with img := upd fs.img p (some x) } else stepFS safe fs op
  | _, _ => stepFS safe fs op

structure WFile (P X Dg : Type) where
  path : P
  sha : Dg
  content : X

structure Bundle (P X Dg E : Type) where
  writes : List (WFile P X Dg)
  deletes : List P
  etag : E

/-- Every path the bundle lists, in application order (deletes, then writes). -/
def Bundle.paths (b : Bundle P X Dg E) : List P := b.deletes ++ b.writes.map (·.path)

def Bundle.plan (b : Bundle P X Dg E) : List (FOp P X) :=
  b.deletes.map .del ++ b.writes.map (fun w => .put w.path w.content)

omit [DecidableEq P] in
theorem plan_paths (b : Bundle P X Dg E) : b.plan.map FOp.path = b.paths := by
  simp [Bundle.plan, Bundle.paths, List.map_append, List.map_map, Function.comp_def, FOp.path]

/-- The precheck of `apply_delta_to_dir`: ETag, every SHA-256, every path, no path listed twice. -/
def validate [DecidableEq Dg] [DecidableEq E] (H : X → Dg) (etagOf : Bundle P X Dg E → E)
    (safe : P → Bool) (b : Bundle P X Dg E) : Bool :=
  decide (etagOf b = b.etag) && b.writes.all (fun w => decide (H w.content = w.sha)) &&
    b.paths.all safe && decide b.paths.Nodup

/-- `apply_delta_to_dir`: validate EVERYTHING, then touch disk. -/
def applyBundle [DecidableEq Dg] [DecidableEq E] (H : X → Dg) (etagOf : Bundle P X Dg E → E)
    (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X) : FS P X × Bool :=
  if validate H etagOf safe b then (exec safe b.plan fs, true) else (fs, false)

/-- The logical effect of a list of ops on file contents. -/
def runOps (F : P → Option X) (ops : List (FOp P X)) : P → Option X :=
  ops.foldl (fun F op => upd F op.path op.val) F

/-- **Theorem 3a (Rejected Apply Leaves the Workspace Bit-for-Bit Unchanged):** if the precheck
    fails (ETag, any digest, any path, any duplicate), the whole VM-side state — workspace entries,
    base image, everything outside the root — is exactly the input. -/
theorem apply_rejected_unchanged [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X)
    (h : validate H etagOf safe b = false) : applyBundle H etagOf safe b fs = (fs, false) := by
  simp [applyBundle, h]

/-- **Theorem 3b (Hard-Link Base Preservation):** temp-file + rename application of ANY op list
    never changes any shared base inode: `∀ p, img p` is untouched. -/
theorem exec_preserves_base_image (safe : P → Bool) :
    ∀ (ops : List (FOp P X)) (fs : FS P X), (exec safe ops fs).img = fs.img := by
  intro ops
  induction ops with
  | nil => intro fs; rfl
  | cons op ops ih =>
    intro fs
    simp only [exec, List.foldl_cons] at ih ⊢
    rw [ih]
    unfold stepFS
    split <;> rfl

theorem exec_out_of_safe (safe : P → Bool) :
    ∀ (ops : List (FOp P X)) (fs : FS P X), (∀ op ∈ ops, safe op.path = true) →
      (exec safe ops fs).out = fs.out := by
  intro ops
  induction ops with
  | nil => intro fs _; rfl
  | cons op ops ih =>
    intro fs hs
    simp only [exec, List.foldl_cons] at ih ⊢
    rw [ih _ (fun o ho => hs o (List.mem_cons_of_mem _ ho))]
    simp [stepFS, hs op (List.mem_cons_self ..)]

theorem contentAt_exec (safe : P → Bool) :
    ∀ (ops : List (FOp P X)) (fs : FS P X), (∀ op ∈ ops, safe op.path = true) →
      contentAt (exec safe ops fs) = runOps (contentAt fs) ops := by
  intro ops
  induction ops with
  | nil => intro fs _; rfl
  | cons op ops ih =>
    intro fs hs
    simp only [exec, runOps, List.foldl_cons] at ih ⊢
    rw [ih _ (fun o ho => hs o (List.mem_cons_of_mem _ ho))]
    congr 1
    funext q
    have hsafe := hs op (List.mem_cons_self ..)
    by_cases hq : q = op.path
    · subst hq; simp [stepFS, hsafe, contentAt]
    · simp [stepFS, hsafe, contentAt, upd, hq]

theorem runOps_not_mem : ∀ (ops : List (FOp P X)) (F : P → Option X) (p : P),
    p ∉ ops.map FOp.path → runOps F ops p = F p := by
  intro ops
  induction ops with
  | nil => intro F p _; rfl
  | cons op ops ih =>
    intro F p hp
    simp only [List.map_cons, List.mem_cons, not_or] at hp
    simp only [runOps, List.foldl_cons] at ih ⊢
    rw [ih _ _ hp.2, upd_other _ _ hp.1]

theorem runOps_congr : ∀ (ops : List (FOp P X)) (F G : P → Option X),
    (∀ p, p ∉ ops.map FOp.path → G p = F p) → runOps G ops = runOps F ops := by
  intro ops
  induction ops with
  | nil => intro F G h; funext p; exact h p (by simp)
  | cons op ops ih =>
    intro F G h
    simp only [runOps, List.foldl_cons] at ih ⊢
    apply ih
    intro p hp
    by_cases hpo : p = op.path
    · subst hpo; simp
    · rw [upd_other _ _ hpo, upd_other _ _ hpo]
      apply h
      simp only [List.map_cons, List.mem_cons, not_or]
      exact ⟨hpo, hp⟩

theorem runOps_mem : ∀ (ops : List (FOp P X)) (F : P → Option X), (ops.map FOp.path).Nodup →
    ∀ op ∈ ops, runOps F ops op.path = op.val := by
  intro ops
  induction ops with
  | nil => intro F _ op h; simp at h
  | cons o ops ih =>
    intro F hnd op hop
    simp only [List.map_cons, List.nodup_cons] at hnd
    simp only [runOps, List.foldl_cons] at ih ⊢
    rcases List.mem_cons.mp hop with rfl | hop'
    · have := runOps_not_mem ops (upd F op.path op.val) op.path hnd.1
      simp only [runOps] at this
      rw [this]; simp
    · exact ih _ hnd.2 op hop'

/-- **Theorem 3c (Validated Bundles Stay Inside the Root):** nothing outside the workspace root is
    ever written by a bundle that passed the precheck. -/
theorem apply_validated_stays_in_root [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X) :
    (applyBundle H etagOf safe b fs).1.out = fs.out ∧ (applyBundle H etagOf safe b fs).1.img = fs.img := by
  unfold applyBundle
  split
  · rename_i hv
    simp only [validate, Bool.and_eq_true, List.all_eq_true] at hv
    refine ⟨exec_out_of_safe safe _ fs ?_, exec_preserves_base_image safe _ fs⟩
    intro op hop
    have : op.path ∈ b.paths := by rw [← plan_paths]; exact List.mem_map_of_mem hop
    exact hv.1.2 _ this
  · exact ⟨rfl, rfl⟩

/-- **Theorem 3d (Integrity):** a bundle that passed the precheck carries the ETag of its own
    fields and every written content hashes to its declared digest. -/
theorem apply_validated_integrity [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E)
    (hv : validate H etagOf safe b = true) :
    etagOf b = b.etag ∧ (∀ w ∈ b.writes, H w.content = w.sha) ∧ b.paths.Nodup := by
  simp only [validate, Bool.and_eq_true, List.all_eq_true, decide_eq_true_eq] at hv
  exact ⟨hv.1.1.1, hv.1.1.2, hv.2⟩

theorem validated_safe [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E)
    (hv : validate H etagOf safe b = true) : ∀ op ∈ b.plan, safe op.path = true := by
  simp only [validate, Bool.and_eq_true, List.all_eq_true] at hv
  intro op hop
  have : op.path ∈ b.paths := by rw [← plan_paths]; exact List.mem_map_of_mem hop
  exact hv.1.2 _ this

/-- **Theorem 3e (Exact Result):** after a validated apply, every written path holds exactly its
    bundle content, every deleted path is absent, every other path is untouched. -/
theorem apply_validated_exact [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X)
    (hv : validate H etagOf safe b = true) :
    (applyBundle H etagOf safe b fs).2 = true ∧
    (∀ w ∈ b.writes, contentAt (applyBundle H etagOf safe b fs).1 w.path = some w.content) ∧
    (∀ p ∈ b.deletes, contentAt (applyBundle H etagOf safe b fs).1 p = none) ∧
    (∀ p, p ∉ b.paths → contentAt (applyBundle H etagOf safe b fs).1 p = contentAt fs p) := by
  have hnd : (b.plan.map FOp.path).Nodup := by
    rw [plan_paths]; exact (apply_validated_integrity H etagOf safe b hv).2.2
  have hc := contentAt_exec safe b.plan fs (validated_safe H etagOf safe b hv)
  simp only [applyBundle, hv, ite_true]
  refine ⟨by simp, ?_, ?_, ?_⟩
  · intro w hw
    rw [hc]
    have hm : (FOp.put w.path w.content : FOp P X) ∈ b.plan := by
      simp only [Bundle.plan, List.mem_append, List.mem_map]
      exact Or.inr ⟨w, hw, rfl⟩
    exact runOps_mem _ _ hnd _ hm
  · intro p hp
    rw [hc]
    have hm : (FOp.del p : FOp P X) ∈ b.plan := by
      simp only [Bundle.plan, List.mem_append, List.mem_map]
      exact Or.inl ⟨p, hp, rfl⟩
    exact runOps_mem _ _ hnd _ hm
  · intro p hp
    rw [hc]
    exact runOps_not_mem _ _ _ (by rw [plan_paths]; exact hp)

/-- **Theorem 3f (Retry After a Partial Apply Is Exact, Idempotent Re-apply):** an I/O failure
    after ANY prefix of a validated bundle's ops (`take k`), followed by a full re-apply, yields
    exactly the contents of one clean apply; base image and outside world stay untouched. -/
theorem apply_retry_after_partial [DecidableEq Dg] [DecidableEq E] (H : X → Dg)
    (etagOf : Bundle P X Dg E → E) (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X)
    (hv : validate H etagOf safe b = true) (k : Nat) :
    contentAt (exec safe b.plan (exec safe (b.plan.take k) fs)) = contentAt (exec safe b.plan fs) ∧
    (exec safe b.plan (exec safe (b.plan.take k) fs)).img = fs.img ∧
    (exec safe b.plan (exec safe (b.plan.take k) fs)).out = fs.out := by
  have hs := validated_safe H etagOf safe b hv
  have hs' : ∀ op ∈ b.plan.take k, safe op.path = true := fun op h => hs op (List.mem_of_mem_take h)
  refine ⟨?_, ?_, ?_⟩
  · rw [contentAt_exec safe _ _ hs, contentAt_exec safe _ _ hs, contentAt_exec safe _ _ hs']
    apply runOps_congr
    intro p hp
    apply runOps_not_mem
    rw [List.map_take]
    exact fun h => hp (List.mem_of_mem_take h)
  · rw [exec_preserves_base_image, exec_preserves_base_image]
  · rw [exec_out_of_safe safe _ _ hs, exec_out_of_safe safe _ _ hs']

/-- The validate-as-you-go variant: each op is checked when reached, the ETag after the writes. -/
def runInline (safe : P → Bool) : List (FOp P X) → FS P X → FS P X × Bool
  | [], fs => (fs, true)
  | op :: ops, fs => if safe op.path then runInline safe ops (stepFS safe fs op) else (fs, false)

def applyInline [DecidableEq Dg] [DecidableEq E] (H : X → Dg) (etagOf : Bundle P X Dg E → E)
    (safe : P → Bool) (b : Bundle P X Dg E) (fs : FS P X) : FS P X × Bool :=
  let r := runInline safe b.plan fs
  (r.1, r.2 && validate H etagOf safe b)

end Apply

section ApplyWitness

def cwSafe : Nat → Bool := fun p => decide (p < 100)
def cwFS : FS Nat Nat := { ws := fun _ => .link, img := fun _ => some 1, out := fun _ => none }
def cwEtag : Bundle Nat Nat Nat Nat → Nat := fun _ => 0
/-- Write `5` at path `0` (hard-linked), then a write to path `200` (outside the root). -/
def cwBad : Bundle Nat Nat Nat Nat :=
  { writes := [⟨0, 5, 5⟩, ⟨200, 6, 6⟩], deletes := [], etag := 0 }
def cwGood : Bundle Nat Nat Nat Nat := { writes := [⟨0, 5, 5⟩], deletes := [], etag := 0 }

/-- **Theorem 3g (Counter-witness: In-Place Write Corrupts the Shared Base):** writing through
    the hard link changes the base image's inode content; temp-file + rename does not. -/
theorem counter_witness_inplace_write_corrupts_base :
    (stepInPlace cwSafe cwFS (.put 0 5)).img 0 = some 5 ∧ cwFS.img 0 = some 1 ∧
    (stepFS cwSafe cwFS (.put 0 5)).img 0 = some 1 ∧
    contentAt (stepFS cwSafe cwFS (.put 0 5)) 0 = some 5 := by
  refine ⟨by simp [stepInPlace, cwFS, FOp.path, cwSafe, upd], rfl,
    by simp [stepFS, cwFS, FOp.path, cwSafe], by simp [stepFS, contentAt, cwFS, FOp.path, FOp.val, cwSafe, upd]⟩

/-- **Theorem 3h (Counter-witness: Validate-As-You-Go Leaves a Partial Workspace):** the
    unsafe second path is detected only after the first file was written: the call fails yet the
    workspace changed. The real precheck rejects with the workspace untouched. -/
theorem counter_witness_inline_validation_partial :
    (applyInline id cwEtag cwSafe cwBad cwFS).2 = false ∧
    contentAt (applyInline id cwEtag cwSafe cwBad cwFS).1 0 = some 5 ∧
    contentAt cwFS 0 = some 1 ∧
    applyBundle id cwEtag cwSafe cwBad cwFS = (cwFS, false) := by
  refine ⟨by decide, ?_, rfl, apply_rejected_unchanged _ _ _ _ _ (by decide)⟩
  simp [applyInline, runInline, Bundle.plan, cwBad, stepFS, contentAt, cwFS, FOp.path, FOp.val, cwSafe, upd]

/-- **Theorem 3i (Counter-witness: No Path Check Escapes the Root):** a precheck that accepts
    every path lets the write to `200` land outside the workspace root. -/
theorem counter_witness_no_path_check_escapes :
    (applyBundle id cwEtag (fun _ => true) cwBad cwFS).2 = true ∧
    (exec cwSafe cwBad.plan cwFS).out 200 = some 6 ∧ cwFS.out 200 = none := by
  refine ⟨by decide, ?_, rfl⟩
  simp [exec, Bundle.plan, cwBad, stepFS, cwFS, FOp.path, FOp.val, cwSafe, upd]

end ApplyWitness

/-! ## 4. Tx delta authorization isolation -/

section Auth

variable {A T Dl : Type} [DecidableEq A]

inductive Role where
  | read | commit | admin
  deriving DecidableEq

structure Claims (A : Type) where
  agent : A
  role : Role

structure TxMeta (A Dl : Type) where
  owner : A
  staged : Dl

inductive Resp (Dl : Type) where
  | ok (d : Dl)
  | forbidden
  | notFound
  deriving DecidableEq

/-- `GET /v1/repos/{repo}/tx/{tx_id}/delta`: `Role::Read` + repo ACL, then tx owner or admin
    (`ensure_tx_owner`). -/
def txDeltaGet (acl : A → Bool) (txs : T → Option (TxMeta A Dl)) (cl : Claims A) (t : T) : Resp Dl :=
  if acl cl.agent then
    match txs t with
    | none => .notFound
    | some m => if cl.role = .admin ∨ cl.agent = m.owner then .ok m.staged else .forbidden
  else .forbidden

/-- BUG: Read + ACL only — the committed `tx_delta_handler` + `TestBackend::tx_delta` shape. -/
def txDeltaGetUnchecked (acl : A → Bool) (txs : T → Option (TxMeta A Dl)) (cl : Claims A) (t : T) :
    Resp Dl :=
  if acl cl.agent then
    match txs t with
    | none => .notFound
    | some m => .ok m.staged
  else .forbidden

/-- Two tx stores that agree on WHICH transactions exist and WHO owns them. -/
def SameOwners (s1 s2 : T → Option (TxMeta A Dl)) : Prop :=
  ∀ t, (s1 t).map (·.owner) = (s2 t).map (·.owner)

def NotOwner (cl : Claims A) (s : T → Option (TxMeta A Dl)) : Prop :=
  ∀ t m, s t = some m → m.owner ≠ cl.agent

/-- Two runs related step by step. -/
inductive Rel2 {α β : Type} (R : α → β → Prop) : List α → List β → Prop where
  | nil : Rel2 R [] []
  | cons {a b as bs} : R a b → Rel2 R as bs → Rel2 R (a :: as) (b :: bs)

def observe (acl : A → Bool) (cl : Claims A) (run : List ((T → Option (TxMeta A Dl)) × T)) :
    List (Resp Dl) :=
  run.map (fun e => txDeltaGet acl e.1 cl e.2)

theorem txDeltaGet_noninterf (acl : A → Bool) (s1 s2 : T → Option (TxMeta A Dl)) (cl : Claims A)
    (t : T) (h : SameOwners s1 s2) (hna : cl.role ≠ .admin) (hno : NotOwner cl s1) :
    txDeltaGet acl s1 cl t = txDeltaGet acl s2 cl t ∧ ∀ d, txDeltaGet acl s1 cl t ≠ .ok d := by
  have ht := h t
  unfold txDeltaGet
  cases ha : acl cl.agent with
  | false => simp
  | true =>
    simp only [ite_true]
    cases e1 : s1 t with
    | none =>
      rw [e1] at ht
      cases e2 : s2 t with
      | none => simp
      | some m => rw [e2] at ht; cases ht
    | some m =>
      rw [e1] at ht
      cases e2 : s2 t with
      | none => rw [e2] at ht; cases ht
      | some m' =>
        rw [e2] at ht
        simp only [Option.map_some, Option.some.injEq] at ht
        have hne : cl.agent ≠ m.owner := fun he => hno t m e1 he.symm
        have hne' : cl.agent ≠ m'.owner := by rw [← ht]; exact hne
        simp [hna, hne, hne']

/-- **Theorem 4a (Tx Delta Noninterference):** along ANY run (any interleaving of other agents'
    staging, commits, aborts with this agent's requests), an agent that is not an admin and owns
    none of the transactions observes EXACTLY the same responses in any two runs that agree on
    which transactions exist and who owns them, whatever they stage — and never a delta body. -/
theorem tx_delta_noninterference (acl : A → Bool) (cl : Claims A) (hna : cl.role ≠ .admin) :
    ∀ (r1 r2 : List ((T → Option (TxMeta A Dl)) × T)),
      Rel2 (fun e1 e2 => SameOwners e1.1 e2.1 ∧ e1.2 = e2.2 ∧ NotOwner cl e1.1) r1 r2 →
      observe acl cl r1 = observe acl cl r2 ∧ ∀ o ∈ observe acl cl r1, ∀ d, o ≠ .ok d := by
  intro r1 r2 h
  induction h with
  | nil => simp [observe]
  | @cons a b _ _ hab _ ih =>
    obtain ⟨hs, ht, hno⟩ := hab
    have := txDeltaGet_noninterf acl a.1 b.1 cl a.2 hs hna hno
    simp only [observe, List.map_cons, List.mem_cons] at ih ⊢
    refine ⟨?_, ?_⟩
    · rw [this.1, ht, ih.1]
    · rintro o (rfl | ho) d
      · exact this.2 d
      · exact ih.2 o ho d

/-- **Theorem 4b (The Owner Reads Its Own Tx Delta).** -/
theorem owner_reads_own_tx_delta (acl : A → Bool) (s : T → Option (TxMeta A Dl)) (cl : Claims A)
    (t : T) (m : TxMeta A Dl) (ha : acl cl.agent = true) (hs : s t = some m)
    (ho : cl.agent = m.owner) : txDeltaGet acl s cl t = .ok m.staged := by
  unfold txDeltaGet
  rw [ha, hs]
  simp [ho]

/-- **Theorem 4c (Counter-witness: No Owner Check):** a repo reader (agent `1`) sees the staged
    content of agent `0`'s transaction: two stores differing only in what agent `0` staged give
    different responses. The real handler answers 403 in both. -/
theorem counter_witness_tx_delta_no_owner_check :
    let s1 : Nat → Option (TxMeta Nat Nat) := fun _ => some ⟨0, 1⟩
    let s2 : Nat → Option (TxMeta Nat Nat) := fun _ => some ⟨0, 2⟩
    let cl : Claims Nat := ⟨1, .read⟩
    txDeltaGetUnchecked (fun _ => true) s1 cl 7 = .ok 1 ∧
    txDeltaGetUnchecked (fun _ => true) s1 cl 7 ≠ txDeltaGetUnchecked (fun _ => true) s2 cl 7 ∧
    txDeltaGet (fun _ => true) s1 cl 7 = .forbidden ∧ txDeltaGet (fun _ => true) s2 cl 7 = .forbidden := by
  decide

end Auth

/-! ## 5. ReadPool single-snapshot consistency -/

section Pin

variable {Db R : Type}

/-- One read call: HEAD (the writer's latest committed version), the read transaction's pinned
    version (`none` until its first SELECT), results so far, queries left. -/
structure RS (Db R : Type) where
  head : Nat
  pin : Option Nat
  done : List R
  todo : List (Db → R)

/-- A pooled lease (`BEGIN DEFERRED`): the snapshot is taken at the first SELECT; the writer keeps
    committing concurrently (WAL: readers never block it). -/
inductive PStep (db : Nat → Db) : RS Db R → RS Db R → Prop where
  | commit (s : RS Db R) : PStep db s { s with head := s.head + 1 }
  | query (s : RS Db R) (q : Db → R) (rest : List (Db → R)) : s.todo = q :: rest →
      PStep db s { s with pin := some (s.pin.getD s.head), done := s.done ++ [q (db (s.pin.getD s.head))],
                          todo := rest }

/-- BUG: no read transaction: every query reads the latest committed version. -/
inductive RawStep (db : Nat → Db) : RS Db R → RS Db R → Prop where
  | commit (s : RS Db R) : RawStep db s { s with head := s.head + 1 }
  | query (s : RS Db R) (q : Db → R) (rest : List (Db → R)) : s.todo = q :: rest →
      RawStep db s { s with done := s.done ++ [q (db s.head)], todo := rest }

/-- Writer-mutex fallback (`:memory:` / BEGIN failed): autocommit queries while the call holds
    the writer mutex, so no in-process commit can interleave. -/
inductive FStep (db : Nat → Db) : RS Db R → RS Db R → Prop where
  | query (s : RS Db R) (q : Db → R) (rest : List (Db → R)) : s.todo = q :: rest →
      FStep db s { s with done := s.done ++ [q (db s.head)], todo := rest }

theorem drop_cons_take {α : Type} : ∀ (l : List α) (k : Nat) (q : α) (rest : List α),
    l.drop k = q :: rest → l.take (k + 1) = l.take k ++ [q] ∧ l.drop (k + 1) = rest := by
  intro l
  induction l with
  | nil => intro k q rest h; cases k <;> simp at h
  | cons a l ih =>
    intro k q rest h
    cases k with
    | zero => simp at h; obtain ⟨rfl, rfl⟩ := h; simp
    | succ k =>
      simp only [List.drop_succ_cons] at h
      have := ih k q rest h
      simp [List.take_succ_cons, this.1, this.2]

theorem drop_nil_take {α : Type} : ∀ (l : List α) (k : Nat), l.drop k = [] → l.take k = l := by
  intro l
  induction l with
  | nil => intro k _; simp
  | cons a l ih =>
    intro k h
    cases k with
    | zero => simp at h
    | succ k => simp only [List.drop_succ_cons] at h; simp [ih k h]

/-- The pooled-read invariant: the queries done are a prefix `take k`, all answered from ONE
    pinned version `v` with `head-at-lease ≤ v ≤ head`. -/
def PinInv (db : Nat → Db) (h0 : Nat) (qs : List (Db → R)) (s : RS Db R) : Prop :=
  h0 ≤ s.head ∧ ∃ k, s.todo = qs.drop k ∧
    ((k = 0 ∧ s.pin = none ∧ s.done = []) ∨
     (∃ v, s.pin = some v ∧ h0 ≤ v ∧ v ≤ s.head ∧ s.done = (qs.take k).map (fun q => q (db v))))

theorem pinInv_step (db : Nat → Db) (h0 : Nat) (qs : List (Db → R)) :
    ∀ s s', PStep db s s' → PinInv db h0 qs s → PinInv db h0 qs s' := by
  intro s s' hst hinv
  obtain ⟨hh, k, htodo, hcase⟩ := hinv
  cases hst with
  | commit =>
    refine ⟨Nat.le_succ_of_le hh, k, htodo, ?_⟩
    rcases hcase with h | ⟨v, hp, h1, h2, hd⟩
    · exact Or.inl h
    · exact Or.inr ⟨v, hp, h1, Nat.le_succ_of_le h2, hd⟩
  | query q rest hq =>
    rw [htodo] at hq
    obtain ⟨htake, hdrop⟩ := drop_cons_take qs k q rest hq
    refine ⟨hh, k + 1, hdrop.symm, Or.inr ?_⟩
    rcases hcase with ⟨rfl, hp, hd⟩ | ⟨v, hp, h1, h2, hd⟩
    · refine ⟨s.head, by simp [hp], hh, Nat.le_refl _, ?_⟩
      simp only [hp, Option.getD_none, hd, List.nil_append]
      simp only [Nat.zero_add] at htake
      simp [htake]
    · refine ⟨v, by simp [hp], h1, h2, ?_⟩
      simp [hp, hd, htake]

/-- **Theorem 5a (Pooled Read: Single Committed Snapshot):** for ANY database history, ANY
    multi-query read call and ANY interleaving of writer commits with its queries, once the call
    has run every query its results are `qs.map (· (db v))` for ONE committed version `v` with
    `head-at-lease ≤ v ≤ head-at-return` — no phantom or torn read across queries. -/
theorem pooled_read_single_snapshot (db : Nat → Db) (h0 : Nat) (qs : List (Db → R))
    (s : RS Db R) (hr : Star (PStep db) ⟨h0, none, [], qs⟩ s) (hdone : s.todo = []) :
    ∃ v, h0 ≤ v ∧ v ≤ s.head ∧ s.done = qs.map (fun q => q (db v)) := by
  have hinv := Star.induct_inv (PinInv db h0 qs) (pinInv_step db h0 qs) hr
    ⟨Nat.le_refl _, 0, by simp, Or.inl ⟨rfl, rfl, rfl⟩⟩
  obtain ⟨hh, k, htodo, hcase⟩ := hinv
  rw [hdone] at htodo
  have hall := drop_nil_take qs k htodo.symm
  rcases hcase with ⟨rfl, _, hd⟩ | ⟨v, _, h1, h2, hd⟩
  · simp at hall
    exact ⟨h0, Nat.le_refl _, hh, by simp [hd, ← hall]⟩
  · exact ⟨v, h1, h2, by rw [hd, hall]⟩

/-- **Theorem 5b (Writer-Mutex Fallback: Single Snapshot):** a fallback call (writer mutex held,
    no in-process commit can interleave) reads one version, the one at lease time. -/
theorem fallback_read_single_snapshot (db : Nat → Db) (h0 : Nat) (qs : List (Db → R))
    (s : RS Db R) (hr : Star (FStep db) ⟨h0, none, [], qs⟩ s) (hdone : s.todo = []) :
    s.head = h0 ∧ s.done = qs.map (fun q => q (db h0)) := by
  have key : ∀ t, Star (FStep db) ⟨h0, none, [], qs⟩ t →
      t.head = h0 ∧ ∃ k, t.todo = qs.drop k ∧ t.done = (qs.take k).map (fun q => q (db h0)) := by
    intro t ht
    induction ht with
    | refl => exact ⟨rfl, 0, by simp, by simp⟩
    | tail _ hst ih =>
      obtain ⟨hh, k, htodo, hd⟩ := ih
      cases hst with
      | query q rest hq =>
        rw [htodo] at hq
        obtain ⟨htake, hdrop⟩ := drop_cons_take qs k q rest hq
        exact ⟨hh, k + 1, hdrop.symm, by simp [hd, htake, hh]⟩
  obtain ⟨hh, k, htodo, hd⟩ := key s hr
  rw [hdone] at htodo
  exact ⟨hh, by rw [hd, drop_nil_take qs k htodo.symm]⟩

/-- **Theorem 5c (Counter-witness: Unpinned Reads Are Torn):** without the read transaction, a
    two-query call interleaved with one writer commit observes `[0, 1]` — results consistent with
    NO single committed version. -/
theorem counter_witness_readpool_without_tx :
    ∃ s : RS Nat Nat, Star (RawStep id) ⟨0, none, [], [id, id]⟩ s ∧ s.todo = [] ∧
      s.done = [0, 1] ∧ ¬ ∃ v, s.done = [id, id].map (fun q => q (id v)) := by
  refine ⟨⟨1, none, [0, 1], []⟩, ?_, rfl, rfl, ?_⟩
  · have h1 : RawStep (R := Nat) id ⟨0, none, [], [id, id]⟩ ⟨0, none, [0], [id]⟩ :=
      RawStep.query ⟨0, none, [], [id, id]⟩ id [id] rfl
    have h2 : RawStep (R := Nat) id ⟨0, none, [0], [id]⟩ ⟨1, none, [0], [id]⟩ :=
      RawStep.commit ⟨0, none, [0], [id]⟩
    have h3 : RawStep (R := Nat) id ⟨1, none, [0], [id]⟩ ⟨1, none, [0, 1], []⟩ :=
      RawStep.query ⟨1, none, [0], [id]⟩ id [] rfl
    exact .tail (.tail (.tail (.refl _) h1) h2) h3
  · rintro ⟨v, hv⟩
    simp only [List.map_cons, List.map_nil, id, List.cons.injEq] at hv
    omega

end Pin

/-! ## 6. ReadPool lock order & deadlock freedom -/

section Lock

variable {T Res : Type}

/-- Per-thread lock state: the resources held, the resource requested (blocked on). -/
structure TS (Res : Type) where
  holds : List Res
  wants : Option Res

/-- Wait-for edge: `t` requests a resource `u` holds. -/
def WaitsOn (st : T → TS Res) (t u : T) : Prop := ∃ r, (st t).wants = some r ∧ r ∈ (st u).holds

/-- The rank discipline: a thread only requests a resource ranked strictly above everything it
    holds. -/
def Disc (rank : Res → Nat) (st : T → TS Res) : Prop :=
  ∀ t r, (st t).wants = some r → ∀ h ∈ (st t).holds, rank h < rank r

theorem plus_first {σ : Type} {R : σ → σ → Prop} : ∀ {s t}, Plus R s t → ∃ m, R s m := by
  intro s t h
  induction h with
  | single h => exact ⟨_, h⟩
  | tail _ _ ih => exact ih

theorem waits_rank_lt (rank : Res → Nat) (st : T → TS Res) (hd : Disc rank st) :
    ∀ {t u}, Plus (WaitsOn st) t u → ∀ rt ru, (st t).wants = some rt → (st u).wants = some ru →
      rank rt < rank ru := by
  intro t u h
  induction h with
  | single h =>
    intro rt ru ht hu
    obtain ⟨r, hr, hmem⟩ := h
    rw [ht] at hr; cases hr
    exact hd _ ru hu _ hmem
  | tail _ h2 ih =>
    intro rt ru ht hu
    obtain ⟨rm, hm, hmem⟩ := h2
    exact Nat.lt_trans (ih rt rm ht hm) (hd _ ru hu _ hmem)

/-- **Theorem 6a (Wait-For Graph Is Acyclic):** under the rank discipline no thread waits on
    itself through any chain of wait-for edges — for any number of threads and resources. -/
theorem waitfor_acyclic (rank : Res → Nat) (st : T → TS Res) (hd : Disc rank st) (t : T) :
    ¬ Plus (WaitsOn st) t t := by
  intro h
  obtain ⟨m, r, hr, _⟩ := plus_first h
  exact Nat.lt_irrefl _ (waits_rank_lt rank st hd h r r hr hr)

def wantedRank (rank : Res → Nat) (st : T → TS Res) (t : T) : Nat :=
  match (st t).wants with
  | some r => rank r
  | none => 0

def maxWanted (rank : Res → Nat) (st : T → TS Res) : List T → Nat
  | [] => 0
  | t :: ts => max (wantedRank rank st t) (maxWanted rank st ts)

theorem le_maxWanted (rank : Res → Nat) (st : T → TS Res) :
    ∀ (ts : List T) t, t ∈ ts → wantedRank rank st t ≤ maxWanted rank st ts := by
  intro ts
  induction ts with
  | nil => intro t h; simp at h
  | cons a ts ih =>
    intro t h
    rcases List.mem_cons.mp h with rfl | h'
    · exact Nat.le_max_left _ _
    · exact Nat.le_trans (ih t h') (Nat.le_max_right _ _)

/-- **Theorem 6b (Progress):** among ANY finite set of threads closed under wait-for, if some
    thread is blocked then some thread is not blocked (it runs, or its request is free). -/
theorem waitfor_progress (rank : Res → Nat) (st : T → TS Res) (hd : Disc rank st) (ts : List T)
    (hcl : ∀ t u, t ∈ ts → WaitsOn st t u → u ∈ ts) :
    ∀ t ∈ ts, (∃ u, WaitsOn st t u) → ∃ u ∈ ts, ¬ ∃ v, WaitsOn st u v := by
  let M := maxWanted rank st ts
  have main : ∀ n t r, t ∈ ts → (st t).wants = some r → M - rank r < n → (∃ u, WaitsOn st t u) →
      ∃ u ∈ ts, ¬ ∃ v, WaitsOn st u v := by
    intro n
    induction n with
    | zero => intro t r _ _ h; exact absurd h (Nat.not_lt_zero _)
    | succ n ih =>
      intro t r ht hr hn ⟨u, hw⟩
      have hu := hcl t u ht hw
      obtain ⟨r', hr', hmem⟩ := hw
      rw [hr] at hr'; cases hr'
      by_cases hb : ∃ v, WaitsOn st u v
      · obtain ⟨v, ru, hru, _⟩ := hb
        have hlt := hd u ru hru r hmem
        have hle : rank ru ≤ M := by
          have := le_maxWanted rank st ts u hu
          simp only [wantedRank, hru] at this
          exact this
        exact ih u ru hu hru (by omega) ⟨v, ru, hru, by assumption⟩
      · exact ⟨u, hu, hb⟩
  intro t ht ⟨u, hw⟩
  obtain ⟨r, hr, _⟩ := hw
  exact main (M - rank r + 1) t r ht hr (Nat.lt_succ_self _) ⟨u, r, hr, by assumption⟩

/-- ReadPool resources: pool slots and the writer connection mutex share rank 0 (no nested
    lease, no writer request under a lease — the BM25 backfill drops its lease first); the
    snapshot cache mutex is rank 1 (`stats()` takes it under the writer mutex). On `:memory:` the
    lease IS the writer mutex. -/
inductive PRes where
  | slot (i : Nat)
  | writer
  | cache
  deriving DecidableEq

def prank : PRes → Nat
  | .slot _ => 0
  | .writer => 0
  | .cache => 1

/-- The ReadPool lock protocol of ANY number of threads over ANY number of slots: request any
    resource while holding nothing; request the cache while holding exactly the writer; acquire a
    free requested resource; release everything. -/
inductive Proto [DecidableEq T] : (T → TS PRes) → (T → TS PRes) → Prop where
  | request (st : T → TS PRes) (t : T) (r : PRes) : (st t).holds = [] → (st t).wants = none →
      Proto st (upd st t ⟨[], some r⟩)
  | requestCache (st : T → TS PRes) (t : T) : (st t).holds = [.writer] → (st t).wants = none →
      Proto st (upd st t ⟨[.writer], some .cache⟩)
  | acquire (st : T → TS PRes) (t : T) (r : PRes) : (st t).wants = some r →
      (∀ u, r ∉ (st u).holds) → Proto st (upd st t ⟨r :: (st t).holds, none⟩)
  | release (st : T → TS PRes) (t : T) : (st t).wants = none → Proto st (upd st t ⟨[], none⟩)

/-- BUG: request a resource while still holding the lease (backfill under the lease). -/
inductive ProtoBug [DecidableEq T] : (T → TS PRes) → (T → TS PRes) → Prop where
  | base {st st' : T → TS PRes} : Proto st st' → ProtoBug st st'
  | requestHolding (st : T → TS PRes) (t : T) (r : PRes) : (st t).wants = none →
      ProtoBug st (upd st t ⟨(st t).holds, some r⟩)

/-- Shape of a thread: at most ONE lease (slot or writer), plus the cache only under the writer;
    and the discipline. -/
def Shape (s : TS PRes) : Prop :=
  (s.holds.length ≤ 1 ∨ s.holds = [.cache, .writer]) ∧
  (∀ r, s.wants = some r → s.holds = [] ∨ (s.holds = [.writer] ∧ r = .cache))

theorem shape_disc (s : TS PRes) (h : Shape s) : ∀ r, s.wants = some r → ∀ x ∈ s.holds, prank x < prank r := by
  intro r hr x hx
  rcases h.2 r hr with he | ⟨he, rfl⟩
  · rw [he] at hx; simp at hx
  · rw [he] at hx; simp at hx; subst hx; decide

theorem proto_shape [DecidableEq T] : ∀ (st st' : T → TS PRes), Proto st st' →
    (∀ t, Shape (st t)) → ∀ t, Shape (st' t) := by
  intro st st' h hs t
  cases h with
  | request t0 r hh hw =>
    by_cases ht : t = t0
    · subst ht; simp only [upd_same]; exact ⟨Or.inl (by simp), fun _ _ => Or.inl rfl⟩
    · rw [upd_other _ _ ht]; exact hs t
  | requestCache t0 hh hw =>
    by_cases ht : t = t0
    · subst ht; simp only [upd_same]
      exact ⟨Or.inl (by simp), fun r hr => Or.inr ⟨rfl, by simp at hr; exact hr.symm⟩⟩
    · rw [upd_other _ _ ht]; exact hs t
  | acquire t0 r hw hfree =>
    by_cases ht : t = t0
    · subst ht; simp only [upd_same]
      refine ⟨?_, fun _ h => by simp at h⟩
      rcases (hs t).2 r hw with he | ⟨he, rfl⟩
      · rw [he]; exact Or.inl (by simp)
      · rw [he]; exact Or.inr rfl
    · rw [upd_other _ _ ht]; exact hs t
  | release t0 hw =>
    by_cases ht : t = t0
    · subst ht; simp only [upd_same]; exact ⟨Or.inl (by simp), fun _ h => by simp at h⟩
    · rw [upd_other _ _ ht]; exact hs t

/-- **Theorem 6c (ReadPool Deadlock Freedom):** from any state in which every thread is idle or
    well-shaped, along EVERY trace of the protocol — any number of reader threads `N`, any number
    of pool slots `K` — each thread holds at most one lease, the wait-for graph stays acyclic,
    and if any thread is blocked some thread can proceed. -/
theorem readpool_protocol_acyclic [DecidableEq T] (st0 st : T → TS PRes)
    (h0 : ∀ t, Shape (st0 t)) (hr : Star Proto st0 st) :
    (∀ t, Shape (st t)) ∧ (∀ t, ¬ Plus (WaitsOn st) t t) ∧
    (∀ ts : List T, (∀ t u, t ∈ ts → WaitsOn st t u → u ∈ ts) →
      ∀ t ∈ ts, (∃ u, WaitsOn st t u) → ∃ u ∈ ts, ¬ ∃ v, WaitsOn st u v) := by
  have hs : ∀ t, Shape (st t) :=
    Star.induct_inv (fun s => ∀ t, Shape (s t)) (fun s s' h hs => proto_shape s s' h hs) hr h0
  have hd : Disc prank st := fun t r hw x hx => shape_disc (st t) (hs t) r hw x hx
  exact ⟨hs, waitfor_acyclic prank st hd, fun ts hcl => waitfor_progress prank st hd ts hcl⟩

/-- A database action executed on a connection: reads never change committed state; a write
    (`IMMEDIATE` tx) exists only on the writer connection. -/
inductive ConnStep {Dbs : Type} (mutate : Dbs → Dbs) : PRes → Dbs → Dbs → Prop where
  | read (c : PRes) (d : Dbs) : ConnStep mutate c d d
  | write (d : Dbs) : ConnStep mutate .writer d (mutate d)

/-- BUG: the backfill rebuilds the index on the leased read-only connection. -/
inductive ConnStepBug {Dbs : Type} (mutate : Dbs → Dbs) : PRes → Dbs → Dbs → Prop where
  | base {c d d'} : ConnStep mutate c d d' → ConnStepBug mutate c d d'
  | writeOnSlot (i : Nat) (d : Dbs) : ConnStepBug mutate (.slot i) d (mutate d)

/-- **Theorem 6d (Read-Only Pool Slots):** any sequence of actions on a pooled connection leaves
    the committed database unchanged. -/
theorem readpool_slot_steps_readonly {Dbs : Type} (mutate : Dbs → Dbs) (i : Nat) (d d' : Dbs)
    (h : Star (ConnStep mutate (.slot i)) d d') : d' = d := by
  induction h with
  | refl => rfl
  | tail _ hs ih => cases hs; exact ih

/-- **Theorem 6e (Counter-witness: Backfill Holding Its Lease Deadlocks):** on `:memory:` the
    lease is the writer mutex; requesting the writer for the backfill while still holding the
    lease puts the thread on a wait-for cycle with itself (reachable from all-idle). -/
theorem counter_witness_backfill_holds_lease :
    let st0 : Nat → TS PRes := fun _ => ⟨[], none⟩
    let st1 := upd st0 0 ⟨[], some .writer⟩
    let st2 := upd st1 0 ⟨[.writer], none⟩
    let st3 := upd st2 0 ⟨[.writer], some .writer⟩
    Star ProtoBug st0 st3 ∧ Plus (WaitsOn st3) 0 0 ∧ ¬ Disc prank st3 := by
  intro st0 st1 st2 st3
  have h1 : ProtoBug st0 st1 := .base (.request st0 0 .writer rfl rfl)
  have h2 : ProtoBug st1 st2 := by
    have := Proto.acquire st1 0 .writer (by simp [st1]) (by
      intro u; by_cases hu : u = 0
      · subst hu; simp [st1]
      · simp [st1, st0, upd, hu])
    simpa [st1, st2] using ProtoBug.base this
  have h3 : ProtoBug st2 st3 := by
    have := ProtoBug.requestHolding st2 0 .writer (by simp [st2])
    simpa [st2, st3] using this
  refine ⟨.tail (.tail (.tail (.refl _) h1) h2) h3, .single ⟨.writer, by simp [st3], by simp [st3]⟩, ?_⟩
  intro hd
  exact Nat.lt_irrefl _ (hd 0 .writer (by simp [st3]) .writer (by simp [st3]))

/-- **Theorem 6f (Counter-witness: Read Connection Writes):** with the buggy backfill a pooled
    connection changes the committed database. -/
theorem counter_witness_read_conn_writes :
    ConnStepBug (· + 1) (.slot 0) 0 1 ∧ ¬ ConnStep (· + 1) (.slot 0) 0 1 := by
  refine ⟨.writeOnSlot 0 0, fun h => ?_⟩
  cases h

end Lock

end SACE.DeltaAndReadPool
