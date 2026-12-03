/-
Issue #216. A bounded implementation uses a finite set of slot indices. The
proof needs no bound on slots, run IDs, paths, bytes, or trace length.
The model treats repo and slot paths as disjoint namespaces. A worker can
mutate its own slot while it is running, and release follows worker exit.
-/

namespace SACE.WarmSandboxPool

abbrev Files (Path Bytes : Type) := Path → Option Bytes
abbrev Delta (Path Bytes : Type) := Path → Option (Option Bytes)

inductive RunKind where
  | cargo
  | namedSuite
  | nonCargo

structure Request (Path Bytes : Type) where
  kind : RunKind
  snapshot : Files Path Bytes
  delta : Delta Path Bytes

/-- No delta entry preserves the snapshot. A present entry may delete a file. -/
def Request.projected (request : Request Path Bytes) : Files Path Bytes :=
  fun path => (request.delta path).getD (request.snapshot path)

/-- A delta reset can retain bytes only when both the manifest and the actual
    file agree with the new projection. Absence is compared like any value. -/
def resetFiles [DecidableEq Bytes] (actual manifest desired : Files Path Bytes) :
    Files Path Bytes :=
  fun path =>
    if actual path = manifest path ∧ manifest path = desired path then
      actual path
    else
      desired path

theorem reset_files_exact [DecidableEq Bytes] (actual manifest desired : Files Path Bytes) :
    resetFiles actual manifest desired = desired := by
  funext path
  simp only [resetFiles]
  split
  next h => exact h.1.trans h.2
  next => rfl

inductive Phase (Run : Type) where
  | cold
  | dirty
  | preparing (run : Run)
  | started (run : Run)
  | running (run : Run)

def Phase.owner : Phase Run → Option Run
  | .cold | .dirty => none
  | .preparing run | .started run | .running run => some run

inductive Interruption where
  | panic
  | abort
  | drop

inductive Event (Run : Type) where
  | checkout (run : Run)
  | start (run : Run)
  | mutate (run : Run)
  | finish (run : Run)
  | interrupt (run : Run) (why : Interruption)

structure SlotState (Run Path Bytes : Type) where
  phase : Phase Run
  manifest : Files Path Bytes
  files : Files Path Bytes

def emptySlot : SlotState Run Path Bytes where
  phase := .cold
  manifest := fun _ => none
  files := fun _ => none

/-- Checkout owns one free slot. Start reconciles the manifest and filesystem.
    The started state records the contents at entry to the test process. -/
inductive SlotStep [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) :
    Event Run → SlotState Run Path Bytes → SlotState Run Path Bytes → Prop where
  | checkout (free : before.phase.owner = none) :
      SlotStep requests (.checkout run) before { before with phase := .preparing run }
  | start (held : before.phase = .preparing run) :
      SlotStep requests (.start run) before {
        phase := .started run
        manifest := (requests run).projected
        files := resetFiles before.files before.manifest (requests run).projected }
  | mutate (running : before.phase = .started run ∨ before.phase = .running run)
      (path : Path) (bytes : Option Bytes) :
      SlotStep requests (.mutate run) before {
        before with
        phase := .running run
        files := fun candidate => if candidate = path then bytes else before.files candidate }
  | finish (running : before.phase = .started run ∨ before.phase = .running run) :
      SlotStep requests (.finish run) before { before with phase := .dirty }
  | interrupt (held : before.phase.owner = some run) :
      SlotStep requests (.interrupt run why) before { before with phase := .dirty }

structure Pool (Slot Run Path Bytes : Type) where
  repoRoot : Files Path Bytes
  slots : Slot → SlotState Run Path Bytes

def initial (repoRoot : Files Path Bytes) : Pool Slot Run Path Bytes where
  repoRoot := repoRoot
  slots := fun _ => emptySlot

def putSlot [DecidableEq Slot] (pool : Pool Slot Run Path Bytes) (index : Slot)
    (slot : SlotState Run Path Bytes) : Pool Slot Run Path Bytes :=
  { pool with slots := fun candidate => if candidate = index then slot else pool.slots candidate }

inductive Step [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) :
    Slot → Event Run → Pool Slot Run Path Bytes → Pool Slot Run Path Bytes → Prop where
  | inSlot (change : SlotStep requests event (before.slots index) next) :
      Step requests index event before (putSlot before index next)

inductive Reachable [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) (repoRoot : Files Path Bytes) :
    Pool Slot Run Path Bytes → Prop where
  | initial : Reachable requests repoRoot (initial repoRoot)
  | step (past : Reachable requests repoRoot before)
      (change : Step requests index event before after) :
      Reachable requests repoRoot after

def Holds (pool : Pool Slot Run Path Bytes) (index : Slot) (run : Run) : Prop :=
  (pool.slots index).phase.owner = some run

theorem invSlotMutualExclusion {pool : Pool Slot Run Path Bytes} {index : Slot}
    {first second : Run} (firstHolds : Holds pool index first) (secondHolds : Holds pool index second) :
    first = second :=
  Option.some.inj (firstHolds.symm.trans secondHolds)

theorem step_preserves_other_slot [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {before after : Pool Slot Run Path Bytes}
    {index other : Slot} {event : Event Run}
    (change : Step requests index event before after) (different : other ≠ index) :
    after.slots other = before.slots other := by
  cases change
  simp [putSlot, different]

def CleanAtStart (requests : Run → Request Path Bytes) (slot : SlotState Run Path Bytes) : Prop :=
  ∀ run, slot.phase = .started run →
    slot.manifest = (requests run).projected ∧ slot.files = (requests run).projected

theorem slot_step_clean_at_start [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {before after : SlotState Run Path Bytes} {event : Event Run}
    (change : SlotStep requests event before after) : CleanAtStart requests after := by
  cases change <;> simp [CleanAtStart, reset_files_exact]

theorem invCleanResetBeforeRun [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests repoRoot pool) :
    ∀ index, CleanAtStart requests (pool.slots index) := by
  induction reachable with
  | initial => simp [initial, emptySlot, CleanAtStart]
  | @step before index event after past change clean =>
      intro candidate
      by_cases same : candidate = index
      · subst candidate
        cases change with
        | inSlot localChange =>
            simpa [putSlot] using slot_step_clean_at_start localChange
      · rw [step_preserves_other_slot change same]
        exact clean candidate

theorem invRepoRootUntouched [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests repoRoot pool) :
    pool.repoRoot = repoRoot := by
  induction reachable with
  | initial => rfl
  | step _ change unchanged =>
      cases change
      exact unchanged

/-- All three handled interruptions atomically make the slot available, dirty,
    and unowned. The old contents survive release and are reset on next start. -/
theorem invNoSlotLeakOnAbort [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {before after : Pool Slot Run Path Bytes}
    {index : Slot} {run : Run} {why : Interruption}
    (change : Step requests index (.interrupt run why) before after) :
    Holds before index run ∧
    (after.slots index).phase = .dirty ∧
    (after.slots index).phase.owner = none ∧
    (after.slots index).files = (before.slots index).files := by
  cases change with
  | inSlot localChange =>
      cases localChange with
      | interrupt held => simpa [Holds, putSlot, Phase.owner] using held

/-- An interruption can release every held lease, including one still preparing. -/
theorem interrupt_enabled_for_held_slot [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) {pool : Pool Slot Run Path Bytes}
    {index : Slot} {run : Run} (held : Holds pool index run) (why : Interruption) :
    ∃ after, Step requests index (.interrupt run why) pool after :=
  ⟨_, Step.inSlot (SlotStep.interrupt held)⟩

end SACE.WarmSandboxPool
