/-!
# Adapter residency and single-flight repository open (issue #173)

Each repository has a fixed set of stdio supervisors per language. Lightweight worker
routes reuse the guard supervisor, so only the guard and fast slots can have children.
A supervisor's mutex covers spawn, the RPC, and retirement. The slot phases below
describe ownership of the child and mutex, independently of the health display.

The repository registry uses a different single-flight mechanism. Each attempt has a
durable outcome shared through its pending cell. Success, error and unwind all publish
that outcome. A later attempt uses a fresh cell, so it cannot hide an earlier result.
-/

namespace SACE.AdapterResidency

inductive Phase where
  | sleeping | starting | warm | reaping
  deriving DecidableEq

structure Slot where
  phase : Phase
  borrowed : Bool
  hasPid : Bool
  idle : Nat

def sleeping : Slot := ⟨.sleeping, false, false, 0⟩
def starting : Slot := ⟨.starting, false, false, 0⟩
def warm : Slot := ⟨.warm, false, true, 0⟩
def reaping : Slot := ⟨.reaping, false, true, 0⟩

/-- Spawning includes bounded supervisor retries. Idle reap uses try_lock, while
    crash retirement aborts the in-flight RPC before removing its pipe. -/
inductive SlotStep (ttl : Nat) : Slot → Slot → Prop where
  | start : SlotStep ttl sleeping starting
  | spawned : SlotStep ttl starting warm
  | spawnFailed : SlotStep ttl starting sleeping
  | checkout (age) : SlotStep ttl ⟨.warm, false, true, age⟩ ⟨.warm, true, true, age⟩
  | release (age) : SlotStep ttl ⟨.warm, true, true, age⟩ warm
  | tick (age) : SlotStep ttl ⟨.warm, false, true, age⟩ ⟨.warm, false, true, age + 1⟩
  | reap (age) : 0 < ttl → ttl ≤ age → SlotStep ttl ⟨.warm, false, true, age⟩ reaping
  | crash (age) : SlotStep ttl ⟨.warm, true, true, age⟩ reaping
  | collected : SlotStep ttl reaping sleeping

def SafeBorrow (slot : Slot) : Prop :=
  slot.borrowed = true → slot.phase = .warm ∧ slot.hasPid = true

/-- A PID is owned by exactly one slot until its cleanup completes. -/
def OwnsPid (slot : Slot) : Prop :=
  slot.hasPid = true ↔ slot.phase = .warm ∨ slot.phase = .reaping

private theorem slot_step_safe {ttl : Nat} {before after : Slot}
    (step : SlotStep ttl before after) : SafeBorrow after ∧ OwnsPid after := by
  cases step <;> simp [SafeBorrow, OwnsPid, sleeping, starting, warm, reaping]

abbrev Pool := Nat → List Slot

def initialPool (cap : Nat → Nat) : Pool :=
  fun language => List.replicate (cap language) sleeping

def live (slot : Slot) : Bool :=
  decide (slot.phase = .starting ∨ slot.phase = .warm)

/-- A router transition changes one allocated slot of one language. Multiple routes
    to the same supervisor use the same index. -/
inductive PoolStep (ttl : Nat) : Pool → Pool → Prop where
  | atSlot (pool : Pool) (language : Nat) (earlier later : List Slot) (before after : Slot) :
      pool language = earlier ++ before :: later →
      SlotStep ttl before after →
      PoolStep ttl pool
        (fun l => if l = language then earlier ++ after :: later else pool l)

inductive PoolReachable (cap : Nat → Nat) (ttl : Nat) : Pool → Prop where
  | initial : PoolReachable cap ttl (initialPool cap)
  | next {pool nextPool} : PoolReachable cap ttl pool → PoolStep ttl pool nextPool →
      PoolReachable cap ttl nextPool

private theorem pool_invariant {cap : Nat → Nat} {ttl : Nat} {pool : Pool}
    (reach : PoolReachable cap ttl pool) :
    ∀ l, (pool l).length = cap l ∧ ∀ slot ∈ pool l, SafeBorrow slot ∧ OwnsPid slot := by
  induction reach with
  | initial =>
    intro l
    constructor
    · simp [initialPool]
    · intro slot member
      have eq := (List.mem_replicate.mp member).2
      subst slot
      simp [SafeBorrow, OwnsPid, sleeping]
  | next _ change ih =>
    cases change with
    | atSlot language earlier later before after layout step =>
      intro l
      by_cases same : l = language
      · subst l
        have old := ih language
        rw [layout] at old
        constructor
        · simpa using old.1
        · intro slot member
          have placed : slot ∈ earlier ++ after :: later := by simpa using member
          rcases List.mem_append.mp placed with member | member
          · exact old.2 slot (List.mem_append_left _ member)
          · rcases List.mem_cons.mp member with eq | member
            · subst slot
              exact slot_step_safe step
            · exact old.2 slot (List.mem_append_right _ (List.mem_cons_of_mem _ member))
      · simpa [same] using ih l

theorem slot_cap_invariant {cap : Nat → Nat} {ttl : Nat} {pool : Pool}
    (reach : PoolReachable cap ttl pool) (language : Nat) :
    ((pool language).filter live).length ≤ cap language := by
  rw [← (pool_invariant reach language).1]
  exact List.length_filter_le _ _

theorem no_use_after_reap {cap : Nat → Nat} {ttl : Nat} {pool : Pool}
    (reach : PoolReachable cap ttl pool) (language : Nat) {slot : Slot}
    (member : slot ∈ pool language) : SafeBorrow slot :=
  ((pool_invariant reach language).2 slot member).1

theorem no_zombie_leak {cap : Nat → Nat} {ttl : Nat} {pool : Pool}
    (reach : PoolReachable cap ttl pool) (language : Nat) {slot : Slot}
    (member : slot ∈ pool language) : OwnsPid slot :=
  ((pool_invariant reach language).2 slot member).2

/-- Cleanup is enabled after either retirement path. Only collection leaves Reaping.
    Eventual cleanup assumes the retiring thread and OS wait make progress. -/
theorem collection_returns_to_sleep {ttl : Nat} {after : Slot}
    (step : SlotStep ttl reaping after) : after = sleeping ∧ after.hasPid = false := by
  cases step
  exact ⟨rfl, rfl⟩

/-- Other slots may take arbitrarily many steps while cleanup is pending. Once
    this slot next takes a local step, its PID has been collected. -/
theorem fair_collection {ttl : Nat} (run : Nat → Slot)
    (initial : run 0 = reaping)
    (advance : ∀ n, run (n + 1) = run n ∨ SlotStep ttl (run n) (run (n + 1)))
    (scheduled : ∃ n, SlotStep ttl (run n) (run (n + 1))) :
    ∃ n, run n = sleeping ∧ (run n).hasPid = false := by
  have untilCollected : ∀ n, run n = reaping ∨
      ∃ m, run m = sleeping ∧ (run m).hasPid = false := by
    intro n
    induction n with
    | zero => exact Or.inl initial
    | succ n ih =>
      rcases ih with pending | collected
      · rcases advance n with unchanged | step
        · exact Or.inl (unchanged.trans pending)
        · rw [pending] at step
          exact Or.inr ⟨n + 1, collection_returns_to_sleep step⟩
      · exact Or.inr collected
  obtain ⟨n, step⟩ := scheduled
  rcases untilCollected n with pending | collected
  · rw [pending] at step
    exact ⟨n + 1, collection_returns_to_sleep step⟩
  · exact collected

inductive Outcome where
  | opened | failed

inductive Flight where
  | opening (followers : Nat)
  | published (outcome : Outcome) (followers : Nat)

inductive FlightStep : Flight → Flight → Prop where
  | join (n) : FlightStep (.opening n) (.opening (n + 1))
  | publish (n) (outcome) : FlightStep (.opening n) (.published outcome n)

def Flight.waiting : Flight → Nat
  | .opening n => n
  | .published _ _ => 0

def Flight.result : Flight → Option Outcome
  | .opening _ => none
  | .published outcome _ => some outcome

/-- Once the opener completes or unwinds, every follower sees the same terminal
    result. This applies after arbitrarily many joins and interleaved slot steps. -/
theorem single_flight_waiters_release {n : Nat} {next : Flight}
    (step : FlightStep (.opening n) next) (published : next.result ≠ none) :
    next.waiting = 0 ∧ ∃ outcome, next = .published outcome n := by
  cases step with
  | join => exact False.elim (published rfl)
  | publish _ outcome => exact ⟨rfl, outcome, rfl⟩

/-- A follower can observe the same result after any number of unrelated steps,
    including an open that uses a different pending cell. -/
theorem published_outcome_stable (run : Nat → Flight) (n : Nat) (outcome : Outcome)
    {followers : Nat} (advance : ∀ i, run (i + 1) = run i ∨ FlightStep (run i) (run (i + 1)))
    (published : run n = .published outcome followers) (delay : Nat) :
    run (n + delay) = .published outcome followers := by
  induction delay with
  | zero => exact published
  | succ delay ih =>
    rcases advance (n + delay) with unchanged | step
    · exact unchanged.trans ih
    · rw [ih] at step
      cases step

end SACE.AdapterResidency
