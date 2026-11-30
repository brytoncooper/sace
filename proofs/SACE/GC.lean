/-!
# SACE Proof 3: Snapshot Pinning vs. Concurrent Offline GC (Unbounded)

Proves §5.5 for ANY number of agents (`AgentId : Type`), ANY number of refs (`RefId : Type`),
and ANY unbounded sequence of commits, transactions, two-step `rebase_tx`s, and GC sweeps:
  1. `gc_noDanglingRef`: Every ref always points to an existing snapshot in `objects`.
  2. `gc_noDanglingTxBase`: Every active transaction's `base` snapshot always exists in `objects`.
-/

namespace SACE.GC

abbrev SnapId := Nat

structure State (AgentId RefId : Type) where
  objects  : SnapId → Prop
  refs     : RefId → SnapId
  nextSnap : SnapId
  txBase   : AgentId → Option SnapId
  pins     : AgentId → SnapId → Prop

/-- A snapshot is a GC root if any ref points to it or any agent holds a pin on it. -/
def isRoot {AgentId RefId : Type} (st : State AgentId RefId) (snap : SnapId) : Prop :=
  (∃ r : RefId, st.refs r = snap) ∨ (∃ a : AgentId, st.pins a snap)

/-- Initial state: snapshot 0 exists, all refs point to 0, all agents are idle with no pins. -/
def initState {AgentId RefId : Type} : State AgentId RefId :=
  { objects  := fun s => s = 0
    refs     := fun _ => 0
    nextSnap := 1
    txBase   := fun _ => none
    pins     := fun _ _ => False }

/-- Transition relation for the unbounded pinning + GC protocol. -/
inductive Step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId] :
    State AgentId RefId → State AgentId RefId → Prop where

  /-- A commit creates a fresh snapshot and advances ref `r` via CAS. -/
  | landCommit (st : State AgentId RefId) (r : RefId) :
      Step st
        { st with
          objects  := fun s => st.objects s ∨ s = st.nextSnap
          refs     := fun r' => if r' = r then st.nextSnap else st.refs r'
          nextSnap := st.nextSnap + 1 }

  /-- Agent `a` begins a transaction on ref `r`, atomically pinning `st.refs r`. -/
  | beginTx (st : State AgentId RefId) (a : AgentId) (r : RefId)
      (hIdle : st.txBase a = none) :
      Step st
        { st with
          txBase := fun a' => if a' = a then some (st.refs r) else st.txBase a'
          pins   := fun a' s => if a' = a then s = st.refs r else st.pins a' s }

  /-- Step 1 of `rebase_tx`: pin the new snapshot `st.refs r` BEFORE releasing the old pin. -/
  | rebasePinNew (st : State AgentId RefId) (a : AgentId) (r : RefId) (old : SnapId)
      (hActive : st.txBase a = some old) :
      Step st
        { st with
          txBase := fun a' => if a' = a then some (st.refs r) else st.txBase a'
          pins   := fun a' s => if a' = a then (st.pins a s ∨ s = st.refs r) else st.pins a' s }

  /-- Step 2 of `rebase_tx`: drop old pins, keeping the pin on the current `txBase`. -/
  | rebaseUnpinOld (st : State AgentId RefId) (a : AgentId) (cur : SnapId)
      (hActive : st.txBase a = some cur) :
      Step st
        { st with
          pins := fun a' s => if a' = a then s = cur else st.pins a' s }

  /-- Agent `a` commits or aborts, clearing `txBase` and releasing all pins. -/
  | endTx (st : State AgentId RefId) (a : AgentId) (cur : SnapId)
      (hActive : st.txBase a = some cur) :
      Step st
        { st with
          txBase := fun a' => if a' = a then none else st.txBase a'
          pins   := fun a' s => if a' = a then False else st.pins a' s }

  /-- Offline mark-and-sweep GC deletes every snapshot that is not a root. -/
  | gcSweep (st : State AgentId RefId) :
      Step st
        { st with
          objects := fun s => st.objects s ∧ isRoot st s }

/-- Reachable states from `initState` in any finite number of steps. -/
inductive Reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId] :
    State AgentId RefId → Prop where
  | base : Reachable initState
  | step {s₁ s₂} : Reachable s₁ → Step s₁ s₂ → Reachable s₂

/-- Inductive invariant: every ref exists in `objects`, and every active `txBase` is pinned
    and exists in `objects`. -/
def Inv {AgentId RefId : Type} (st : State AgentId RefId) : Prop :=
  (∀ r : RefId, st.objects (st.refs r)) ∧
  (∀ a : AgentId, ∀ s : SnapId, st.txBase a = some s → st.pins a s ∧ st.objects s)

theorem inv_init {AgentId RefId : Type} : Inv (initState (AgentId := AgentId) (RefId := RefId)) := by
  constructor
  · intro _; rfl
  · intro _ _ h; cases h

theorem inv_step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {s₁ s₂ : State AgentId RefId} (hInv : Inv s₁) (hStep : Step s₁ s₂) : Inv s₂ := by
  rcases hInv with ⟨hRefs, hTx⟩
  cases hStep with
  | landCommit r =>
    constructor
    · intro r'
      by_cases hr : r' = r
      · subst hr; simp
      · simp [hr]; exact Or.inl (hRefs r')
    · intro a s hBase
      rcases hTx a s hBase with ⟨hPin, hObj⟩
      exact ⟨hPin, Or.inl hObj⟩
  | beginTx a r hIdle =>
    constructor
    · exact hRefs
    · intro a' s hBase
      by_cases ha : a' = a
      · subst ha
        simp at hBase
        subst hBase
        exact ⟨by simp, hRefs r⟩
      · simp [ha] at hBase
        rcases hTx a' s hBase with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
  | rebasePinNew a r old hActive =>
    constructor
    · exact hRefs
    · intro a' s hBase
      by_cases ha : a' = a
      · subst ha
        simp at hBase
        subst hBase
        exact ⟨by simp, hRefs r⟩
      · simp [ha] at hBase
        rcases hTx a' s hBase with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
  | rebaseUnpinOld a cur hActive =>
    constructor
    · exact hRefs
    · intro a' s hBase
      by_cases ha : a' = a
      · subst a'
        rw [hActive] at hBase
        injection hBase with hs
        subst hs
        rcases hTx a cur hActive with ⟨_, hObj⟩
        exact ⟨by simp, hObj⟩
      · rcases hTx a' s hBase with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
  | endTx a cur hActive =>
    constructor
    · exact hRefs
    · intro a' s hBase
      by_cases ha : a' = a
      · subst ha; simp at hBase
      · simp [ha] at hBase
        rcases hTx a' s hBase with ⟨hPin, hObj⟩
        exact ⟨by simp [ha, hPin], hObj⟩
  | gcSweep =>
    constructor
    · intro r
      exact ⟨hRefs r, Or.inl ⟨r, rfl⟩⟩
    · intro a s hBase
      rcases hTx a s hBase with ⟨hPin, hObj⟩
      exact ⟨hPin, hObj, Or.inr ⟨a, hPin⟩⟩

theorem inv_reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {st : State AgentId RefId} (h : Reachable st) : Inv st := by
  induction h with
  | base => exact inv_init
  | step _ hStep ih => exact inv_step ih hStep

/-- Theorem 1 (Unbounded GC Safety for Refs):
    For any number of agents and refs, every ref always points to a live snapshot. -/
theorem gc_noDanglingRef {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {st : State AgentId RefId} (h : Reachable st) (r : RefId) :
    st.objects (st.refs r) :=
  (inv_reachable h).1 r

/-- Theorem 2 (Unbounded GC Safety for Open Transactions & Rebase):
    For any number of agents and refs, every active transaction's base snapshot
    always exists in `objects`. -/
theorem gc_noDanglingTxBase {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    {st : State AgentId RefId} (h : Reachable st) (a : AgentId) (s : SnapId)
    (hBase : st.txBase a = some s) :
    st.objects s :=
  ((inv_reachable h).2 a s hBase).2

end SACE.GC
