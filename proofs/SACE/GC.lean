/-!
# SACE Proof 3: Snapshot Pinning vs. Concurrent Offline GC, with `delete_ref` (Unbounded)

Proves §5.5 for ANY number of agents (`AgentId : Type`), ANY set of ref names (`RefId : Type`)
with a protected `main`, and ANY unbounded sequence of commits, branch creations, guarded
`delete_ref` / `delete_branch`s (#7, #27), transactions, two-step `rebase_tx`s, and GC sweeps.
Refs form a *partial* map `RefId → Option SnapId` (`none` = the ref does not exist).

  1. `gc_noDanglingRef`: Every existing ref points to an existing snapshot in `objects`.
  2. `gc_noDanglingTxBase`: Every active transaction's `base` snapshot exists in `objects`.
  3. `gc_openTxTargetRefExists`: Every open transaction's target ref exists. Pins alone keep (2)
     true when `delete_ref` skips its open-tx guard, so this separate invariant is the one the
     guard protects (`unguardedDelete_breaks_openTxTargetRefExists`).
  4. `gc_mainExists`: `main` always exists (`delete_main_breaks_mainExists` shows the guard is
     load-bearing).
  5. `deleteRef_preserves_inv`: guarded `delete_ref` preserves all of the above.
  6. `deletedHead_reclaimable`: after deleting a ref, its head is reclaimed by the next sweep
     *unless* it stays live through another ref or a pin. (Delta-parent / overlay-base
     liveness is handled by the delta-closure GC of `SACE/Delta.lean` / `models/delta.qnt`.)
-/

namespace SACE.GC

abbrev SnapId := Nat

structure State (AgentId RefId : Type) where
  objects  : SnapId → Prop
  refs     : RefId → Option SnapId
  nextSnap : SnapId
  txBase   : AgentId → Option SnapId
  txRef    : AgentId → Option RefId
  pins     : AgentId → SnapId → Prop

/-- A snapshot is a GC root if any existing ref points to it or any agent holds a pin on it. -/
def isRoot {AgentId RefId : Type} (st : State AgentId RefId) (snap : SnapId) : Prop :=
  (∃ r : RefId, st.refs r = some snap) ∨ (∃ a : AgentId, st.pins a snap)

/-- Offline mark-and-sweep: keep exactly the live roots. -/
def sweep {AgentId RefId : Type} (st : State AgentId RefId) : State AgentId RefId :=
  { st with objects := fun s => st.objects s ∧ isRoot st s }

/-- The state after removing ref `r` from the ref map. -/
def dropRef {AgentId RefId : Type} [DecidableEq RefId] (st : State AgentId RefId) (r : RefId) :
    State AgentId RefId :=
  { st with refs := fun r' => if r' = r then none else st.refs r' }

/-- Initial state: snapshot 0 exists, only `main` exists (pointing to 0), all agents are idle. -/
def initState {AgentId RefId : Type} [DecidableEq RefId] (main : RefId) : State AgentId RefId :=
  { objects  := fun s => s = 0
    refs     := fun r => if r = main then some 0 else none
    nextSnap := 1
    txBase   := fun _ => none
    txRef    := fun _ => none
    pins     := fun _ _ => False }

/-- Transition relation for the unbounded pinning + branch + GC protocol. -/
inductive Step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId] (main : RefId) :
    State AgentId RefId → State AgentId RefId → Prop where

  /-- A commit creates a fresh snapshot and advances existing ref `r` via CAS. -/
  | landCommit (st : State AgentId RefId) (r : RefId) (cur : SnapId)
      (hRef : st.refs r = some cur) :
      Step main st
        { st with
          objects  := fun s => st.objects s ∨ s = st.nextSnap
          refs     := fun r' => if r' = r then some st.nextSnap else st.refs r'
          nextSnap := st.nextSnap + 1 }

  /-- `create_branch(r, from_ref: src)`: a fresh ref sharing `src`'s head snapshot. -/
  | createRef (st : State AgentId RefId) (r src : RefId) (s : SnapId)
      (hNew : st.refs r = none) (hSrc : st.refs src = some s) :
      Step main st
        { st with refs := fun r' => if r' = r then some s else st.refs r' }

  /-- `delete_ref` / `delete_branch` (`CommitEngine::delete_ref`, the single engine-level guard,
      #256): refuses `main` and any ref an open transaction targets. -/
  | deleteRef (st : State AgentId RefId) (r : RefId) (s : SnapId)
      (hNotMain : r ≠ main) (hRef : st.refs r = some s)
      (hNoOpenTx : ∀ a : AgentId, st.txRef a ≠ some r) :
      Step main st (dropRef st r)

  /-- Agent `a` begins a transaction on existing ref `r`, atomically pinning its head. -/
  | beginTx (st : State AgentId RefId) (a : AgentId) (r : RefId) (head : SnapId)
      (hIdle : st.txBase a = none) (hRef : st.refs r = some head) :
      Step main st
        { st with
          txBase := fun a' => if a' = a then some head else st.txBase a'
          txRef  := fun a' => if a' = a then some r else st.txRef a'
          pins   := fun a' s => if a' = a then s = head else st.pins a' s }

  /-- Step 1 of `rebase_tx`: pin the target ref's new head BEFORE releasing the old pin. -/
  | rebasePinNew (st : State AgentId RefId) (a : AgentId) (r : RefId) (old head : SnapId)
      (hActive : st.txBase a = some old) (hTarget : st.txRef a = some r)
      (hRef : st.refs r = some head) :
      Step main st
        { st with
          txBase := fun a' => if a' = a then some head else st.txBase a'
          pins   := fun a' s => if a' = a then (st.pins a s ∨ s = head) else st.pins a' s }

  /-- Step 2 of `rebase_tx`: drop old pins, keeping the pin on the current `txBase`. -/
  | rebaseUnpinOld (st : State AgentId RefId) (a : AgentId) (cur : SnapId)
      (hActive : st.txBase a = some cur) :
      Step main st
        { st with
          pins := fun a' s => if a' = a then s = cur else st.pins a' s }

  /-- Agent `a` commits or aborts, clearing `txBase` / `txRef` and releasing all pins. -/
  | endTx (st : State AgentId RefId) (a : AgentId) (cur : SnapId)
      (hActive : st.txBase a = some cur) :
      Step main st
        { st with
          txBase := fun a' => if a' = a then none else st.txBase a'
          txRef  := fun a' => if a' = a then none else st.txRef a'
          pins   := fun a' s => if a' = a then False else st.pins a' s }

  /-- Offline mark-and-sweep GC deletes every snapshot that is not a root. -/
  | gcSweep (st : State AgentId RefId) :
      Step main st (sweep st)

/-- Reachable states from `initState main` in any finite number of steps. -/
inductive Reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (main : RefId) : State AgentId RefId → Prop where
  | base : Reachable main (initState main)
  | step {s₁ s₂} : Reachable main s₁ → Step main s₁ s₂ → Reachable main s₂

/-! ## Named invariants -/

def noDanglingRef {AgentId RefId : Type} (st : State AgentId RefId) : Prop :=
  ∀ r : RefId, ∀ s : SnapId, st.refs r = some s → st.objects s

def noDanglingTxBase {AgentId RefId : Type} (st : State AgentId RefId) : Prop :=
  ∀ a : AgentId, ∀ s : SnapId, st.txBase a = some s → st.pins a s ∧ st.objects s

/-- A transaction is open exactly when it has a target ref. -/
def txShape {AgentId RefId : Type} (st : State AgentId RefId) : Prop :=
  ∀ a : AgentId, st.txBase a = none ↔ st.txRef a = none

def openTxTargetRefExists {AgentId RefId : Type} (st : State AgentId RefId) : Prop :=
  ∀ a : AgentId, ∀ r : RefId, st.txRef a = some r → ∃ s, st.refs r = some s

def mainExists {AgentId RefId : Type} (main : RefId) (st : State AgentId RefId) : Prop :=
  ∃ s, st.refs main = some s

/-- Inductive invariant. -/
def Inv {AgentId RefId : Type} (main : RefId) (st : State AgentId RefId) : Prop :=
  noDanglingRef st ∧ noDanglingTxBase st ∧ txShape st ∧ openTxTargetRefExists st ∧
    mainExists main st

theorem inv_init {AgentId RefId : Type} [DecidableEq RefId] (main : RefId) :
    Inv main (initState (AgentId := AgentId) main) := by
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · intro r s h
    by_cases hr : r = main
    · subst hr; simp [initState] at h; subst h; rfl
    · simp [initState, hr] at h
  · intro _ _ h; cases h
  · intro _; simp [initState]
  · intro _ _ h; cases h
  · exact ⟨0, by simp [initState]⟩

/-- Guarded `delete_ref` preserves every invariant. -/
theorem deleteRef_preserves_inv {AgentId RefId : Type} [DecidableEq RefId]
    {main : RefId} {st : State AgentId RefId} {r : RefId}
    (hInv : Inv main st) (hNotMain : r ≠ main) (hNoOpenTx : ∀ a, st.txRef a ≠ some r) :
    Inv main (dropRef st r) := by
  rcases hInv with ⟨hRefs, hTx, hShape, hTarget, hMain⟩
  refine ⟨?_, hTx, hShape, ?_, ?_⟩
  · intro r' s h
    by_cases hr : r' = r
    · simp [dropRef, hr] at h
    · simp [dropRef, hr] at h; exact hRefs r' s h
  · intro a r' h
    have hne : r' ≠ r := by
      intro hr; subst hr; exact hNoOpenTx a h
    simpa [dropRef, hne] using hTarget a r' h
  · have hne : main ≠ r := fun h => hNotMain h.symm
    simpa [mainExists, dropRef, hne] using hMain

theorem inv_step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {main : RefId} {s₁ s₂ : State AgentId RefId}
    (hInv : Inv main s₁) (hStep : Step main s₁ s₂) : Inv main s₂ := by
  cases hStep with
  | deleteRef r s hNotMain hRef hNoOpenTx => exact deleteRef_preserves_inv hInv hNotMain hNoOpenTx
  | _ => ?_
  all_goals rcases hInv with ⟨hRefs, hTx, hShape, hTarget, hMain⟩
  case landCommit r cur hRef =>
    refine ⟨?_, ?_, hShape, ?_, ?_⟩
    · intro r' s h
      by_cases hr : r' = r
      · simp [hr] at h; exact Or.inr h.symm
      · simp [hr] at h; exact Or.inl (hRefs r' s h)
    · intro a s h
      rcases hTx a s h with ⟨hPin, hObj⟩
      exact ⟨hPin, Or.inl hObj⟩
    · intro a r' h
      by_cases hr : r' = r
      · subst hr; exact ⟨s₁.nextSnap, by simp⟩
      · simpa [hr] using hTarget a r' h
    · by_cases hr : main = r
      · subst hr; exact ⟨s₁.nextSnap, by simp⟩
      · simpa [mainExists, hr] using hMain
  case createRef r src s hNew hSrc =>
    refine ⟨?_, hTx, hShape, ?_, ?_⟩
    · intro r' s' h
      by_cases hr : r' = r
      · simp [hr] at h; subst h; exact hRefs src s hSrc
      · simp [hr] at h; exact hRefs r' s' h
    · intro a r' h
      by_cases hr : r' = r
      · subst hr; exact ⟨s, by simp⟩
      · simpa [hr] using hTarget a r' h
    · by_cases hr : main = r
      · subst hr; exact ⟨s, by simp⟩
      · simpa [mainExists, hr] using hMain
  case beginTx a r head hIdle hRef =>
    refine ⟨hRefs, ?_, ?_, ?_, hMain⟩
    · intro a' s h
      by_cases ha : a' = a
      · subst ha; simp at h; subst h; exact ⟨by simp, hRefs r head hRef⟩
      · simp [ha] at h
        rcases hTx a' s h with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
    · intro a'
      by_cases ha : a' = a
      · subst ha; simp
      · simpa [ha] using hShape a'
    · intro a' r' h
      by_cases ha : a' = a
      · subst ha; simp at h; subst h; exact ⟨head, hRef⟩
      · simp [ha] at h; exact hTarget a' r' h
  case rebasePinNew a r old head hActive hTargetA hRef =>
    refine ⟨hRefs, ?_, ?_, hTarget, hMain⟩
    · intro a' s h
      by_cases ha : a' = a
      · subst ha; simp at h; subst h; exact ⟨by simp, hRefs r head hRef⟩
      · simp [ha] at h
        rcases hTx a' s h with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
    · intro a'
      by_cases ha : a' = a
      · subst ha; simp [hTargetA]
      · simpa [ha] using hShape a'
  case rebaseUnpinOld a cur hActive =>
    refine ⟨hRefs, ?_, hShape, hTarget, hMain⟩
    intro a' s h
    by_cases ha : a' = a
    · subst a'
      rw [hActive] at h
      injection h with hs
      subst hs
      exact ⟨by simp, (hTx a cur hActive).2⟩
    · rcases hTx a' s h with ⟨hPin, hObj⟩
      exact ⟨by simp [ha, hPin], hObj⟩
  case endTx a cur hActive =>
    refine ⟨hRefs, ?_, ?_, ?_, hMain⟩
    · intro a' s h
      by_cases ha : a' = a
      · subst ha; simp at h
      · simp [ha] at h
        rcases hTx a' s h with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
    · intro a'
      by_cases ha : a' = a
      · subst ha; simp
      · simpa [ha] using hShape a'
    · intro a' r' h
      by_cases ha : a' = a
      · subst ha; simp at h
      · simp [ha] at h; exact hTarget a' r' h
  case gcSweep =>
    refine ⟨?_, ?_, hShape, hTarget, hMain⟩
    · intro r s h
      exact ⟨hRefs r s h, Or.inl ⟨r, h⟩⟩
    · intro a s h
      rcases hTx a s h with ⟨hPin, hObj⟩
      exact ⟨hPin, hObj, Or.inr ⟨a, hPin⟩⟩

theorem inv_reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {main : RefId} {st : State AgentId RefId} (h : Reachable main st) : Inv main st := by
  induction h with
  | base => exact inv_init main
  | step _ hStep ih => exact inv_step ih hStep

/-! ## Safety theorems -/

/-- Theorem 1 (Unbounded GC Safety for Refs): every existing ref points to a live snapshot. -/
theorem gc_noDanglingRef {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {main : RefId} {st : State AgentId RefId} (h : Reachable main st) (r : RefId) (s : SnapId)
    (hRef : st.refs r = some s) :
    st.objects s :=
  (inv_reachable h).1 r s hRef

/-- Theorem 2 (Unbounded GC Safety for Open Transactions & Rebase): every active
    transaction's base snapshot always exists in `objects`. -/
theorem gc_noDanglingTxBase {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {main : RefId} {st : State AgentId RefId} (h : Reachable main st) (a : AgentId) (s : SnapId)
    (hBase : st.txBase a = some s) :
    st.objects s :=
  ((inv_reachable h).2.1 a s hBase).2

/-- Theorem 3: every open transaction's target ref exists. -/
theorem gc_openTxTargetRefExists {AgentId RefId : Type} [DecidableEq AgentId]
    [DecidableEq RefId] {main : RefId} {st : State AgentId RefId} (h : Reachable main st)
    (a : AgentId) (r : RefId) (hTarget : st.txRef a = some r) :
    ∃ s, st.refs r = some s :=
  (inv_reachable h).2.2.2.1 a r hTarget

/-- Theorem 4: `main` always exists. -/
theorem gc_mainExists {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {main : RefId} {st : State AgentId RefId} (h : Reachable main st) :
    ∃ s, st.refs main = some s :=
  (inv_reachable h).2.2.2.2

/-! ## Conditional reclaimability of deleted branch snapshots -/

/-- A sweep removes every snapshot that is not a root. -/
theorem sweep_reclaims_nonRoot {AgentId RefId : Type} (st : State AgentId RefId) (s : SnapId)
    (hDead : ¬ isRoot st s) :
    ¬ (sweep st).objects s :=
  fun h => hDead h.2

/-- A sweep keeps every live root. -/
theorem sweep_keeps_root {AgentId RefId : Type} (st : State AgentId RefId) (s : SnapId)
    (hObj : st.objects s) (hRoot : isRoot st s) :
    (sweep st).objects s :=
  ⟨hObj, hRoot⟩

/-- Theorem 5 (Conditional reclaimability): once ref `r` with head `s` is deleted, the next
    sweep reclaims `s` unless another existing ref or a pin still reaches it. -/
theorem deletedHead_reclaimable {AgentId RefId : Type} [DecidableEq RefId]
    (st : State AgentId RefId) (r : RefId) (s : SnapId)
    (hOtherRefs : ∀ r', r' ≠ r → st.refs r' ≠ some s)
    (hUnpinned : ∀ a, ¬ st.pins a s) :
    ¬ (sweep (dropRef st r)).objects s := by
  apply sweep_reclaims_nonRoot
  rintro (⟨r', hr'⟩ | ⟨a, hPin⟩)
  · by_cases h : r' = r
    · simp [dropRef, h] at hr'
    · simp [dropRef, h] at hr'; exact hOtherRefs r' h hr'
  · exact hUnpinned a hPin

/-- Converse: a deleted ref's head that is still reached by another ref or a pin survives. -/
theorem deletedHead_kept_if_live {AgentId RefId : Type} [DecidableEq RefId]
    (st : State AgentId RefId) (r : RefId) (s : SnapId) (hObj : st.objects s)
    (hLive : (∃ r', r' ≠ r ∧ st.refs r' = some s) ∨ (∃ a, st.pins a s)) :
    (sweep (dropRef st r)).objects s := by
  refine sweep_keeps_root (dropRef st r) s hObj ?_
  rcases hLive with ⟨r', hne, hr'⟩ | hPin
  · exact Or.inl ⟨r', by simp [dropRef, hne, hr']⟩
  · exact Or.inr hPin

/-! ## The `delete_ref` guards are load-bearing (Lean counterparts of the planted bugs) -/

/-- `bugDeleteRefWithOpenTx`: deleting a ref an open transaction targets breaks
    `openTxTargetRefExists`, even though pins keep the tx base snapshot itself alive. -/
theorem unguardedDelete_breaks_openTxTargetRefExists {AgentId RefId : Type} [DecidableEq RefId]
    (st : State AgentId RefId) (a : AgentId) (r : RefId) (hTarget : st.txRef a = some r) :
    ¬ openTxTargetRefExists (dropRef st r) := by
  intro h
  rcases h a r (by simpa [dropRef] using hTarget) with ⟨_, hs⟩
  simp [dropRef] at hs

/-- `bugDeleteMain`: deleting `main` breaks `mainExists`. -/
theorem delete_main_breaks_mainExists {AgentId RefId : Type} [DecidableEq RefId]
    (st : State AgentId RefId) (main : RefId) :
    ¬ mainExists main (dropRef st main) := by
  rintro ⟨_, hs⟩
  simp [dropRef] at hs

end SACE.GC
