/-
Issues #216 and #211. A bounded implementation uses a finite set of slot indices.
The proof needs no bound on slot ids, run IDs, paths, bytes, or trace length.
The model treats repo and slot paths as disjoint namespaces. A worker can
mutate its own slot while it is running, and release follows worker exit.

Slots are allocated on demand (#211): a `cold` slot id holds no warm state.
Checking out a cold id is an in-flight creation that must fit under `cap`
together with every already-allocated slot, atomically with taking the lease;
idle eviction closes a `dirty` (allocated, unleased) slot and frees its room;
a later checkout reopens it as a new creation. `allocated` is the ghost list of
allocated ids, tied to the slot phases by `AllocInv`, so `invSlotCapRespected`
bounds the number of genuinely non-cold slots rather than a fixed list length.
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
  | evict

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
  /-- Ghost: ids of allocated slots (opened or in-flight creations). -/
  allocated : List Slot

def initial (repoRoot : Files Path Bytes) : Pool Slot Run Path Bytes where
  repoRoot := repoRoot
  slots := fun _ => emptySlot
  allocated := []

def putSlot [DecidableEq Slot] (pool : Pool Slot Run Path Bytes) (index : Slot)
    (slot : SlotState Run Path Bytes) : Pool Slot Run Path Bytes :=
  { pool with slots := fun candidate => if candidate = index then slot else pool.slots candidate }

/-- Pool transitions under slot cap `cap`. -/
inductive Step [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) (cap : Nat) :
    Slot → Event Run → Pool Slot Run Path Bytes → Pool Slot Run Path Bytes → Prop where
  /-- Any slot event on an allocated slot (reuse of a dirty slot, start, mutate, release). -/
  | inSlot (warm : (before.slots index).phase ≠ .cold)
      (change : SlotStep requests event (before.slots index) next) :
      Step requests cap index event before (putSlot before index next)
  /-- Checkout of a cold id: an in-flight creation that needs room under `cap`. -/
  | create (cold : (before.slots index).phase = .cold) (room : before.allocated.length < cap) :
      Step requests cap index (.checkout run) before
        { putSlot before index { before.slots index with phase := .preparing run } with
          allocated := index :: before.allocated }
  /-- Idle eviction closes an allocated slot nobody holds and drops its warm state. -/
  | evict (idle : (before.slots index).phase = .dirty) :
      Step requests cap index .evict before
        { putSlot before index emptySlot with allocated := before.allocated.erase index }

inductive Reachable [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) (cap : Nat) (repoRoot : Files Path Bytes) :
    Pool Slot Run Path Bytes → Prop where
  | initial : Reachable requests cap repoRoot (initial repoRoot)
  | step (past : Reachable requests cap repoRoot before)
      (change : Step requests cap index event before after) :
      Reachable requests cap repoRoot after

def Holds (pool : Pool Slot Run Path Bytes) (index : Slot) (run : Run) : Prop :=
  (pool.slots index).phase.owner = some run

theorem invSlotMutualExclusion {pool : Pool Slot Run Path Bytes} {index : Slot}
    {first second : Run} (firstHolds : Holds pool index first) (secondHolds : Holds pool index second) :
    first = second :=
  Option.some.inj (firstHolds.symm.trans secondHolds)

theorem step_preserves_other_slot [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {before after : Pool Slot Run Path Bytes}
    {index other : Slot} {event : Event Run}
    (change : Step requests cap index event before after) (different : other ≠ index) :
    after.slots other = before.slots other := by
  cases change <;> simp [putSlot, different]

def CleanAtStart (requests : Run → Request Path Bytes) (slot : SlotState Run Path Bytes) : Prop :=
  ∀ run, slot.phase = .started run →
    slot.manifest = (requests run).projected ∧ slot.files = (requests run).projected

theorem slot_step_clean_at_start [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {before after : SlotState Run Path Bytes} {event : Event Run}
    (change : SlotStep requests event before after) : CleanAtStart requests after := by
  cases change <;> simp [CleanAtStart, reset_files_exact]

theorem invCleanResetBeforeRun [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests cap repoRoot pool) :
    ∀ index, CleanAtStart requests (pool.slots index) := by
  induction reachable with
  | initial => simp [initial, emptySlot, CleanAtStart]
  | @step before index event after past change clean =>
      intro candidate
      by_cases same : candidate = index
      · subst candidate
        cases change with
        | inSlot _ localChange =>
            simpa [putSlot] using slot_step_clean_at_start localChange
        | create _ _ => simp [putSlot, CleanAtStart]
        | evict _ => simp [putSlot, CleanAtStart, emptySlot]
      · rw [step_preserves_other_slot change same]
        exact clean candidate

theorem invRepoRootUntouched [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests cap repoRoot pool) :
    pool.repoRoot = repoRoot := by
  induction reachable with
  | initial => rfl
  | step _ change unchanged =>
      cases change <;> exact unchanged

/-- All three handled interruptions atomically make the slot available, dirty,
    and unowned. The old contents survive release and are reset on next start. -/
theorem invNoSlotLeakOnAbort [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {before after : Pool Slot Run Path Bytes}
    {index : Slot} {run : Run} {why : Interruption}
    (change : Step requests cap index (.interrupt run why) before after) :
    Holds before index run ∧
    (after.slots index).phase = .dirty ∧
    (after.slots index).phase.owner = none ∧
    (after.slots index).files = (before.slots index).files := by
  cases change with
  | inSlot _ localChange =>
      cases localChange with
      | interrupt held => simpa [Holds, putSlot, Phase.owner] using held

theorem held_not_cold {slot : SlotState Run Path Bytes} {run : Run}
    (held : slot.phase.owner = some run) : slot.phase ≠ .cold := by
  intro cold
  rw [cold] at held
  simp [Phase.owner] at held

/-- An interruption can release every held lease, including one still preparing. -/
theorem interrupt_enabled_for_held_slot [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    (requests : Run → Request Path Bytes) (cap : Nat) {pool : Pool Slot Run Path Bytes}
    {index : Slot} {run : Run} (held : Holds pool index run) (why : Interruption) :
    ∃ after, Step requests cap index (.interrupt run why) pool after :=
  ⟨_, Step.inSlot (held_not_cold held) (SlotStep.interrupt held)⟩

-- ── Dynamic allocation, slot cap and eviction (#211) ─────────────────────────

/-- The ghost `allocated` list is duplicate-free, names exactly the non-cold slots,
    and never exceeds the cap. -/
def AllocInv [DecidableEq Slot] (cap : Nat) (pool : Pool Slot Run Path Bytes) : Prop :=
  pool.allocated.Nodup ∧
  (∀ index, (pool.slots index).phase ≠ .cold ↔ index ∈ pool.allocated) ∧
  pool.allocated.length ≤ cap

theorem slot_step_not_cold [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {before after : SlotState Run Path Bytes} {event : Event Run}
    (change : SlotStep requests event before after) : after.phase ≠ .cold := by
  cases change <;> simp

theorem allocInv_initial [DecidableEq Slot] (cap : Nat) (repoRoot : Files Path Bytes) :
    AllocInv cap (initial (Slot := Slot) (Run := Run) repoRoot) := by
  refine ⟨List.nodup_nil, ?_, Nat.zero_le _⟩
  intro index
  simp [initial, emptySlot]

theorem allocInv_step [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {before after : Pool Slot Run Path Bytes}
    {index : Slot} {event : Event Run}
    (inv : AllocInv cap before) (change : Step requests cap index event before after) :
    AllocInv cap after := by
  rcases inv with ⟨nodup, members, bound⟩
  cases change with
  | inSlot warm localChange =>
      refine ⟨nodup, ?_, bound⟩
      intro candidate
      by_cases same : candidate = index
      · subst candidate
        simp only [putSlot, ↓reduceIte]
        exact ⟨fun _ => (members _).1 warm, fun _ => slot_step_not_cold localChange⟩
      · simp only [putSlot, same, ↓reduceIte]
        exact members candidate
  | create cold room =>
      have fresh : index ∉ before.allocated := fun mem => (members index).2 mem cold
      refine ⟨List.nodup_cons.2 ⟨fresh, nodup⟩, ?_, ?_⟩
      · intro candidate
        by_cases same : candidate = index
        · subst candidate
          simp [putSlot]
        · simp only [putSlot, same, ↓reduceIte, List.mem_cons, false_or]
          exact members candidate
      · simp only [List.length_cons]
        omega
  | evict idle =>
      have mem : index ∈ before.allocated := (members index).1 (by rw [idle]; simp)
      refine ⟨nodup.erase index, ?_, ?_⟩
      · intro candidate
        rw [nodup.mem_erase_iff]
        by_cases same : candidate = index
        · subst candidate
          simp [putSlot, emptySlot]
        · simp only [putSlot, same, ↓reduceIte]
          exact ⟨fun live => ⟨same, (members candidate).1 live⟩,
            fun ⟨_, inList⟩ => (members candidate).2 inList⟩
      · rw [List.length_erase_of_mem mem]
        omega

theorem allocInv_reachable [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests cap repoRoot pool) :
    AllocInv cap pool := by
  induction reachable with
  | initial => exact allocInv_initial cap repoRoot
  | step _ change inv => exact allocInv_step inv change

/-- A duplicate-free list contained in a duplicate-free list is no longer than it. -/
theorem nodup_length_le_of_subset [DecidableEq α] :
    ∀ {small big : List α}, small.Nodup → big.Nodup → (∀ x ∈ small, x ∈ big) →
      small.length ≤ big.length
  | [], _, _, _, _ => Nat.zero_le _
  | x :: rest, big, smallNodup, bigNodup, sub => by
      rcases List.nodup_cons.1 smallNodup with ⟨fresh, restNodup⟩
      have xMem : x ∈ big := sub x (List.mem_cons_self ..)
      have restSub : ∀ y ∈ rest, y ∈ big.erase x := by
        intro y yMem
        rw [bigNodup.mem_erase_iff]
        exact ⟨fun eq => fresh (eq ▸ yMem), sub y (List.mem_cons_of_mem _ yMem)⟩
      have ih := nodup_length_le_of_subset restNodup (bigNodup.erase x) restSub
      rw [List.length_erase_of_mem xMem] at ih
      have pos : 0 < big.length := List.length_pos_of_mem xMem
      simp only [List.length_cons]
      omega

/-- **`SlotCapRespected`** (non-tautological): in every reachable pool, ANY set of
    distinct slot ids that are all allocated (opened, leased, or in-flight creations)
    has at most `cap` members — for any number of slot ids, runs and steps. -/
theorem invSlotCapRespected [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests cap repoRoot pool)
    (live : List Slot) (distinct : live.Nodup)
    (allLive : ∀ index ∈ live, (pool.slots index).phase ≠ .cold) :
    live.length ≤ cap := by
  rcases allocInv_reachable reachable with ⟨nodup, members, bound⟩
  exact Nat.le_trans
    (nodup_length_le_of_subset distinct nodup (fun index mem => (members index).1 (allLive index mem)))
    bound

/-- Every held lease (preparing, started, running) is on an allocated slot. -/
theorem held_slot_allocated [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {repoRoot : Files Path Bytes}
    {pool : Pool Slot Run Path Bytes} (reachable : Reachable requests cap repoRoot pool)
    {index : Slot} {run : Run} (held : Holds pool index run) :
    index ∈ pool.allocated :=
  ((allocInv_reachable reachable).2.1 index).1 (held_not_cold held)

/-- **`NoEvictInFlight`**: eviction only ever closes a slot nobody holds, and every
    lease held before an eviction (on any slot) is still held, on unchanged state,
    afterwards. -/
theorem invNoEvictInFlight [DecidableEq Slot] [DecidableEq Path] [DecidableEq Bytes]
    {requests : Run → Request Path Bytes} {cap : Nat} {before after : Pool Slot Run Path Bytes}
    {index : Slot} (change : Step requests cap index .evict before after) :
    (∀ run, ¬ Holds before index run) ∧
    (∀ other run, Holds before other run → after.slots other = before.slots other) := by
  cases change with
  | inSlot _ localChange => cases localChange
  | evict idle =>
      refine ⟨fun run held => ?_, fun other run held => ?_⟩
      · simp [Holds, idle, Phase.owner] at held
      · have different : other ≠ index := by
          intro same
          subst same
          simp [Holds, idle, Phase.owner] at held
        simp [putSlot, different]

end SACE.WarmSandboxPool
