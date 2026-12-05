/-!
# SACE Proof 36: Fail-Closed Transactional Test Gate (Unbounded) (#241)

Mirrors `models/test_gate.qnt` for ANY transaction ids (`Tx : Type`), ANY snapshot ids
(`Snap : Type`), unbounded revisions and ANY unbounded sequence of begins, edits, rebases,
queued tests, test results, foreign commits, server restarts, commits and aborts.

A queued `run_tests` writes a durable gate row (`tx_test_gates`: tx ↦ base snapshot) before
it is acknowledged; the job and its result live in memory and are lost on restart. A commit of
a gated tx needs a passing in-memory result for exactly its current revision and base, a gate
naming that base, and (`CommitPreconditions`, under the commit lock) the branch tip to still
be that snapshot. Commit and abort delete the gate in the same SQLite transaction that closes
the tx.

`passed t` is a ghost log of the (revision, snapshot) pairs a test of `t` passed on, and
`queued t` records that `t` queued a test since it was opened.

Proved:
  1. `invClosedTxHasNoGate`: a closed tx holds neither a gate row nor a job.
  2. `invQueuedTxStaysGated`: an open tx that queued a test holds a gate row (restarts never
     drop it).
  3. `gated_commit_lands_tested`: whenever a tx that queued a test may commit, the snapshot it
     lands on (the tip) is one a passing test of its CURRENT revision ran on.
  4. `restart_keeps_gates`: a restart leaves every gate row in place.
  5. `bug_no_tip_check_lands_untested`: without the tip precondition, a reachable state lets a
     gated tx land on a snapshot no test covered (the planted bug is real).
-/

namespace SACE.TestGate

inductive Status where
  | pending
  | passed
  | failed
  deriving DecidableEq, Repr

structure Job (Snap : Type) where
  status : Status
  rev    : Nat
  base   : Snap

structure State (Tx Snap : Type) where
  tip    : Snap
  isOpen : Tx → Bool
  base   : Tx → Snap
  rev    : Tx → Nat
  gate   : Tx → Option Snap
  job    : Tx → Option (Job Snap)
  passed : Tx → List (Nat × Snap)
  queued : Tx → Bool

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

@[simp] theorem upd_ne {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β)
    (h : x ≠ a) : upd f a b x = f x := by
  simp [upd, h]

variable {Tx Snap : Type} [DecidableEq Tx]

/-- `Queue::commit_gate` plus `CommitPreconditions` (`checkTip = true` in the real system). -/
def MayCommit (checkTip : Bool) (s : State Tx Snap) (t : Tx) : Prop :=
  (s.gate t = none ∧ s.job t = none) ∨
  ∃ j, s.job t = some j ∧ j.status = .passed ∧ j.rev = s.rev t ∧ j.base = s.base t ∧
    s.gate t = some (s.base t) ∧ (checkTip = true → s.tip = s.base t)

def initial (tip : Snap) (base : Snap) : State Tx Snap where
  tip := tip
  isOpen := fun _ => false
  base := fun _ => base
  rev := fun _ => 0
  gate := fun _ => none
  job := fun _ => none
  passed := fun _ => []
  queued := fun _ => false

inductive Step (checkTip : Bool) : State Tx Snap → State Tx Snap → Prop where
  | begin (t : Tx) (closed : s.isOpen t = false) :
      Step checkTip s { s with
        isOpen := upd s.isOpen t true, base := upd s.base t s.tip, rev := upd s.rev t 0,
        passed := upd s.passed t [], queued := upd s.queued t false }
  | edit (t : Tx) (o : s.isOpen t = true) :
      Step checkTip s { s with rev := upd s.rev t (s.rev t + 1) }
  | rebase (t : Tx) (o : s.isOpen t = true) :
      Step checkTip s { s with base := upd s.base t s.tip }
  | queue (t : Tx) (o : s.isOpen t = true) :
      Step checkTip s { s with
        gate := upd s.gate t (some (s.base t)),
        job := upd s.job t (some ⟨.pending, s.rev t, s.base t⟩),
        queued := upd s.queued t true }
  | finish (t : Tx) (j : Job Snap) (ok : Bool) (h : s.job t = some j)
      (p : j.status = .pending) :
      Step checkTip s { s with
        job := upd s.job t (some { j with status := if ok then .passed else .failed }),
        passed := if ok then upd s.passed t ((j.rev, j.base) :: s.passed t) else s.passed }
  | foreign (next : Snap) :
      Step checkTip s { s with tip := next }
  | restart :
      Step checkTip s { s with job := fun _ => none }
  | commit (t : Tx) (o : s.isOpen t = true) (m : MayCommit checkTip s t) (next : Snap) :
      Step checkTip s { s with
        isOpen := upd s.isOpen t false, gate := upd s.gate t none, job := upd s.job t none,
        tip := next }
  | abort (t : Tx) (o : s.isOpen t = true) :
      Step checkTip s { s with
        isOpen := upd s.isOpen t false, gate := upd s.gate t none, job := upd s.job t none }

inductive Reachable (checkTip : Bool) (tip base : Snap) : State Tx Snap → Prop where
  | initial : Reachable checkTip tip base (initial tip base)
  | step (past : Reachable checkTip tip base s) (change : Step checkTip s s') :
      Reachable checkTip tip base s'

/-- The inductive invariant. -/
structure Inv (s : State Tx Snap) : Prop where
  closed : ∀ t, s.isOpen t = false → s.gate t = none ∧ s.job t = none
  gated  : ∀ t, s.isOpen t = true → s.queued t = true → s.gate t ≠ none
  passes : ∀ t j, s.job t = some j → j.status = .passed → (j.rev, j.base) ∈ s.passed t

omit [DecidableEq Tx] in
theorem inv_initial (tip base : Snap) : Inv (initial (Tx := Tx) tip base) where
  closed := by intro t _; exact ⟨rfl, rfl⟩
  gated := by intro t h; simp [initial] at h
  passes := by intro t j h; simp [initial] at h

theorem inv_step {checkTip : Bool} {s s' : State Tx Snap} (h : Inv s)
    (change : Step checkTip s s') : Inv s' := by
  cases change with
  | begin t0 closed0 =>
    refine ⟨?_, ?_, ?_⟩
    · intro t ht
      by_cases e : t = t0
      · subst e; simp at ht
      · simp [e] at ht ⊢; exact h.closed t ht
    · intro t ho hq
      by_cases e : t = t0
      · subst e; simp at hq
      · simp [e] at ho hq ⊢; exact h.gated t ho hq
    · intro t j hj hs
      by_cases e : t = t0
      · subst e
        have := (h.closed t closed0).2
        simp [this] at hj
      · simp [e] at hj ⊢; exact h.passes t j hj hs
  | edit t0 o0 =>
    exact ⟨h.closed, h.gated, h.passes⟩
  | rebase t0 o0 =>
    exact ⟨h.closed, h.gated, h.passes⟩
  | queue t0 o0 =>
    refine ⟨?_, ?_, ?_⟩
    · intro t ht
      by_cases e : t = t0
      · subst e; simp [o0] at ht
      · simp [e]; exact h.closed t ht
    · intro t ho hq
      by_cases e : t = t0
      · subst e; simp
      · simp [e] at hq ⊢; exact h.gated t ho hq
    · intro t j hj hs
      by_cases e : t = t0
      · subst e; simp at hj; subst hj; simp at hs
      · simp [e] at hj; exact h.passes t j hj hs
  | finish t0 j0 ok h0 p0 =>
    refine ⟨?_, ?_, ?_⟩
    · intro t ht
      by_cases e : t = t0
      · subst e
        have := (h.closed t ht).2
        simp [this] at h0
      · simp [e]; exact h.closed t ht
    · intro t ho hq
      exact h.gated t ho hq
    · intro t j hj hs
      by_cases e : t = t0
      · subst e
        simp at hj
        subst hj
        cases ok with
        | true => simp
        | false => simp at hs
      · simp [e] at hj
        have := h.passes t j hj hs
        cases ok with
        | true => simp [e, this]
        | false => simpa using this
  | foreign next =>
    exact ⟨h.closed, h.gated, h.passes⟩
  | restart =>
    refine ⟨?_, h.gated, ?_⟩
    · intro t ht; exact ⟨(h.closed t ht).1, rfl⟩
    · intro t j hj; simp at hj
  | commit t0 o0 m0 next =>
    refine ⟨?_, ?_, ?_⟩
    · intro t ht
      by_cases e : t = t0
      · subst e; simp
      · simp [e] at ht ⊢; exact h.closed t ht
    · intro t ho hq
      by_cases e : t = t0
      · subst e; simp at ho
      · simp [e] at ho ⊢; exact h.gated t ho hq
    · intro t j hj hs
      by_cases e : t = t0
      · subst e; simp at hj
      · simp [e] at hj; exact h.passes t j hj hs
  | abort t0 o0 =>
    refine ⟨?_, ?_, ?_⟩
    · intro t ht
      by_cases e : t = t0
      · subst e; simp
      · simp [e] at ht ⊢; exact h.closed t ht
    · intro t ho hq
      by_cases e : t = t0
      · subst e; simp at ho
      · simp [e] at ho ⊢; exact h.gated t ho hq
    · intro t j hj hs
      by_cases e : t = t0
      · subst e; simp at hj
      · simp [e] at hj; exact h.passes t j hj hs

theorem reachable_inv {checkTip : Bool} {tip base : Snap} {s : State Tx Snap}
    (r : Reachable checkTip tip base s) : Inv s := by
  induction r with
  | initial => exact inv_initial tip base
  | step _ change ih => exact inv_step ih change

/-- 1. A closed tx holds neither a gate row nor a job. -/
theorem invClosedTxHasNoGate {checkTip : Bool} {tip base : Snap} {s : State Tx Snap}
    (r : Reachable checkTip tip base s) (t : Tx) (h : s.isOpen t = false) :
    s.gate t = none ∧ s.job t = none :=
  (reachable_inv r).closed t h

/-- 2. An open tx that queued a test holds a gate row. -/
theorem invQueuedTxStaysGated {checkTip : Bool} {tip base : Snap} {s : State Tx Snap}
    (r : Reachable checkTip tip base s) (t : Tx) (ho : s.isOpen t = true)
    (hq : s.queued t = true) : s.gate t ≠ none :=
  (reachable_inv r).gated t ho hq

/-- 3. A gated tx may only commit onto a snapshot a passing test of its current revision
    ran on. -/
theorem gated_commit_lands_tested {tip base : Snap} {s : State Tx Snap}
    (r : Reachable true tip base s) (t : Tx) (ho : s.isOpen t = true)
    (hq : s.queued t = true) (m : MayCommit true s t) : (s.rev t, s.tip) ∈ s.passed t := by
  have h := reachable_inv r
  rcases m with ⟨hg, _⟩ | ⟨j, hj, hs, hr, hb, _, ht⟩
  · exact absurd hg (h.gated t ho hq)
  · have hp := h.passes t j hj hs
    rw [hr, hb] at hp
    rw [ht rfl]
    exact hp

/-- 4. A restart drops in-memory jobs but never a durable gate row. -/
theorem restart_keeps_gates {checkTip : Bool} {s s' : State Tx Snap}
    (change : Step checkTip s s') (hr : s' = { s with job := fun _ => none }) :
    s'.gate = s.gate := by
  subst hr; rfl

/-- 5. The planted bug: without the tip precondition a reachable gated tx can land on a
    snapshot no passing test of it covered. -/
theorem bug_no_tip_check_lands_untested :
    ∃ s : State Unit Nat, Reachable false 0 0 s ∧ s.isOpen () = true ∧ s.queued () = true ∧
      MayCommit false s () ∧ (s.rev (), s.tip) ∉ s.passed () := by
  let s0 : State Unit Nat := initial 0 0
  let s1 : State Unit Nat := { s0 with
    isOpen := upd s0.isOpen () true, base := upd s0.base () s0.tip, rev := upd s0.rev () 0,
    passed := upd s0.passed () [], queued := upd s0.queued () false }
  let s2 : State Unit Nat := { s1 with
    gate := upd s1.gate () (some (s1.base ())),
    job := upd s1.job () (some ⟨.pending, s1.rev (), s1.base ()⟩),
    queued := upd s1.queued () true }
  let j : Job Nat := ⟨.pending, 0, 0⟩
  let s3 : State Unit Nat := { s2 with
    job := upd s2.job () (some { j with status := .passed }),
    passed := upd s2.passed () ((j.rev, j.base) :: s2.passed ()) }
  let s4 : State Unit Nat := { s3 with tip := 1 }
  have r1 : Reachable false 0 0 s1 := .step .initial (.begin () rfl)
  have r2 : Reachable false 0 0 s2 := .step r1 (.queue () (by simp [s1, upd]))
  have r3 : Reachable false 0 0 s3 := by
    have hstep :=
      @Step.finish Unit Nat _ false s2 () j true (by simp [s2, s1, s0, upd, j, initial]) rfl
    simpa [s3] using Reachable.step r2 hstep
  have r4 : Reachable false 0 0 s4 := .step r3 (.foreign 1)
  refine ⟨s4, r4, by simp [s4, s3, s2, s1, upd], by simp [s4, s3, s2, upd], ?_, ?_⟩
  · right
    exact ⟨{ j with status := .passed }, by simp [s4, s3, upd], rfl,
      by simp [s4, s3, s2, s1, upd, j], by simp [s4, s3, s2, s1, s0, upd, j, initial],
      by simp [s4, s3, s2, s1, s0, upd, initial], by intro h; cases h⟩
  · simp [s4, s3, s2, s1, upd, j]

/-- The server certifies each linear ancestor step with its resolved impact. -/
structure AncestorStep (Snap Scope : Type) where
  parent : Snap
  child : Snap
  touches : Scope → Prop
  global : Bool
  resolved : Bool

def SafeStep {Scope : Type} (tested : Scope → Prop) (change : AncestorStep Snap Scope) :
    Prop :=
  change.global = false ∧ change.resolved = true ∧
    (∀ scope, tested scope → ¬ change.touches scope)

/-- A missing parent, a merge, or an incomplete walk cannot supply this witness. -/
inductive LinearHistory {Scope : Type} : Snap → Snap → List (AncestorStep Snap Scope) → Prop
  | empty (base : Snap) : LinearHistory base base []
  | next (change : AncestorStep Snap Scope) (rest : LinearHistory change.child tip tail) :
      LinearHistory change.parent tip (change :: tail)

def Fresh {Scope : Type} (tested : Scope → Prop) (base tip : Snap) : Prop :=
  ∃ changes, LinearHistory base tip changes ∧ ∀ change ∈ changes, SafeStep tested change

/-- Each certified edge preserves observations in the tested scope. Induction composes
    the edge guarantees over histories of arbitrary length. -/
theorem tested_scope_preserved {Scope Value : Type} {tested : Scope → Prop}
    {base tip : Snap} {changes : List (AncestorStep Snap Scope)}
    (history : LinearHistory base tip changes)
    (safe : ∀ change ∈ changes, SafeStep tested change)
    (observe : Snap → Scope → Value)
    (locallyPreserved : ∀ change, SafeStep tested change →
      ∀ scope, tested scope → observe change.parent scope = observe change.child scope)
    (scope : Scope) (member : tested scope) : observe base scope = observe tip scope := by
  induction history with
  | empty => rfl
  | next change rest ih =>
    exact (locallyPreserved change (safe change (by simp)) scope member).trans
      (ih (by intro c hc; exact safe c (by simp [hc])))

/-- Replace the exact-head precondition with a certified linear suffix. The original
    durable-gate, job, base, and revision checks still apply. -/
def MayCommitFresh {Scope : Type} (s : State Tx Snap) (t : Tx)
    (tested : Scope → Prop) : Prop :=
  (s.gate t = none ∧ s.job t = none) ∨
  (MayCommit false s t ∧ Fresh tested (s.base t) s.tip)

theorem gated_commit_lands_fresh {Scope : Type} {tip base : Snap} {s : State Tx Snap}
    (r : Reachable false tip base s) (t : Tx) (ho : s.isOpen t = true)
    (hq : s.queued t = true) (tested : Scope → Prop) (allowed : MayCommitFresh s t tested) :
    (s.rev t, s.base t) ∈ s.passed t ∧ Fresh tested (s.base t) s.tip := by
  have inv := reachable_inv r
  rcases allowed with ⟨missing, _⟩ | ⟨receipt, fresh⟩
  · exact absurd missing (inv.gated t ho hq)
  · rcases receipt with ⟨missing, _⟩ | ⟨job, found, passed, rev, base, _, _⟩
    · exact absurd missing (inv.gated t ho hq)
    · have testedBase := inv.passes t job found passed
      rw [rev, base] at testedBase
      exact ⟨testedBase, fresh⟩

end SACE.TestGate
