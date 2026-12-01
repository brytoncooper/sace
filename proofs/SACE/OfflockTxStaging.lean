/-!
# SACE.OfflockTxStaging — Off-Lock Transaction Staging & Preview (issue #64, Part 3)

Unbounded proofs matching `models/offlock_tx_staging.qnt`, for ARBITRARY transaction ids,
ARBITRARY write types and ARBITRARY interleavings of any number of agents.

Protocol: the repo runtime's inner mutex is held only for BRIEF critical sections; the
expensive work (adapter parsing, derived writes, `preview_tx` projection, commit validation)
runs off the lock on a snapshot. Every tx-scoped operation is split into two atomic halves:

* `begin_tx`               allocate the tx (`live`, version `0`, nothing staged).
* `start_stage t w`        refused (`TxBusy`) unless `t` is live, not `Mutating`, not
                           `Committing`; marks `Mutating` and snapshots `(version, staged)`.
* `finish_stage t`         re-checks that `t` is still live: installs `snapshot ∪ {w}`,
                           acknowledges `w`, bumps the version, clears `Mutating`. A tx that was
                           aborted / reaped off-lock gets NO write and NO acknowledgement.
* `start_preview t`        refused while `Committing`; clones the staged snapshot.
* `finish_preview t`       read-only: drops the snapshot.
* `start_commit t`         refused unless live, not `Mutating`, not `Committing`; marks
                           `Committing` and snapshots the staged writes.
* `finish_commit t ok`     `ok`: head `∪=` snapshot, tx committed (closed); otherwise the tx
                           survives live with its staged writes intact.
* `abort_tx t`/`reap_tx t` refused while `Committing`; otherwise closes `t` — even while it is
                           `Mutating` or `Previewing` off-lock.

Every guard reads only the acting tx's own record plus the runtime lock, and no step leaves the
lock held between two halves.

Main theorems (on every reachable state / step):
1. `reachable_noLostStagedWrites` — every acknowledged write of a live tx is staged; every
   acknowledged write of a committed tx is in the head.
2. `reachable_noMutatingAndCommitting` — no tx is both `Mutating` and `Committing`.
3. `reachable_abortedNeverResurrects` + `step_closed_frozen` — a closed tx stays closed, its
   staged/acknowledged writes never change again, and no late `finish_*` is ever applied to it.
4. `startPreview_pure` / `finishPreview_pure` — preview never changes any tx's staged writes,
   acknowledgements or status, nor the head.
5. `cross_tx_progress` + `post_other` + `guards_local` — while another tx is `Mutating` or
   `Previewing`, a distinct tx can always `begin_tx`, `start_stage`, `finish_stage`, abort,
   `start_commit` and `finish_commit`, and a step of one tx never touches another's record.

The four planted Quint bugs are proved to break the protocol:
`bug_no_mutating_guard_loses_write`, `bug_resurrect_after_abort`,
`bug_hold_lock_blocks_other_txs`, `bug_preview_writeback_loses_write`.
-/

namespace SACE.OfflockTxStaging

/-- Tx lifecycle (`unalloc` = id not yet handed out by `begin_tx`). -/
inductive Status where
  | unalloc
  | live
  | aborted
  | committed
  deriving DecidableEq

/-- An in-flight off-lock stage: write `w`, computed on the snapshot `(ver, base)`. -/
structure StageOp (W : Type) where
  w : W
  ver : Nat
  base : W → Prop

/-- One transaction's record inside the runtime. -/
structure TxRec (W : Type) where
  status : Status
  version : Nat
  staged : W → Prop
  /-- Ghost: writes acknowledged to the client by `finish_stage`. -/
  acked : W → Prop
  /-- `Mutating` iff `some`. -/
  stage : Option (StageOp W)
  /-- `Committing` iff `some` (the commit snapshot). -/
  commit : Option (W → Prop)
  /-- `Previewing` iff `some` (the preview snapshot). -/
  preview : Option (W → Prop)
  /-- Ghost: the tx was ever aborted / reaped / committed. -/
  terminated : Bool

structure State (Tx W : Type) where
  txs : Tx → TxRec W
  head : W → Prop
  /-- Holder of the runtime mutex as observed BETWEEN steps. -/
  lock : Option Tx
  /-- Ghost: some `finish_*` was applied to a terminated tx. -/
  lateAccepted : Bool

variable {Tx W : Type} [DecidableEq Tx]

def emptyW : W → Prop := fun _ => False
def ins (S : W → Prop) (w : W) : W → Prop := fun x => S x ∨ x = w
def unionW (A B : W → Prop) : W → Prop := fun x => A x ∨ B x

def upd (f : Tx → TxRec W) (t : Tx) (r : TxRec W) : Tx → TxRec W :=
  fun x => if x = t then r else f x

@[simp] theorem upd_same (f : Tx → TxRec W) (t : Tx) (r : TxRec W) : upd f t r t = r := by
  simp [upd]

@[simp] theorem upd_other (f : Tx → TxRec W) {t x : Tx} (r : TxRec W) (h : x ≠ t) :
    upd f t r x = f x := by
  simp [upd, h]

/-- Post-state of one brief critical section on tx `t`. -/
def post (s : State Tx W) (t : Tx) (r : TxRec W) (hd : W → Prop) (la : Bool) : State Tx W :=
  { txs := upd s.txs t r, head := hd, lock := s.lock, lateAccepted := la }

def lockFree (s : State Tx W) (t : Tx) : Prop := s.lock = none ∨ s.lock = some t

/-! ### Guards: only the acting tx's own record plus the lock -/

def canBegin (s : State Tx W) (t : Tx) : Prop :=
  (s.txs t).status = .unalloc ∧ lockFree s t

def canStartStage (s : State Tx W) (t : Tx) : Prop :=
  (s.txs t).status = .live ∧ (s.txs t).stage = none ∧ (s.txs t).commit = none ∧ lockFree s t

def canStartPreview (s : State Tx W) (t : Tx) : Prop :=
  (s.txs t).status = .live ∧ (s.txs t).commit = none ∧ (s.txs t).preview = none ∧ lockFree s t

def canStartCommit (s : State Tx W) (t : Tx) : Prop :=
  (s.txs t).status = .live ∧ (s.txs t).stage = none ∧ (s.txs t).commit = none ∧ lockFree s t

def canAbort (s : State Tx W) (t : Tx) : Prop :=
  (s.txs t).status = .live ∧ (s.txs t).commit = none ∧ lockFree s t

/-! ### Transitions -/

def doBegin (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with status := .live, version := 0, staged := emptyW, acked := emptyW }
    s.head s.lateAccepted

def doStartStage (s : State Tx W) (t : Tx) (w : W) : State Tx W :=
  post s t { s.txs t with stage := some ⟨w, (s.txs t).version, (s.txs t).staged⟩ }
    s.head s.lateAccepted

/-- `finish_stage` applying the off-lock result (the real protocol does so only on a live tx). -/
def doFinishStageOk (s : State Tx W) (t : Tx) (op : StageOp W) : State Tx W :=
  post s t { s.txs t with status := .live, staged := ins op.base op.w, version := op.ver + 1,
                          acked := ins (s.txs t).acked op.w, stage := none }
    s.head (s.lateAccepted || (s.txs t).terminated)

/-- `finish_stage` on a tx that died off-lock: drop the result, no write, no ack. -/
def doFinishStageGone (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with stage := none } s.head s.lateAccepted

def doStartPreview (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with preview := some (s.txs t).staged } s.head s.lateAccepted

def doFinishPreview (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with preview := none } s.head s.lateAccepted

def doStartCommit (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with commit := some (s.txs t).staged } s.head s.lateAccepted

def doFinishCommitOk (s : State Tx W) (t : Tx) (snap : W → Prop) : State Tx W :=
  post s t { s.txs t with status := .committed, staged := emptyW, commit := none,
                          terminated := true }
    (unionW s.head snap) (s.lateAccepted || (s.txs t).terminated)

/-- Failed commit (Phase 1 / Phase 2 rejection): the tx survives with its staged writes. -/
def doFinishCommitFail (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with commit := none } s.head s.lateAccepted

/-- `abort_tx` and `reap_tx` share this critical section. -/
def doClose (s : State Tx W) (t : Tx) : State Tx W :=
  post s t { s.txs t with status := .aborted, staged := emptyW, terminated := true }
    s.head s.lateAccepted

inductive Step : State Tx W → State Tx W → Prop where
  | beginTx {s : State Tx W} (t : Tx) (h : canBegin s t) : Step s (doBegin s t)
  | startStage {s : State Tx W} (t : Tx) (w : W) (h : canStartStage s t) :
      Step s (doStartStage s t w)
  | finishStageOk {s : State Tx W} (t : Tx) (op : StageOp W) (hop : (s.txs t).stage = some op)
      (hlive : (s.txs t).status = .live) (hf : lockFree s t) : Step s (doFinishStageOk s t op)
  | finishStageGone {s : State Tx W} (t : Tx) (op : StageOp W)
      (hop : (s.txs t).stage = some op) (hdead : (s.txs t).status ≠ .live)
      (hf : lockFree s t) : Step s (doFinishStageGone s t)
  | startPreview {s : State Tx W} (t : Tx) (h : canStartPreview s t) :
      Step s (doStartPreview s t)
  | finishPreview {s : State Tx W} (t : Tx) (v : W → Prop) (hp : (s.txs t).preview = some v)
      (hf : lockFree s t) : Step s (doFinishPreview s t)
  | startCommit {s : State Tx W} (t : Tx) (h : canStartCommit s t) : Step s (doStartCommit s t)
  | finishCommitOk {s : State Tx W} (t : Tx) (snap : W → Prop)
      (hc : (s.txs t).commit = some snap) (hlive : (s.txs t).status = .live)
      (hf : lockFree s t) : Step s (doFinishCommitOk s t snap)
  | finishCommitFail {s : State Tx W} (t : Tx) (snap : W → Prop)
      (hc : (s.txs t).commit = some snap) (hf : lockFree s t) : Step s (doFinishCommitFail s t)
  | abortTx {s : State Tx W} (t : Tx) (h : canAbort s t) : Step s (doClose s t)
  | reapTx {s : State Tx W} (t : Tx) (h : canAbort s t) : Step s (doClose s t)

def idleRec : TxRec W :=
  { status := .unalloc, version := 0, staged := emptyW, acked := emptyW, stage := none,
    commit := none, preview := none, terminated := false }

def initState : State Tx W :=
  { txs := fun _ => idleRec, head := emptyW, lock := none, lateAccepted := false }

inductive Reachable : State Tx W → Prop where
  | init : Reachable initState
  | step {s s' : State Tx W} : Reachable s → Step s s' → Reachable s'

/-! ### Inductive invariant -/

/-- Per-tx invariant, relative to the repo head. -/
structure TxInv (hd : W → Prop) (r : TxRec W) : Prop where
  noLostOpen : r.status = .live → ∀ w, r.acked w → r.staged w
  noLostCommitted : r.status = .committed → ∀ w, r.acked w → hd w
  exclusive : r.stage = none ∨ r.commit = none
  stageBase : ∀ op, r.stage = some op → r.status = .live → op.base = r.staged
  commitSnap : ∀ snap, r.commit = some snap → r.status = .live ∧ snap = r.staged
  unallocIdle : r.status = .unalloc →
    r.stage = none ∧ r.commit = none ∧ r.preview = none ∧ r.terminated = false
  termClosed : r.terminated = true → r.status = .aborted ∨ r.status = .committed

structure Inv (s : State Tx W) : Prop where
  txs : ∀ t, TxInv s.head (s.txs t)
  lockFree : s.lock = none
  noLate : s.lateAccepted = false

theorem TxInv.mono {hd hd' : W → Prop} {r : TxRec W} (hi : TxInv hd r)
    (hm : ∀ w, hd w → hd' w) : TxInv hd' r where
  noLostOpen := hi.noLostOpen
  noLostCommitted := fun hc w ha => hm w (hi.noLostCommitted hc w ha)
  exclusive := hi.exclusive
  stageBase := hi.stageBase
  commitSnap := hi.commitSnap
  unallocIdle := hi.unallocIdle
  termClosed := hi.termClosed

theorem TxInv.live_not_terminated {hd : W → Prop} {r : TxRec W} (hi : TxInv hd r)
    (hl : r.status = .live) : r.terminated = false := by
  cases ht : r.terminated
  · rfl
  · rcases hi.termClosed ht with h | h <;> rw [hl] at h <;> cases h

theorem inv_post {s : State Tx W} (h : Inv s) (t : Tx) (r : TxRec W) (hd : W → Prop)
    (la : Bool) (hmono : ∀ w, s.head w → hd w) (hr : TxInv hd r) (hla : la = false) :
    Inv (post s t r hd la) where
  txs := fun x => by
    by_cases hx : x = t
    · subst hx
      simpa [post] using hr
    · simpa [post, hx] using (h.txs x).mono hmono
  lockFree := h.lockFree
  noLate := hla

omit [DecidableEq Tx] in
theorem init_inv : Inv (initState : State Tx W) where
  txs := fun _ =>
    { noLostOpen := fun hl => by simp [initState, idleRec] at hl
      noLostCommitted := fun hc => by simp [initState, idleRec] at hc
      exclusive := Or.inl rfl
      stageBase := fun op hop => by simp [initState, idleRec] at hop
      commitSnap := fun snap hc => by simp [initState, idleRec] at hc
      unallocIdle := fun _ => ⟨rfl, rfl, rfl, rfl⟩
      termClosed := fun ht => by simp [initState, idleRec] at ht }
  lockFree := rfl
  noLate := rfl

section Steps

variable {s : State Tx W} (h : Inv s)
include h

theorem inv_begin (t : Tx) (hg : canBegin s t) : Inv (doBegin s t) := by
  have hr := h.txs t
  obtain ⟨hs, hc, _, ht⟩ := hr.unallocIdle hg.1
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := fun _ w ha => by simp [emptyW] at ha
      noLostCommitted := fun hc' => by simp at hc'
      exclusive := Or.inl hs
      stageBase := fun op hop => by simp [hs] at hop
      commitSnap := fun snap hsnap => by simp [hc] at hsnap
      unallocIdle := fun hu => by simp at hu
      termClosed := fun ht' => by simp [ht] at ht' }

theorem inv_startStage (t : Tx) (w : W) (hg : canStartStage s t) :
    Inv (doStartStage s t w) := by
  have hr := h.txs t
  obtain ⟨hl, _, hc, _⟩ := hg
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := Or.inr hc
      stageBase := fun op hop _ => by
        simp at hop
        subst hop
        rfl
      commitSnap := fun snap hsnap => by simp [hc] at hsnap
      unallocIdle := fun hu => by simp [hl] at hu
      termClosed := hr.termClosed }

theorem inv_finishStageOk (t : Tx) (op : StageOp W) (hop : (s.txs t).stage = some op)
    (hlive : (s.txs t).status = .live) : Inv (doFinishStageOk s t op) := by
  have hr := h.txs t
  have hnt := hr.live_not_terminated hlive
  have hbase := hr.stageBase op hop hlive
  have hc : (s.txs t).commit = none := by
    rcases hr.exclusive with hs | hc
    · rw [hs] at hop; cases hop
    · exact hc
  refine inv_post h t _ _ _ (fun _ x => x) ?_ (by simp [h.noLate, hnt])
  exact
    { noLostOpen := fun _ w ha => by
        rcases ha with ha | ha
        · left
          rw [hbase]
          exact hr.noLostOpen hlive w ha
        · exact Or.inr ha
      noLostCommitted := fun hc' => by simp at hc'
      exclusive := Or.inl rfl
      stageBase := fun op' hop' => by simp at hop'
      commitSnap := fun snap hsnap => by simp [hc] at hsnap
      unallocIdle := fun hu => by simp at hu
      termClosed := fun ht => by simp [hnt] at ht }

theorem inv_finishStageGone (t : Tx) : Inv (doFinishStageGone s t) := by
  have hr := h.txs t
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := Or.inl rfl
      stageBase := fun op hop => by simp at hop
      commitSnap := hr.commitSnap
      unallocIdle := fun hu => by
        obtain ⟨_, hc, hp, ht⟩ := hr.unallocIdle hu
        exact ⟨rfl, hc, hp, ht⟩
      termClosed := hr.termClosed }

theorem inv_startPreview (t : Tx) (hg : canStartPreview s t) : Inv (doStartPreview s t) := by
  have hr := h.txs t
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := hr.exclusive
      stageBase := hr.stageBase
      commitSnap := hr.commitSnap
      unallocIdle := fun hu => by simp [hg.1] at hu
      termClosed := hr.termClosed }

theorem inv_finishPreview (t : Tx) : Inv (doFinishPreview s t) := by
  have hr := h.txs t
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := hr.exclusive
      stageBase := hr.stageBase
      commitSnap := hr.commitSnap
      unallocIdle := fun hu => by
        obtain ⟨hs, hc, _, ht⟩ := hr.unallocIdle hu
        exact ⟨hs, hc, rfl, ht⟩
      termClosed := hr.termClosed }

theorem inv_startCommit (t : Tx) (hg : canStartCommit s t) : Inv (doStartCommit s t) := by
  have hr := h.txs t
  obtain ⟨hl, hs, _, _⟩ := hg
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := Or.inl hs
      stageBase := fun op hop => by simp [hs] at hop
      commitSnap := fun snap hsnap => by
        simp at hsnap
        exact ⟨hl, hsnap.symm⟩
      unallocIdle := fun hu => by simp [hl] at hu
      termClosed := hr.termClosed }

theorem inv_finishCommitOk (t : Tx) (snap : W → Prop) (hc : (s.txs t).commit = some snap)
    (hlive : (s.txs t).status = .live) : Inv (doFinishCommitOk s t snap) := by
  have hr := h.txs t
  have hnt := hr.live_not_terminated hlive
  have hsnap := (hr.commitSnap snap hc).2
  have hs : (s.txs t).stage = none := by
    rcases hr.exclusive with hs | hc'
    · exact hs
    · rw [hc'] at hc; cases hc
  refine inv_post h t _ _ _ (fun w x => Or.inl x) ?_ (by simp [h.noLate, hnt])
  exact
    { noLostOpen := fun hl => by simp at hl
      noLostCommitted := fun _ w ha => by
        right
        rw [hsnap]
        exact hr.noLostOpen hlive w ha
      exclusive := Or.inr rfl
      stageBase := fun op hop => by simp [hs] at hop
      commitSnap := fun snap' hsnap' => by simp at hsnap'
      unallocIdle := fun hu => by simp at hu
      termClosed := fun _ => Or.inr rfl }

theorem inv_finishCommitFail (t : Tx) : Inv (doFinishCommitFail s t) := by
  have hr := h.txs t
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := hr.noLostOpen
      noLostCommitted := hr.noLostCommitted
      exclusive := Or.inr rfl
      stageBase := hr.stageBase
      commitSnap := fun snap hsnap => by simp at hsnap
      unallocIdle := fun hu => by
        obtain ⟨hs, _, hp, ht⟩ := hr.unallocIdle hu
        exact ⟨hs, rfl, hp, ht⟩
      termClosed := hr.termClosed }

theorem inv_close (t : Tx) (hg : canAbort s t) : Inv (doClose s t) := by
  have hr := h.txs t
  obtain ⟨_, hc, _⟩ := hg
  refine inv_post h t _ _ _ (fun _ x => x) ?_ h.noLate
  exact
    { noLostOpen := fun hl => by simp at hl
      noLostCommitted := fun hc' => by simp at hc'
      exclusive := hr.exclusive
      stageBase := fun op _ hl => by simp at hl
      commitSnap := fun snap hsnap => by simp [hc] at hsnap
      unallocIdle := fun hu => by simp at hu
      termClosed := fun _ => Or.inl rfl }

end Steps

theorem step_inv {s s' : State Tx W} (h : Inv s) (hs : Step s s') : Inv s' := by
  cases hs with
  | beginTx t hg => exact inv_begin h t hg
  | startStage t w hg => exact inv_startStage h t w hg
  | finishStageOk t op hop hlive _ => exact inv_finishStageOk h t op hop hlive
  | finishStageGone t _ _ _ _ => exact inv_finishStageGone h t
  | startPreview t hg => exact inv_startPreview h t hg
  | finishPreview t _ _ _ => exact inv_finishPreview h t
  | startCommit t hg => exact inv_startCommit h t hg
  | finishCommitOk t snap hc hlive _ => exact inv_finishCommitOk h t snap hc hlive
  | finishCommitFail t _ _ _ => exact inv_finishCommitFail h t
  | abortTx t hg => exact inv_close h t hg
  | reapTx t hg => exact inv_close h t hg

theorem reachable_inv {s : State Tx W} (hr : Reachable s) : Inv s := by
  induction hr with
  | init => exact init_inv
  | step _ hs ih => exact step_inv ih hs

/-! ### Safety theorems -/

/-- **No lost staged writes.** -/
theorem reachable_noLostStagedWrites {s : State Tx W} (hr : Reachable s) (t : Tx) :
    ((s.txs t).status = .live → ∀ w, (s.txs t).acked w → (s.txs t).staged w) ∧
    ((s.txs t).status = .committed → ∀ w, (s.txs t).acked w → s.head w) :=
  ⟨((reachable_inv hr).txs t).noLostOpen, ((reachable_inv hr).txs t).noLostCommitted⟩

/-- **Per-tx mutual exclusion** of `Mutating` and `Committing`. -/
theorem reachable_noMutatingAndCommitting {s : State Tx W} (hr : Reachable s) (t : Tx) :
    ¬((s.txs t).stage ≠ none ∧ (s.txs t).commit ≠ none) := by
  intro ⟨hs, hc⟩
  rcases ((reachable_inv hr).txs t).exclusive with h | h
  · exact hs h
  · exact hc h

/-- **No resurrection (state form).** A terminated tx is closed, and no late `finish_stage` /
    `finish_commit` was ever applied to a terminated tx. -/
theorem reachable_abortedNeverResurrects {s : State Tx W} (hr : Reachable s) :
    (∀ t, (s.txs t).terminated = true →
      (s.txs t).status = .aborted ∨ (s.txs t).status = .committed) ∧
    s.lateAccepted = false :=
  ⟨fun t => ((reachable_inv hr).txs t).termClosed, (reachable_inv hr).noLate⟩

/-- **No resurrection (step form).** Once a tx is aborted / reaped / committed, every further
    step — including the late `finish_stage` of a stage that was off-lock when it closed —
    leaves its status, version, staged writes and acknowledgements frozen. -/
theorem step_closed_frozen {s s' : State Tx W} (hr : Reachable s) (hs : Step s s') (t : Tx)
    (ht : (s.txs t).terminated = true) :
    (s'.txs t).status = (s.txs t).status ∧ (s'.txs t).version = (s.txs t).version ∧
    (s'.txs t).staged = (s.txs t).staged ∧ (s'.txs t).acked = (s.txs t).acked ∧
    (s'.txs t).terminated = true := by
  have hi := (reachable_inv hr).txs t
  have hnl : (s.txs t).status ≠ .live := by
    intro hl
    rw [hi.live_not_terminated hl] at ht
    cases ht
  have hnu : (s.txs t).status ≠ .unalloc := by
    intro hu
    rw [(hi.unallocIdle hu).2.2.2] at ht
    cases ht
  cases hs with
  | beginTx t' hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnu
    · simp [doBegin, post, hx, ht]
  | startStage t' w hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnl
    · simp [doStartStage, post, hx, ht]
  | finishStageOk t' op _ hlive _ =>
    by_cases hx : t = t'
    · subst hx; exact absurd hlive hnl
    · simp [doFinishStageOk, post, hx, ht]
  | finishStageGone t' _ _ _ _ =>
    by_cases hx : t = t'
    · subst hx; simp [doFinishStageGone, post, ht]
    · simp [doFinishStageGone, post, hx, ht]
  | startPreview t' hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnl
    · simp [doStartPreview, post, hx, ht]
  | finishPreview t' _ _ _ =>
    by_cases hx : t = t'
    · subst hx; simp [doFinishPreview, post, ht]
    · simp [doFinishPreview, post, hx, ht]
  | startCommit t' hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnl
    · simp [doStartCommit, post, hx, ht]
  | finishCommitOk t' _ _ hlive _ =>
    by_cases hx : t = t'
    · subst hx; exact absurd hlive hnl
    · simp [doFinishCommitOk, post, hx, ht]
  | finishCommitFail t' _ _ _ =>
    by_cases hx : t = t'
    · subst hx; simp [doFinishCommitFail, post, ht]
    · simp [doFinishCommitFail, post, hx, ht]
  | abortTx t' hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnl
    · simp [doClose, post, hx, ht]
  | reapTx t' hg =>
    by_cases hx : t = t'
    · subst hx; exact absurd hg.1 hnl
    · simp [doClose, post, hx, ht]

/-- A `finish_stage` whose tx was closed while the stage ran off-lock can only be the
    rejecting `finishStageGone`: no write is installed and nothing is acknowledged. -/
theorem late_finish_stage_rejected {s : State Tx W} (hr : Reachable s) (t : Tx)
    (op : StageOp W) (_hop : (s.txs t).stage = some op) (ht : (s.txs t).terminated = true) :
    ¬ Step s (doFinishStageOk s t op) := by
  intro hs
  have hfz := step_closed_frozen hr hs t ht
  have hi := (reachable_inv hr).txs t
  have hnl : (s.txs t).status ≠ .live := by
    intro hl
    rw [hi.live_not_terminated hl] at ht
    cases ht
  have : ((doFinishStageOk s t op).txs t).status = .live := by simp [doFinishStageOk, post]
  rw [hfz.1] at this
  exact hnl this

/-! ### Preview purity -/

theorem startPreview_pure (s : State Tx W) (t : Tx) :
    (doStartPreview s t).head = s.head ∧ (doStartPreview s t).lock = s.lock ∧
    ∀ x, ((doStartPreview s t).txs x).staged = (s.txs x).staged ∧
         ((doStartPreview s t).txs x).acked = (s.txs x).acked ∧
         ((doStartPreview s t).txs x).status = (s.txs x).status := by
  refine ⟨rfl, rfl, fun x => ?_⟩
  by_cases hx : x = t
  · subst hx; simp [doStartPreview, post]
  · simp [doStartPreview, post, hx]

theorem finishPreview_pure (s : State Tx W) (t : Tx) :
    (doFinishPreview s t).head = s.head ∧ (doFinishPreview s t).lock = s.lock ∧
    ∀ x, ((doFinishPreview s t).txs x).staged = (s.txs x).staged ∧
         ((doFinishPreview s t).txs x).acked = (s.txs x).acked ∧
         ((doFinishPreview s t).txs x).status = (s.txs x).status := by
  refine ⟨rfl, rfl, fun x => ?_⟩
  by_cases hx : x = t
  · subst hx; simp [doFinishPreview, post]
  · simp [doFinishPreview, post, hx]

/-! ### Cross-tx independence and progress -/

/-- A step of tx `t` never touches the record of any other tx. -/
theorem post_other (s : State Tx W) {t x : Tx} (r : TxRec W) (hd : W → Prop) (la : Bool)
    (hx : x ≠ t) : (post s t r hd la).txs x = s.txs x := by
  simp [post, hx]

omit [DecidableEq Tx] in
/-- Every guard of tx `t` depends only on `t`'s own record and the lock. -/
theorem guards_local {s s' : State Tx W} {t : Tx} (hrec : s'.txs t = s.txs t)
    (hlock : s'.lock = s.lock) :
    (canBegin s' t ↔ canBegin s t) ∧ (canStartStage s' t ↔ canStartStage s t) ∧
    (canStartPreview s' t ↔ canStartPreview s t) ∧ (canStartCommit s' t ↔ canStartCommit s t) ∧
    (canAbort s' t ↔ canAbort s t) := by
  simp [canBegin, canStartStage, canStartPreview, canStartCommit, canAbort, lockFree, hrec,
    hlock]

/-- **Cross-tx progress.** On every reachable state, whatever tx `t1` is doing off-lock
    (`Mutating` or `Previewing`), a distinct tx `t2` can always run each of its own brief
    critical sections that its OWN record allows. -/
theorem cross_tx_progress {s : State Tx W} (hr : Reachable s) {t1 t2 : Tx} (_hne : t1 ≠ t2)
    (_hbusy : (s.txs t1).stage ≠ none ∨ (s.txs t1).preview ≠ none) :
    ((s.txs t2).status = .unalloc → Step s (doBegin s t2)) ∧
    (∀ w, (s.txs t2).status = .live → (s.txs t2).stage = none → (s.txs t2).commit = none →
      Step s (doStartStage s t2 w)) ∧
    (∀ op, (s.txs t2).stage = some op → ∃ s', Step s s') ∧
    ((s.txs t2).status = .live → (s.txs t2).commit = none → Step s (doClose s t2)) ∧
    ((s.txs t2).status = .live → (s.txs t2).stage = none → (s.txs t2).commit = none →
      Step s (doStartCommit s t2)) ∧
    (∀ snap, (s.txs t2).commit = some snap → ∃ s', Step s s') := by
  have hf : lockFree s t2 := Or.inl (reachable_inv hr).lockFree
  refine ⟨fun hu => Step.beginTx t2 ⟨hu, hf⟩,
    fun w hl hs hc => Step.startStage t2 w ⟨hl, hs, hc, hf⟩,
    fun op hop => ?_,
    fun hl hc => Step.abortTx t2 ⟨hl, hc, hf⟩,
    fun hl hs hc => Step.startCommit t2 ⟨hl, hs, hc, hf⟩,
    fun snap hc => ⟨_, Step.finishCommitFail t2 snap hc hf⟩⟩
  by_cases hl : (s.txs t2).status = .live
  · exact ⟨_, Step.finishStageOk t2 op hop hl hf⟩
  · exact ⟨_, Step.finishStageGone t2 op hop hl hf⟩

/-- No reachable state leaves the runtime lock held between two steps. -/
theorem reachable_lock_free {s : State Tx W} (hr : Reachable s) (t : Tx) : lockFree s t :=
  Or.inl (reachable_inv hr).lockFree

/-! ### Planted bugs (the Quint mutants), proved harmful -/

section Bugs

variable (t : Tx) (w : W)

/-- Bug 1 trace: `begin`, `start_commit`, then a `start_stage` the missing guard lets through,
    its `finish_stage`, then the commit lands its stale snapshot. -/
def bug1s1 : State Tx W := doBegin initState t
def bug1s2 : State Tx W := doStartCommit (bug1s1 t) t
def bug1s3 : State Tx W := doStartStage (bug1s2 t) t w
def bug1s4 : State Tx W := doFinishStageOk (bug1s3 t w) t ⟨w, 0, emptyW⟩
def bug1s5 : State Tx W := doFinishCommitOk (bug1s4 t w) t emptyW

/-- **Bug 1 (`offlock_tx_bug_no_mutating_guard`).** The real guard refuses the stage
    (`TxBusy`); without it the tx is `Mutating` and `Committing` at once, and the acknowledged
    write is lost by the landing commit. -/
theorem bug_no_mutating_guard_loses_write :
    ¬ canStartStage (bug1s2 (W := W) t) t ∧
    ((bug1s3 t w).txs t).stage ≠ none ∧ ((bug1s3 t w).txs t).commit ≠ none ∧
    ((bug1s5 t w).txs t).status = .committed ∧ ((bug1s5 t w).txs t).acked w ∧
    ¬ (bug1s5 t w).head w := by
  simp [canStartStage, bug1s1, bug1s2, bug1s3, bug1s4, bug1s5, doBegin, doStartCommit,
    doStartStage, doFinishStageOk, doFinishCommitOk, post, initState, idleRec, ins, unionW,
    emptyW]

/-- `finish_stage` that forgets to re-check the tx after the off-lock work. -/
def doFinishStageNoRecheck (s : State Tx W) (t : Tx) (op : StageOp W) : State Tx W :=
  doFinishStageOk s t op

def bug2s3 : State Tx W := doClose (doStartStage (doBegin initState t) t w) t
def bug2s4 : State Tx W := doFinishStageNoRecheck (bug2s3 t w) t ⟨w, 0, emptyW⟩

/-- **Bug 2 (`offlock_tx_bug_resurrect_after_abort`).** Abort lands while the stage is
    off-lock; the unchecked `finish_stage` resurrects the aborted tx and acknowledges a write
    on it. -/
theorem bug_resurrect_after_abort :
    ((bug2s3 t w).txs t).status = .aborted ∧ ((bug2s3 t w).txs t).stage ≠ none ∧
    ((bug2s4 t w).txs t).terminated = true ∧ ((bug2s4 t w).txs t).status = .live ∧
    ((bug2s4 t w).txs t).acked w ∧ (bug2s4 t w).lateAccepted = true := by
  simp [bug2s3, bug2s4, doFinishStageNoRecheck, doClose, doStartStage, doBegin,
    doFinishStageOk, post, initState, idleRec, ins, emptyW]

/-- `start_stage` that keeps the runtime mutex across the off-lock work. -/
def doStartStageHoldLock (s : State Tx W) (t : Tx) (w : W) : State Tx W :=
  { doStartStage s t w with lock := some t }

/-- **Bug 3 (`offlock_tx_bug_hold_lock_offlock`).** While `t` stages, every other tx is
    blocked: it can neither begin, stage, preview, commit nor abort. -/
theorem bug_hold_lock_blocks_other_txs (s : State Tx W) (t2 : Tx) (hne : t2 ≠ t) :
    ¬ canBegin (doStartStageHoldLock s t w) t2 ∧ ¬ canStartStage (doStartStageHoldLock s t w) t2 ∧
    ¬ canStartPreview (doStartStageHoldLock s t w) t2 ∧
    ¬ canStartCommit (doStartStageHoldLock s t w) t2 ∧
    ¬ canAbort (doStartStageHoldLock s t w) t2 := by
  have hne' : t ≠ t2 := fun h => hne h.symm
  simp [canBegin, canStartStage, canStartPreview, canStartCommit, canAbort, lockFree,
    doStartStageHoldLock, hne']

/-- `finish_preview` that writes its cloned snapshot back into the tx. -/
def doFinishPreviewWriteback (s : State Tx W) (t : Tx) (v : W → Prop) : State Tx W :=
  post s t { s.txs t with staged := v, preview := none } s.head s.lateAccepted

def bug4s4 : State Tx W :=
  doFinishStageOk (doStartStage (doStartPreview (doBegin initState t) t) t w) t ⟨w, 0, emptyW⟩
def bug4s5 : State Tx W := doFinishPreviewWriteback (bug4s4 t w) t emptyW

/-- **Bug 4 (`offlock_tx_bug_preview_writeback`).** A write staged while the preview ran
    off-lock is acknowledged and then clobbered by the preview's write-back. -/
theorem bug_preview_writeback_loses_write :
    ((bug4s4 t w).txs t).staged w ∧
    ((bug4s5 t w).txs t).status = .live ∧ ((bug4s5 t w).txs t).acked w ∧
    ¬ ((bug4s5 t w).txs t).staged w := by
  simp [bug4s4, bug4s5, doFinishPreviewWriteback, doFinishStageOk, doStartStage,
    doStartPreview, doBegin, post, initState, idleRec, ins, emptyW]

end Bugs

end SACE.OfflockTxStaging
