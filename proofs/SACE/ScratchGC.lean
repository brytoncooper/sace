/-!
# SACE Proof 33: Dead-PID & Stale Scratch / Cargo-Target GC (Unbounded) (#231)

Mirrors `models/scratch_gc.qnt` for ANY number of processes (`Pid : Type`), ANY number of
directories (`Dir : Type`), ANY TTL, and ANY unbounded sequence of process starts, crashes
(SIGKILL), PID reuse (restart), graceful shutdowns, in-flight `run_tests` / `export_pr`
leases, clock ticks, flaky liveness probes, disk-pressure readings, startup sweeps,
periodic sweeps and size-cap LRU evictions.

Each directory is tagged with its owning PID (`<temp>/sace-test-target/<hash>-p<PID>`,
`sace-run-tests-<PID>-<n>`, `sace-exportpr-<PID>-<n>`). The liveness oracle answers
`alive | dead | unknown`; it is sound by construction (`dead` only for a dead, probed PID)
and answers `unknown` whenever the probe fails. A lease is held by its live owner, so a
crash releases it.

Atomicity assumption: the liveness check and the removal of ONE directory are one step
(the sweeper re-checks immediately before each removal); a PID may be reused between the
removals of two different directories.

Proved:
  1. `invLivePidNeverDeleted`: no sweep or size-cap eviction ever deletes a directory whose
     owner is alive or whose liveness is `unknown`, or a directory with an active lease.
  2. `invActiveScratchPreserved`: an in-flight (leased) directory is never removed, whatever
     its age or the disk pressure, except by its own op finishing (`endOp d true`).
  3. `invSizeCapPreservesLive`: size-cap eviction removes only the oldest unleased target
     directory of a dead PID.
  4. `invShutdownOnlyDeletesSelf`: graceful shutdown of `p` removes only `-p<p>` directories.
  5. `invDeadTargetsReclaimable`: every dead-PID target directory is unleased and, when the
     oracle answers, a startup or periodic sweep by any live process reclaims it.
-/

namespace SACE.ScratchGC

inductive Kind where
  | target
  | runTests
  | exportPr
  deriving DecidableEq, Repr

inductive Liveness where
  | alive
  | dead
  | unknown
  deriving DecidableEq, Repr

/-- Static directory facts: owning PID (from the `-p<PID>` tag), kind, and scratch TTL. -/
structure Layout (Pid Dir : Type) where
  owner : Dir → Pid
  kind  : Dir → Kind
  ttl   : Nat

structure State (Pid Dir : Type) where
  alive      : Pid → Bool
  probeFails : Pid → Bool  -- the liveness probe currently fails for this PID
  present    : Dir → Bool
  leased     : Dir → Bool
  age        : Dir → Nat
  pressure   : Bool        -- the disk budget for `sace-test-target` is exceeded

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

@[simp] theorem upd_ne {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β)
    (h : x ≠ a) : upd f a b x = f x := by
  simp [upd, h]

section Defs

variable {Pid Dir : Type}

/-- Sound liveness oracle: `dead` only for a dead PID whose probe succeeded. -/
def oracle (st : State Pid Dir) (p : Pid) : Liveness :=
  if st.probeFails p then .unknown else if st.alive p then .alive else .dead

theorem oracle_dead_sound {st : State Pid Dir} {p : Pid} (h : oracle st p = .dead) :
    st.alive p = false ∧ st.probeFails p = false := by
  unfold oracle at h
  cases ho : st.probeFails p <;> cases ha : st.alive p <;> simp [ho, ha] at h ⊢

/-- Shared predicate of the startup and periodic sweeps. -/
def sweepable (L : Layout Pid Dir) (st : State Pid Dir) (d : Dir) : Prop :=
  st.present d = true ∧ st.leased d = false ∧ oracle st (L.owner d) = .dead ∧
    (L.kind d = .target ∨ L.ttl ≤ st.age d)

/-- Size-cap eviction candidates: unleased `sace-test-target` entries of dead PIDs. -/
def evictable (L : Layout Pid Dir) (st : State Pid Dir) (d : Dir) : Prop :=
  L.kind d = .target ∧ st.present d = true ∧ st.leased d = false ∧
    oracle st (L.owner d) = .dead

/-- Every in-flight op of `p` has finished. -/
def drained (L : Layout Pid Dir) (st : State Pid Dir) (p : Pid) : Prop :=
  ∀ d, L.owner d = p → st.leased d = false

def removeDir [DecidableEq Dir] (st : State Pid Dir) (d : Dir) : State Pid Dir :=
  { st with present := upd st.present d false }

inductive Event (Pid Dir : Type) where
  | spawn (p : Pid)
  | crash (p : Pid)
  | beginOp (d : Dir)
  | endOp (d : Dir) (drop : Bool)
  | tick
  | probe (p : Pid) (b : Bool)
  | measure (b : Bool)
  | startupSweep (actor : Pid) (d : Dir)
  | periodicSweep (actor : Pid) (d : Dir)
  | sizeCapEvict (actor : Pid) (d : Dir)
  | shutdown (p : Pid)

/-- The events that run the scratch / target garbage collector. -/
def IsGcEvent : Event Pid Dir → Prop
  | .startupSweep _ _ => True
  | .periodicSweep _ _ => True
  | .sizeCapEvict _ _ => True
  | _ => False

/-- Labelled transition relation. -/
inductive Step [DecidableEq Pid] [DecidableEq Dir] (L : Layout Pid Dir) :
    State Pid Dir → Event Pid Dir → State Pid Dir → Prop where
  /-- Start a process; a dead PID may be reused (restart). -/
  | spawn (st : State Pid Dir) (p : Pid) (hDead : st.alive p = false) :
      Step L st (.spawn p) { st with alive := upd st.alive p true }
  /-- SIGKILL / panic: no cleanup; the OS releases the process's leases. -/
  | crash (st : State Pid Dir) (p : Pid) (hAlive : st.alive p = true) :
      Step L st (.crash p)
        { st with
          alive  := upd st.alive p false
          leased := fun d => if L.owner d = p then false else st.leased d }
  /-- An in-flight `run_tests` / `export_pr` creates or reuses its dir and leases it. -/
  | beginOp (st : State Pid Dir) (d : Dir) (hOwner : st.alive (L.owner d) = true)
      (hFree : st.leased d = false) :
      Step L st (.beginOp d)
        { st with
          present := upd st.present d true
          leased  := upd st.leased d true
          age     := upd st.age d 0 }
  /-- The op finishes, releases its lease and may drop its own scratch dir. -/
  | endOp (st : State Pid Dir) (d : Dir) (drop : Bool) (hHeld : st.leased d = true) :
      Step L st (.endOp d drop)
        { st with
          leased  := upd st.leased d false
          present := if drop = true ∧ L.kind d ≠ .target then upd st.present d false
                     else st.present }
  /-- Time passes; age is time since last use, so leased dirs age too. -/
  | tick (st : State Pid Dir) :
      Step L st .tick
        { st with age := fun d => if st.present d then st.age d + 1 else st.age d }
  | probe (st : State Pid Dir) (p : Pid) (b : Bool) :
      Step L st (.probe p b) { st with probeFails := upd st.probeFails p b }
  | measure (st : State Pid Dir) (b : Bool) :
      Step L st (.measure b) { st with pressure := b }
  | startupSweep (st : State Pid Dir) (a : Pid) (d : Dir) (hActor : st.alive a = true)
      (hOk : sweepable L st d) :
      Step L st (.startupSweep a d) (removeDir st d)
  | periodicSweep (st : State Pid Dir) (a : Pid) (d : Dir) (hActor : st.alive a = true)
      (hOk : sweepable L st d) :
      Step L st (.periodicSweep a d) (removeDir st d)
  /-- Size-cap LRU eviction: the oldest evictable target goes first. -/
  | sizeCapEvict (st : State Pid Dir) (a : Pid) (d : Dir) (hActor : st.alive a = true)
      (hPressure : st.pressure = true) (hOk : evictable L st d)
      (hLru : ∀ e, evictable L st e → st.age e ≤ st.age d) :
      Step L st (.sizeCapEvict a d) (removeDir st d)
  /-- Graceful shutdown: drain in-flight ops, remove own `-p<self_pid>` dirs, exit. -/
  | shutdown (st : State Pid Dir) (p : Pid) (hAlive : st.alive p = true)
      (hDrained : drained L st p) :
      Step L st (.shutdown p)
        { st with
          alive   := upd st.alive p false
          present := fun d => if L.owner d = p then false else st.present d }

/-- Empty `<temp>`, no processes. -/
def initState : State Pid Dir :=
  { alive := fun _ => false, probeFails := fun _ => false, present := fun _ => false,
    leased := fun _ => false, age := fun _ => 0, pressure := false }

inductive Reachable [DecidableEq Pid] [DecidableEq Dir] (L : Layout Pid Dir) :
    State Pid Dir → Prop where
  | base : Reachable L initState
  | step {s₁ s₂ : State Pid Dir} {e : Event Pid Dir} :
      Reachable L s₁ → Step L s₁ e s₂ → Reachable L s₂

/-- Inductive invariant: a lease always refers to a present dir of a live owner. -/
def Inv (L : Layout Pid Dir) (st : State Pid Dir) : Prop :=
  ∀ d, st.leased d = true → st.present d = true ∧ st.alive (L.owner d) = true

end Defs

section Proofs

variable {Pid Dir : Type} [DecidableEq Pid] [DecidableEq Dir] {L : Layout Pid Dir}

omit [DecidableEq Pid] [DecidableEq Dir] in
theorem inv_init : Inv L (initState (Pid := Pid) (Dir := Dir)) := by
  intro d h
  simp [initState] at h

theorem inv_step {s₁ s₂ : State Pid Dir} {e : Event Pid Dir}
    (hInv : Inv L s₁) (hStep : Step L s₁ e s₂) : Inv L s₂ := by
  intro d hl
  cases hStep with
  | spawn p hDead =>
    obtain ⟨hp, ha⟩ := hInv d hl
    refine ⟨hp, ?_⟩
    by_cases h : L.owner d = p
    · simp [h]
    · simp [h, ha]
  | crash p hAlive =>
    by_cases h : L.owner d = p
    · simp [h] at hl
    · simp [h] at hl
      obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨hp, by simp [h, ha]⟩
  | beginOp d₀ hOwner hFree =>
    by_cases h : d = d₀
    · subst h
      exact ⟨by simp, hOwner⟩
    · simp [h] at hl
      obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨by simp [h, hp], ha⟩
  | endOp d₀ drop hHeld =>
    by_cases h : d = d₀
    · subst h
      simp at hl
    · simp [h] at hl
      obtain ⟨hp, ha⟩ := hInv d hl
      refine ⟨?_, ha⟩
      dsimp only
      split
      · simp [h, hp]
      · exact hp
  | tick => exact hInv d hl
  | probe p b => exact hInv d hl
  | measure b => exact hInv d hl
  | startupSweep a d₀ hActor hOk =>
    by_cases h : d = d₀
    · subst h
      exact absurd hl (by simp [removeDir, hOk.2.1])
    · obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨by simp [removeDir, h, hp], ha⟩
  | periodicSweep a d₀ hActor hOk =>
    by_cases h : d = d₀
    · subst h
      exact absurd hl (by simp [removeDir, hOk.2.1])
    · obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨by simp [removeDir, h, hp], ha⟩
  | sizeCapEvict a d₀ hActor hPressure hOk hLru =>
    by_cases h : d = d₀
    · subst h
      exact absurd hl (by simp [removeDir, hOk.2.2.1])
    · obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨by simp [removeDir, h, hp], ha⟩
  | shutdown p hAlive hDrained =>
    by_cases h : L.owner d = p
    · have hl' : s₁.leased d = true := hl
      rw [hDrained d h] at hl'
      exact absurd hl' (by decide)
    · obtain ⟨hp, ha⟩ := hInv d hl
      exact ⟨by simp [h, hp], by simp [h, ha]⟩

theorem inv_reachable {st : State Pid Dir} (h : Reachable L st) : Inv L st := by
  induction h with
  | base => exact inv_init
  | step _ hStep ih => exact inv_step ih hStep

/-- Theorem 1 (`invLivePidNeverDeleted`): from every state (hence along every execution), a
    sweep (startup or periodic) or a size-cap eviction that removes `d` saw the owner `dead`
    (so neither `alive` nor `unknown`), the owner really was dead, and `d` had no lease. -/
theorem invLivePidNeverDeleted {st st' : State Pid Dir} {e : Event Pid Dir}
    (hStep : Step L st e st') (hGc : IsGcEvent e) {d : Dir}
    (hWas : st.present d = true) (hGone : st'.present d = false) :
    oracle st (L.owner d) = .dead ∧ st.alive (L.owner d) = false ∧ st.leased d = false := by
  cases hStep with
  | startupSweep a d₀ hActor hOk =>
    by_cases h : d = d₀
    · subst h
      exact ⟨hOk.2.2.1, (oracle_dead_sound hOk.2.2.1).1, hOk.2.1⟩
    · simp [removeDir, h, hWas] at hGone
  | periodicSweep a d₀ hActor hOk =>
    by_cases h : d = d₀
    · subst h
      exact ⟨hOk.2.2.1, (oracle_dead_sound hOk.2.2.1).1, hOk.2.1⟩
    · simp [removeDir, h, hWas] at hGone
  | sizeCapEvict a d₀ hActor hPressure hOk hLru =>
    by_cases h : d = d₀
    · subst h
      exact ⟨hOk.2.2.2, (oracle_dead_sound hOk.2.2.2).1, hOk.2.2.1⟩
    · simp [removeDir, h, hWas] at hGone
  | spawn => exact hGc.elim
  | crash => exact hGc.elim
  | beginOp => exact hGc.elim
  | endOp => exact hGc.elim
  | tick => exact hGc.elim
  | probe => exact hGc.elim
  | measure => exact hGc.elim
  | shutdown => exact hGc.elim

/-- Theorem 2 (`invActiveScratchPreserved`): an in-flight (leased) directory is still present
    after every step, regardless of its age or the disk pressure, unless the step is its own
    op finishing and dropping it. -/
theorem invActiveScratchPreserved {st st' : State Pid Dir} {e : Event Pid Dir}
    (hReach : Reachable L st) (hStep : Step L st e st') {d : Dir}
    (hLeased : st.leased d = true) :
    st'.present d = true ∨ e = .endOp d true := by
  have hp : st.present d = true := (inv_reachable hReach d hLeased).1
  cases hStep with
  | spawn => exact Or.inl hp
  | crash => exact Or.inl hp
  | beginOp d₀ =>
    left
    by_cases h : d = d₀
    · subst h; simp
    · simp [h, hp]
  | endOp d₀ drop hHeld =>
    by_cases h : d = d₀
    · subst h
      cases drop
      · left; simp [hp]
      · right; rfl
    · left
      dsimp only
      split
      · simp [h, hp]
      · exact hp
  | tick => exact Or.inl hp
  | probe => exact Or.inl hp
  | measure => exact Or.inl hp
  | startupSweep a d₀ hActor hOk =>
    have h : d ≠ d₀ := fun h => by subst h; simp [hOk.2.1] at hLeased
    exact Or.inl (by simp [removeDir, h, hp])
  | periodicSweep a d₀ hActor hOk =>
    have h : d ≠ d₀ := fun h => by subst h; simp [hOk.2.1] at hLeased
    exact Or.inl (by simp [removeDir, h, hp])
  | sizeCapEvict a d₀ hActor hPressure hOk hLru =>
    have h : d ≠ d₀ := fun h => by subst h; simp [hOk.2.2.1] at hLeased
    exact Or.inl (by simp [removeDir, h, hp])
  | shutdown p hAlive hDrained =>
    have h : L.owner d ≠ p := fun h => by simp [hDrained d h] at hLeased
    exact Or.inl (by simp [h, hp])

/-- Every reachable lease refers to a present directory of a live owner. -/
theorem leased_present_and_owner_alive {st : State Pid Dir} (hReach : Reachable L st)
    {d : Dir} (hLeased : st.leased d = true) :
    st.present d = true ∧ st.alive (L.owner d) = true :=
  inv_reachable hReach d hLeased

/-- Theorem 3 (`invSizeCapPreservesLive`): from every state, size-cap eviction removes
    exactly one directory: an unleased target of a PID seen and truly `dead`, and the oldest
    such candidate. -/
theorem invSizeCapPreservesLive {st st' : State Pid Dir} {a : Pid} {d₀ : Dir}
    (hStep : Step L st (.sizeCapEvict a d₀) st') {d : Dir}
    (hWas : st.present d = true) (hGone : st'.present d = false) :
    d = d₀ ∧ L.kind d = .target ∧ oracle st (L.owner d) = .dead ∧
      st.alive (L.owner d) = false ∧ st.leased d = false ∧
      (∀ e, evictable L st e → st.age e ≤ st.age d) := by
  cases hStep with
  | sizeCapEvict _ _ hActor hPressure hOk hLru =>
    by_cases h : d = d₀
    · subst h
      exact ⟨rfl, hOk.1, hOk.2.2.2, (oracle_dead_sound hOk.2.2.2).1, hOk.2.2.1, hLru⟩
    · simp [removeDir, h, hWas] at hGone

/-- Theorem 4 (`invShutdownOnlyDeletesSelf`): from every state, graceful shutdown of `p`
    removes only directories tagged `-p<p>`, none of them leased. -/
theorem invShutdownOnlyDeletesSelf {st st' : State Pid Dir} {p : Pid}
    (hStep : Step L st (.shutdown p) st') {d : Dir}
    (hWas : st.present d = true) (hGone : st'.present d = false) :
    L.owner d = p ∧ st.leased d = false := by
  cases hStep with
  | shutdown _ hAlive hDrained =>
    by_cases h : L.owner d = p
    · exact ⟨h, hDrained d h⟩
    · simp [h, hWas] at hGone

/-- Theorem 5 (`invDeadTargetsReclaimable`): in every reachable state, a present target
    directory of a dead PID is unleased, and whenever the oracle answers for that PID, a
    startup or periodic sweep by any live process `a` reclaims it. -/
theorem invDeadTargetsReclaimable {st : State Pid Dir} (hReach : Reachable L st) {d : Dir}
    {a : Pid} (hKind : L.kind d = .target) (hPresent : st.present d = true)
    (hDead : st.alive (L.owner d) = false) (hProbe : st.probeFails (L.owner d) = false)
    (hActor : st.alive a = true) :
    st.leased d = false ∧
      (∃ st', Step L st (.startupSweep a d) st' ∧ st'.present d = false) ∧
      (∃ st', Step L st (.periodicSweep a d) st' ∧ st'.present d = false) := by
  have hFree : st.leased d = false := by
    cases hl : st.leased d
    · rfl
    · have := (inv_reachable hReach d hl).2
      rw [hDead] at this
      exact absurd this (by decide)
  have hSeen : oracle st (L.owner d) = .dead := by
    simp [oracle, hProbe, hDead]
  have hOk : sweepable L st d := ⟨hPresent, hFree, hSeen, Or.inl hKind⟩
  exact ⟨hFree,
    ⟨removeDir st d, Step.startupSweep st a d hActor hOk, by simp [removeDir]⟩,
    ⟨removeDir st d, Step.periodicSweep st a d hActor hOk, by simp [removeDir]⟩⟩

end Proofs

end SACE.ScratchGC
