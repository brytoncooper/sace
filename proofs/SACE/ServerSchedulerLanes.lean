/-!
# SACE Proof: 3-Lane Server Scheduler, Weighted RAM Admission & Per-Slot Worker Isolation

Unbounded Lean 4 counterpart of `models/server_scheduler_lanes.qnt` (issues #98 and #101). It
holds for ANY job-id type `J`, ANY number of isolated `Compile` worker slots `cfg.slots` (the
Quint `N_SLOTS`), ANY `MemoryBudget` capacity `cfg.budget : Nat` (the Quint `MAX_MEM_BUDGET`),
ANY positive per-job weights, and ANY unbounded interleaving of the scheduler transitions:

* `admitFast` / `finishFast`: the `FastAst` lane (in-process AST reads, `stage_batch`). Weight 0,
  its own lane: it has NO precondition and touches neither the budget nor the worker slots.
* `admitCompile j w s`: `validate_scoped`. Atomically reserves weight `w` from the budget AND the
  exclusive worker slot `s` (own scratch dir + `.sace.lock` + overlay), only if both are free.
* `admitTest j w`: `run_tests`. Reserves weight `w` from the budget (no worker slot).
* `reject429`: `429 Retry-After`, immediately, for a heavy lane only, when the budget cannot cover
  the weight or (for `Compile`) every slot is busy. Nothing is reserved or queued.
* `release x how`: the ONE RAII drop-guard path shared by `finish`, `timeout`, `cancel` and
  `panic`. It hands back exactly the job's weight and its worker slot.

Proven for every reachable state (`Reachable cfg`):
1. `scheduler_mem_bounded` — `sumWeights active ≤ budget` and `memUsed = sumWeights active`
   (never over budget, exact accounting, no drift).
2. `scheduler_no_permit_leak` — with no active heavy job, `memUsed = 0` and every slot is free;
   `scheduler_drain` — from any reachable state, ending every active job (each by finish /
   timeout / cancel / panic, chosen arbitrarily) reaches exactly such a state.
3. `scheduler_slot_isolation` — two distinct active `Compile` jobs never share a worker slot, and
   every held slot belongs to exactly the `Compile` job recorded on it.
4. `scheduler_fast_lane_nonblocking` — from ANY reachable state (in particular with
   `memUsed = budget` and every slot busy) a `FastAst` job is admitted at once, leaving
   `memUsed`, the slot table and the heavy jobs unchanged; the fast lane is never refused.
5. Non-vacuity: a concrete trace (`w1` … `w12`) reaching full saturation, concurrent `FastAst`
   admission, `429` refusals on both heavy lanes, slot reuse, and a full drain back to
   `memUsed = 0` through all four exit kinds.
-/

namespace SACE.ServerSchedulerLanes

/-- The three scheduler lanes. -/
inductive Lane where
  | fastAst
  | compile
  | test
  deriving DecidableEq

/-- How a heavy job ends; all four run the same drop guard (`release`). -/
inductive Exit where
  | finish
  | timeout
  | cancel
  | panic
  deriving DecidableEq

/-- Server configuration: `MemoryBudget` capacity and number of isolated `Compile` slots. -/
structure Config where
  budget : Nat
  slots : Nat

/-- An active heavy job: id, lane, reserved weight, and worker slot (held by `Compile` only). -/
structure Job (J : Type) where
  id : J
  lane : Lane
  weight : Nat
  slot : Nat
  deriving DecidableEq

structure State (J : Type) where
  /-- Active heavy (`Compile` / `Test`) jobs. -/
  active : List (Job J)
  /-- `MemoryBudget` units currently reserved. -/
  memUsed : Nat
  /-- Worker slot table: slot -> owning job (`none` = free). -/
  owner : Nat → Option J
  /-- In-flight `FastAst` requests. -/
  fast : List J
  /-- Ghost: every `429` refusal, with its lane. -/
  rejected : List (J × Lane)
  /-- Ghost: every job end, with how it ended. -/
  exits : List (J × Exit)

variable {J : Type}

theorem iteTrue {α : Sort _} {c : Prop} [Decidable c] {a b : α} (hc : c) :
    (if c then a else b) = a := by
  simp [hc]

theorem iteFalse {α : Sort _} {c : Prop} [Decidable c] {a b : α} (hc : ¬c) :
    (if c then a else b) = b := by
  simp [hc]

/-- Summed reserved weight of a list of jobs. -/
def sumWeights : List (Job J) → Nat
  | [] => 0
  | x :: xs => x.weight + sumWeights xs

/-- Active job ids are pairwise distinct. -/
inductive Uniq : List (Job J) → Prop where
  | nil : Uniq []
  | cons {z : Job J} {zs : List (Job J)} :
      (∀ y ∈ zs, y.id ≠ z.id) → Uniq zs → Uniq (z :: zs)

theorem Uniq.eq_of_id {l : List (Job J)} (hu : Uniq l) {x y : Job J} (hx : x ∈ l) (hy : y ∈ l)
    (hid : x.id = y.id) : x = y := by
  induction hu with
  | nil => simp at hx
  | @cons z zs hzs _ ih =>
    rcases List.mem_cons.mp hx with hxz | hx'
    · rcases List.mem_cons.mp hy with hyz | hy'
      · rw [hxz, hyz]
      · rw [hxz] at hid
        exact absurd hid.symm (hzs y hy')
    · rcases List.mem_cons.mp hy with hyz | hy'
      · rw [hyz] at hid
        exact absurd hid (hzs x hx')
      · exact ih hx' hy'

/-- Day 0: no jobs, nothing reserved, every slot free. -/
def initState : State J :=
  { active := [], memUsed := 0, owner := fun _ => none, fast := [], rejected := [], exits := [] }

def admitFastSt (st : State J) (j : J) : State J :=
  { st with fast := j :: st.fast }

def admitCompileSt (st : State J) (j : J) (w s : Nat) : State J :=
  { st with
    active := { id := j, lane := .compile, weight := w, slot := s } :: st.active
    memUsed := st.memUsed + w
    owner := fun t => if t = s then some j else st.owner t }

def admitTestSt (st : State J) (j : J) (w : Nat) : State J :=
  { st with
    active := { id := j, lane := .test, weight := w, slot := 0 } :: st.active
    memUsed := st.memUsed + w }

def reject429St (st : State J) (j : J) (lane : Lane) : State J :=
  { st with rejected := (j, lane) :: st.rejected }

/-- The safety properties plus the auxiliary facts that make them inductive. -/
structure Inv (cfg : Config) (st : State J) : Prop where
  memExact : st.memUsed = sumWeights st.active
  memBound : sumWeights st.active ≤ cfg.budget
  uniq : Uniq st.active
  posWeight : ∀ x ∈ st.active, 0 < x.weight
  heavyOnly : ∀ x ∈ st.active, x.lane ≠ .fastAst
  compileSlot : ∀ x ∈ st.active, x.lane = .compile →
    x.slot < cfg.slots ∧ st.owner x.slot = some x.id
  ownerSound : ∀ s k, st.owner s = some k →
    ∃ x ∈ st.active, x.id = k ∧ x.lane = .compile ∧ x.slot = s
  fastNeverRejected : ∀ p ∈ st.rejected, p.2 ≠ .fastAst

theorem inv_init (cfg : Config) : Inv cfg (initState (J := J)) where
  memExact := rfl
  memBound := Nat.zero_le _
  uniq := Uniq.nil
  posWeight := fun _ hx => by simp [initState] at hx
  heavyOnly := fun _ hx => by simp [initState] at hx
  compileSlot := fun _ hx => by simp [initState] at hx
  ownerSound := fun _ _ hk => by simp [initState] at hk
  fastNeverRejected := fun _ hp => by simp [initState] at hp

section Transitions

variable {cfg : Config} {st : State J}

theorem inv_admitFast (h : Inv cfg st) {j : J} : Inv cfg (admitFastSt st j) where
  memExact := h.memExact
  memBound := h.memBound
  uniq := h.uniq
  posWeight := h.posWeight
  heavyOnly := h.heavyOnly
  compileSlot := h.compileSlot
  ownerSound := h.ownerSound
  fastNeverRejected := h.fastNeverRejected

theorem inv_admitCompile (h : Inv cfg st) {j : J} {w s : Nat} (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget)
    (hSlot : s < cfg.slots) (hFree : st.owner s = none) :
    Inv cfg (admitCompileSt st j w s) where
  memExact := by
    have := h.memExact
    simp only [admitCompileSt, sumWeights]
    omega
  memBound := by
    have := h.memExact
    simp only [admitCompileSt, sumWeights]
    omega
  uniq := Uniq.cons hFresh h.uniq
  posWeight := fun x hx => by
    simp only [admitCompileSt, List.mem_cons] at hx
    rcases hx with rfl | hx
    · exact hW
    · exact h.posWeight x hx
  heavyOnly := fun x hx => by
    simp only [admitCompileSt, List.mem_cons] at hx
    rcases hx with rfl | hx
    · simp
    · exact h.heavyOnly x hx
  compileSlot := fun x hx hc => by
    simp only [admitCompileSt, List.mem_cons] at hx
    simp only [admitCompileSt]
    rcases hx with rfl | hx
    · exact ⟨hSlot, by simp⟩
    · obtain ⟨hlt, hown⟩ := h.compileSlot x hx hc
      have hne : x.slot ≠ s := fun he => by
        rw [he, hFree] at hown
        cases hown
      exact ⟨hlt, by simp [hne, hown]⟩
  ownerSound := fun t k hk => by
    simp only [admitCompileSt] at hk ⊢
    by_cases ht : t = s
    · rw [iteTrue ht] at hk
      cases hk
      exact ⟨{ id := j, lane := .compile, weight := w, slot := s }, by simp, rfl, rfl, ht.symm⟩
    · rw [iteFalse ht] at hk
      obtain ⟨x, hx, h1, h2, h3⟩ := h.ownerSound t k hk
      exact ⟨x, by simp [hx], h1, h2, h3⟩
  fastNeverRejected := h.fastNeverRejected

theorem inv_admitTest (h : Inv cfg st) {j : J} {w : Nat} (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget) :
    Inv cfg (admitTestSt st j w) where
  memExact := by
    have := h.memExact
    simp only [admitTestSt, sumWeights]
    omega
  memBound := by
    have := h.memExact
    simp only [admitTestSt, sumWeights]
    omega
  uniq := Uniq.cons hFresh h.uniq
  posWeight := fun x hx => by
    simp only [admitTestSt, List.mem_cons] at hx
    rcases hx with rfl | hx
    · exact hW
    · exact h.posWeight x hx
  heavyOnly := fun x hx => by
    simp only [admitTestSt, List.mem_cons] at hx
    rcases hx with rfl | hx
    · simp
    · exact h.heavyOnly x hx
  compileSlot := fun x hx hc => by
    simp only [admitTestSt, List.mem_cons] at hx
    rcases hx with rfl | hx
    · simp at hc
    · exact h.compileSlot x hx hc
  ownerSound := fun t k hk => by
    obtain ⟨x, hx, h1, h2, h3⟩ := h.ownerSound t k hk
    exact ⟨x, by simp [admitTestSt, hx], h1, h2, h3⟩
  fastNeverRejected := h.fastNeverRejected

theorem inv_reject429 (h : Inv cfg st) {j : J} {lane : Lane} (hHeavy : lane ≠ .fastAst) :
    Inv cfg (reject429St st j lane) where
  memExact := h.memExact
  memBound := h.memBound
  uniq := h.uniq
  posWeight := h.posWeight
  heavyOnly := h.heavyOnly
  compileSlot := h.compileSlot
  ownerSound := h.ownerSound
  fastNeverRejected := fun p hp => by
    simp only [reject429St, List.mem_cons] at hp
    rcases hp with rfl | hp
    · exact hHeavy
    · exact h.fastNeverRejected p hp

end Transitions

section Release

variable [DecidableEq J]

/-- Drop every active job with id `j` (by `Uniq`, exactly one when `j` is active). -/
def removeId (j : J) : List (Job J) → List (Job J)
  | [] => []
  | y :: ys => if y.id = j then removeId j ys else y :: removeId j ys

theorem mem_removeId {j : J} {y : Job J} {l : List (Job J)} :
    y ∈ removeId j l ↔ y ∈ l ∧ y.id ≠ j := by
  induction l with
  | nil => simp [removeId]
  | cons z zs ih =>
    by_cases hz : z.id = j
    · simp only [removeId, iteTrue hz, ih, List.mem_cons]
      constructor
      · intro hy
        exact ⟨Or.inr hy.1, hy.2⟩
      · intro hy
        rcases hy with ⟨hy1 | hy1, hy2⟩
        · rw [hy1] at hy2
          exact absurd hz hy2
        · exact ⟨hy1, hy2⟩
    · simp only [removeId, iteFalse hz, ih, List.mem_cons]
      constructor
      · intro hy
        rcases hy with hy1 | ⟨hy1, hy2⟩
        · rw [hy1]
          exact ⟨Or.inl rfl, hz⟩
        · exact ⟨Or.inr hy1, hy2⟩
      · intro hy
        rcases hy with ⟨hy1 | hy1, hy2⟩
        · exact Or.inl hy1
        · exact Or.inr ⟨hy1, hy2⟩

theorem removeId_of_forall {j : J} {l : List (Job J)} (h : ∀ y ∈ l, y.id ≠ j) :
    removeId j l = l := by
  induction l with
  | nil => rfl
  | cons z zs ih =>
    have hz : z.id ≠ j := h z (by simp)
    simp only [removeId, iteFalse hz]
    rw [ih (fun y hy => h y (by simp [hy]))]

theorem length_removeId_le {j : J} {l : List (Job J)} :
    (removeId j l).length ≤ l.length := by
  induction l with
  | nil => simp [removeId]
  | cons z zs ih =>
    by_cases hz : z.id = j
    · simp only [removeId, iteTrue hz, List.length_cons]
      omega
    · simp only [removeId, iteFalse hz, List.length_cons]
      omega

theorem uniq_removeId {j : J} {l : List (Job J)} (hu : Uniq l) : Uniq (removeId j l) := by
  induction hu with
  | nil => exact Uniq.nil
  | @cons z zs hzs _ ih =>
    by_cases hz : z.id = j
    · simp only [removeId, iteTrue hz]
      exact ih
    · simp only [removeId, iteFalse hz]
      exact Uniq.cons (fun y hy => hzs y (mem_removeId.mp hy).1) ih

/-- Releasing a uniquely-identified job returns exactly its weight. -/
theorem sum_removeId {x : Job J} {l : List (Job J)} (hu : Uniq l) (hx : x ∈ l) :
    sumWeights (removeId x.id l) + x.weight = sumWeights l := by
  induction hu with
  | nil => simp at hx
  | @cons z zs hzs _ ih =>
    rcases List.mem_cons.mp hx with hxz | hx'
    · rw [hxz]
      simp only [removeId, ↓reduceIte, removeId_of_forall hzs, sumWeights]
      omega
    · have hne : z.id ≠ x.id := fun he => hzs x hx' he.symm
      simp only [removeId, iteFalse hne, sumWeights]
      have := ih hx'
      omega

def finishFastSt (st : State J) (j : J) (how : Exit) : State J :=
  { st with fast := st.fast.erase j, exits := (j, how) :: st.exits }

/-- The shared RAII drop guard: finish, timeout, cancel and panic all hand back exactly the job's
    weight and (for `Compile`) its worker slot. -/
def releaseSt (st : State J) (x : Job J) (how : Exit) : State J :=
  { st with
    active := removeId x.id st.active
    memUsed := st.memUsed - x.weight
    owner := fun t => if x.lane = .compile ∧ t = x.slot then none else st.owner t
    exits := (x.id, how) :: st.exits }

inductive Step (cfg : Config) : State J → State J → Prop where
  /-- `FastAst`: no precondition at all — it never waits on the budget or a worker slot. -/
  | admitFast (st : State J) (j : J) : Step cfg st (admitFastSt st j)
  | finishFast (st : State J) (j : J) (how : Exit) (hj : j ∈ st.fast) :
      Step cfg st (finishFastSt st j how)
  /-- `validate_scoped`: weight AND a free exclusive slot, reserved atomically. -/
  | admitCompile (st : State J) (j : J) (w s : Nat) (hW : 0 < w)
      (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget)
      (hSlot : s < cfg.slots) (hFree : st.owner s = none) :
      Step cfg st (admitCompileSt st j w s)
  /-- `run_tests`: weight reserved from the budget. -/
  | admitTest (st : State J) (j : J) (w : Nat) (hW : 0 < w)
      (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget) :
      Step cfg st (admitTestSt st j w)
  /-- `429 Retry-After` on a heavy lane: the budget cannot cover it, or no `Compile` slot is free. -/
  | reject429 (st : State J) (j : J) (lane : Lane) (w : Nat) (hHeavy : lane ≠ .fastAst)
      (hRefused : cfg.budget < st.memUsed + w ∨
        (lane = .compile ∧ ∀ s, s < cfg.slots → st.owner s ≠ none)) :
      Step cfg st (reject429St st j lane)
  /-- finish / timeout / cancel / panic of an active heavy job. -/
  | release (st : State J) (x : Job J) (how : Exit) (hx : x ∈ st.active) :
      Step cfg st (releaseSt st x how)

inductive Reachable (cfg : Config) : State J → Prop where
  | init : Reachable cfg initState
  | step {s₁ s₂ : State J} : Reachable cfg s₁ → Step cfg s₁ s₂ → Reachable cfg s₂

/-- A trace made only of job ends (each by finish / timeout / cancel / panic). -/
inductive Releases : State J → State J → Prop where
  | refl (st : State J) : Releases st st
  | head {st s₃ : State J} (x : Job J) (how : Exit) :
      x ∈ st.active → Releases (releaseSt st x how) s₃ → Releases st s₃

variable {cfg : Config}

theorem inv_finishFast {st : State J} (h : Inv cfg st) {j : J} {how : Exit} :
    Inv cfg (finishFastSt st j how) where
  memExact := h.memExact
  memBound := h.memBound
  uniq := h.uniq
  posWeight := h.posWeight
  heavyOnly := h.heavyOnly
  compileSlot := h.compileSlot
  ownerSound := h.ownerSound
  fastNeverRejected := h.fastNeverRejected

theorem inv_release {st : State J} (h : Inv cfg st) (x : Job J) (how : Exit)
    (hx : x ∈ st.active) : Inv cfg (releaseSt st x how) where
  memExact := by
    have h1 := h.memExact
    have h2 := sum_removeId h.uniq hx
    simp only [releaseSt]
    omega
  memBound := by
    have h1 := h.memBound
    have h2 := sum_removeId h.uniq hx
    simp only [releaseSt]
    omega
  uniq := uniq_removeId h.uniq
  posWeight := fun y hy => h.posWeight y (mem_removeId.mp hy).1
  heavyOnly := fun y hy => h.heavyOnly y (mem_removeId.mp hy).1
  compileSlot := fun y hy hc => by
    simp only [releaseSt] at hy ⊢
    obtain ⟨hy, hne⟩ := mem_removeId.mp hy
    obtain ⟨hlt, hown⟩ := h.compileSlot y hy hc
    refine ⟨hlt, ?_⟩
    by_cases hcl : x.lane = .compile ∧ y.slot = x.slot
    · exfalso
      obtain ⟨hxc, hs⟩ := hcl
      have hxo := (h.compileSlot x hx hxc).2
      rw [← hs, hown] at hxo
      injection hxo with hid
      exact hne hid
    · rw [iteFalse hcl]
      exact hown
  ownerSound := fun t k hk => by
    simp only [releaseSt] at hk ⊢
    by_cases hcl : x.lane = .compile ∧ t = x.slot
    · rw [iteTrue hcl] at hk
      cases hk
    · rw [iteFalse hcl] at hk
      obtain ⟨y, hy, hid, hc, hs⟩ := h.ownerSound t k hk
      refine ⟨y, mem_removeId.mpr ⟨hy, ?_⟩, hid, hc, hs⟩
      intro hyx
      have hxy := h.uniq.eq_of_id hy hx hyx
      rw [hxy] at hc hs
      exact hcl ⟨hc, hs.symm⟩
  fastNeverRejected := h.fastNeverRejected

theorem inv_step {s₁ s₂ : State J} (h : Inv cfg s₁) (hs : Step cfg s₁ s₂) : Inv cfg s₂ := by
  cases hs with
  | admitFast => exact inv_admitFast h
  | finishFast => exact inv_finishFast h
  | admitCompile _ _ _ hW hFresh hMem hSlot hFree =>
    exact inv_admitCompile h hW hFresh hMem hSlot hFree
  | admitTest _ _ hW hFresh hMem => exact inv_admitTest h hW hFresh hMem
  | reject429 _ _ _ hHeavy _ => exact inv_reject429 h hHeavy
  | release x how hx => exact inv_release h x how hx

theorem inv_reachable {st : State J} (h : Reachable cfg st) : Inv cfg st := by
  induction h with
  | init => exact inv_init cfg
  | step _ hs ih => exact inv_step ih hs

theorem Releases.reachable {s₁ s₂ : State J} (h : Reachable cfg s₁) (hr : Releases s₁ s₂) :
    Reachable cfg s₂ := by
  induction hr with
  | refl => exact h
  | head x how hx _ ih => exact ih (.step h (.release _ x how hx))

/-- Theorem 1 (weighted RAM admission): the `MemoryBudget` is never exceeded and `memUsed` is
    exactly the summed weight of the active heavy jobs (no drift, no OOM). -/
theorem scheduler_mem_bounded {st : State J} (h : Reachable cfg st) :
    sumWeights st.active ≤ cfg.budget ∧ st.memUsed = sumWeights st.active ∧
    st.memUsed ≤ cfg.budget := by
  have hInv := inv_reachable h
  refine ⟨hInv.memBound, hInv.memExact, ?_⟩
  rw [hInv.memExact]
  exact hInv.memBound

/-- Theorem 2 (no permit leak, state form): once every heavy job has ended (by finish, timeout,
    cancel or panic), nothing is reserved and every worker slot is free. -/
theorem scheduler_no_permit_leak {st : State J} (h : Reachable cfg st)
    (hDrained : st.active = []) : st.memUsed = 0 ∧ ∀ s, st.owner s = none := by
  have hInv := inv_reachable h
  refine ⟨?_, fun s => ?_⟩
  · simp [hInv.memExact, hDrained, sumWeights]
  · cases ho : st.owner s with
    | none => rfl
    | some k =>
      obtain ⟨x, hx, _⟩ := hInv.ownerSound s k ho
      rw [hDrained] at hx
      simp at hx

/-- Conversely, positive weights make `memUsed = 0` mean no heavy job is active. -/
theorem scheduler_idle_of_mem_zero {st : State J} (h : Reachable cfg st)
    (h0 : st.memUsed = 0) : st.active = [] := by
  have hInv := inv_reachable h
  cases hA : st.active with
  | nil => rfl
  | cons x xs =>
    have hp := hInv.posWeight x (by rw [hA]; simp)
    have he := hInv.memExact
    rw [hA] at he
    simp only [sumWeights] at he
    omega

theorem releases_drain (how : J → Exit) :
    ∀ (n : Nat) (st : State J), st.active.length ≤ n →
      ∃ st', Releases st st' ∧ st'.active = [] := by
  intro n
  induction n with
  | zero =>
    intro st hl
    cases hA : st.active with
    | nil => exact ⟨st, .refl st, hA⟩
    | cons x xs =>
      rw [hA] at hl
      simp at hl
  | succ n ih =>
    intro st hl
    cases hA : st.active with
    | nil => exact ⟨st, .refl st, hA⟩
    | cons x xs =>
      have hx : x ∈ st.active := by rw [hA]; simp
      have hlen : (releaseSt st x (how x.id)).active.length ≤ n := by
        have h1 : (releaseSt st x (how x.id)).active = removeId x.id xs := by
          simp [releaseSt, hA, removeId]
        have h2 : (removeId x.id xs).length ≤ xs.length := length_removeId_le
        rw [hA] at hl
        simp only [List.length_cons] at hl
        rw [h1]
        omega
      obtain ⟨st', hr, he⟩ := ih _ hlen
      exact ⟨st', .head x (how x.id) hx hr, he⟩

/-- Theorem 2 (no permit leak, trace form): from ANY reachable state, ending every active heavy
    job — each by an arbitrary choice of finish / timeout / cancel / panic — reaches a state with
    `memUsed = 0` and every worker slot free. -/
theorem scheduler_drain {st : State J} (h : Reachable cfg st) (how : J → Exit) :
    ∃ st', Releases st st' ∧ Reachable cfg st' ∧ st'.active = [] ∧ st'.memUsed = 0 ∧
      ∀ s, st'.owner s = none := by
  obtain ⟨st', hr, he⟩ := releases_drain how st.active.length st (Nat.le_refl _)
  have hR := hr.reachable h
  obtain ⟨h0, hs⟩ := scheduler_no_permit_leak hR he
  exact ⟨st', hr, hR, he, h0, hs⟩

/-- Theorem 3 (per-slot worker isolation): two active `Compile` jobs with distinct ids hold
    distinct in-range worker slots (no shared scratch dir, `.sace.lock` or overlay). -/
theorem scheduler_slot_isolation {st : State J} (h : Reachable cfg st) {j1 j2 : Job J}
    (h1 : j1 ∈ st.active) (h2 : j2 ∈ st.active)
    (hc1 : j1.lane = .compile) (hc2 : j2.lane = .compile) (hne : j1.id ≠ j2.id) :
    j1.slot ≠ j2.slot ∧ j1.slot < cfg.slots ∧ j2.slot < cfg.slots := by
  have hInv := inv_reachable h
  obtain ⟨hl1, ho1⟩ := hInv.compileSlot j1 h1 hc1
  obtain ⟨hl2, ho2⟩ := hInv.compileSlot j2 h2 hc2
  refine ⟨fun hs => hne ?_, hl1, hl2⟩
  rw [hs, ho2] at ho1
  injection ho1 with h12
  exact h12.symm

/-- Theorem 3, stated over job records: distinct active `Compile` jobs never share a slot. -/
theorem scheduler_slot_isolation_jobs {st : State J} (h : Reachable cfg st) {j1 j2 : Job J}
    (h1 : j1 ∈ st.active) (h2 : j2 ∈ st.active)
    (hc1 : j1.lane = .compile) (hc2 : j2.lane = .compile) (hne : j1 ≠ j2) :
    j1.slot ≠ j2.slot :=
  (scheduler_slot_isolation h h1 h2 hc1 hc2
    (fun hid => hne ((inv_reachable h).uniq.eq_of_id h1 h2 hid))).1

/-- The slot table is exact: a slot is held iff an active `Compile` job is recorded on it. -/
theorem scheduler_slot_owner_exact {st : State J} (h : Reachable cfg st) (s : Nat) (k : J) :
    st.owner s = some k ↔ ∃ x ∈ st.active, x.id = k ∧ x.lane = .compile ∧ x.slot = s := by
  have hInv := inv_reachable h
  constructor
  · exact hInv.ownerSound s k
  · rintro ⟨x, hx, rfl, hc, rfl⟩
    exact (hInv.compileSlot x hx hc).2

/-- Theorem 4 (zero head-of-line blocking): from ANY reachable state a `FastAst` job is admitted
    at once, and the admission leaves `memUsed`, the slot table and the heavy jobs unchanged. -/
theorem scheduler_fast_lane_nonblocking {st : State J} (h : Reachable cfg st) (j : J) :
    Step cfg st (admitFastSt st j) ∧ Reachable cfg (admitFastSt st j) ∧
    j ∈ (admitFastSt st j).fast ∧ (admitFastSt st j).memUsed = st.memUsed ∧
    (admitFastSt st j).owner = st.owner ∧ (admitFastSt st j).active = st.active :=
  ⟨.admitFast st j, .step h (.admitFast st j), by simp [admitFastSt], rfl, rfl, rfl⟩

/-- Theorem 4 under full saturation: with `memUsed = budget` and every `Compile` slot busy (so
    every heavy request of positive weight can only get `429`), a `FastAst` job is still admitted
    immediately and the heavy lanes stay exactly as saturated as before. -/
theorem scheduler_fast_lane_nonblocking_saturated {st : State J} (h : Reachable cfg st) (j : J)
    (hFull : st.memUsed = cfg.budget) (hBusy : ∀ s, s < cfg.slots → st.owner s ≠ none) :
    ∃ st', Step cfg st st' ∧ Reachable cfg st' ∧ j ∈ st'.fast ∧
      st'.memUsed = cfg.budget ∧ (∀ s, s < cfg.slots → st'.owner s ≠ none) ∧
      st'.active = st.active ∧ (∀ w, 0 < w → cfg.budget < st'.memUsed + w) := by
  obtain ⟨hs, hr, hj, hm, _, ha⟩ := scheduler_fast_lane_nonblocking h j
  refine ⟨admitFastSt st j, hs, hr, hj, hm.trans hFull, hBusy, ha, ?_⟩
  intro w hw
  rw [hm, hFull]
  omega

/-- The `FastAst` lane is never refused with `429`. -/
theorem scheduler_fast_lane_never_rejected {st : State J} (h : Reachable cfg st) :
    ∀ p ∈ st.rejected, p.2 ≠ .fastAst :=
  (inv_reachable h).fastNeverRejected

/-- Admission control is total for `Compile`: a fresh request is admitted on some slot or
    refused with `429` at once (it never waits). -/
theorem scheduler_compile_admit_or_429 (st : State J) (j : J) (w : Nat) (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) :
    (∃ s, Step cfg st (admitCompileSt st j w s)) ∨ Step cfg st (reject429St st j .compile) := by
  by_cases hm : st.memUsed + w ≤ cfg.budget
  · by_cases hs : ∃ s, s < cfg.slots ∧ st.owner s = none
    · obtain ⟨s, hs1, hs2⟩ := hs
      exact Or.inl ⟨s, .admitCompile st j w s hW hFresh hm hs1 hs2⟩
    · exact Or.inr (.reject429 st j .compile w (by decide)
        (Or.inr ⟨rfl, fun s hs1 hs2 => hs ⟨s, hs1, hs2⟩⟩))
  · exact Or.inr (.reject429 st j .compile w (by decide) (Or.inl (by omega)))

/-- Admission control is total for `Test`: admitted within budget, else `429` at once. -/
theorem scheduler_test_admit_or_429 (st : State J) (j : J) (w : Nat) (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) :
    Step cfg st (admitTestSt st j w) ∨ Step cfg st (reject429St st j .test) := by
  by_cases hm : st.memUsed + w ≤ cfg.budget
  · exact Or.inl (.admitTest st j w hW hFresh hm)
  · exact Or.inr (.reject429 st j .test w (by decide) (Or.inl (by omega)))

end Release

/-! ## Non-vacuity witnesses

`MemoryBudget` = 10, two `Compile` slots. Two compiles (weight 4) and a test (weight 2) saturate
the server; a test and a compile are refused with `429`; a `FastAst` job is admitted while
saturated; slot 0 is freed and reused; then every job ends — by finish, panic, timeout and
cancel — and the server drains back to `memUsed = 0` with every slot free. -/

section Witness

def wCfg : Config := { budget := 10, slots := 2 }

def w1 : State Nat := admitCompileSt initState 1 4 0
def w2 : State Nat := admitCompileSt w1 2 4 1
def w3 : State Nat := admitTestSt w2 3 2
def w4 : State Nat := reject429St w3 4 .test
def w5 : State Nat := reject429St w4 7 .compile
def w6 : State Nat := admitFastSt w5 5
def w7 : State Nat := releaseSt w6 { id := 1, lane := .compile, weight := 4, slot := 0 } .finish
def w8 : State Nat := admitCompileSt w7 6 4 0
def w9 : State Nat := releaseSt w8 { id := 6, lane := .compile, weight := 4, slot := 0 } .panic
def w10 : State Nat :=
  releaseSt w9 { id := 2, lane := .compile, weight := 4, slot := 1 } .timeout
def w11 : State Nat := releaseSt w10 { id := 3, lane := .test, weight := 2, slot := 0 } .cancel
def w12 : State Nat := finishFastSt w11 5 .finish

theorem w1_reachable : Reachable wCfg w1 :=
  .step .init
    (.admitCompile initState 1 4 0 (by decide) (by decide) (by decide) (by decide) (by decide))

theorem w2_reachable : Reachable wCfg w2 :=
  .step w1_reachable
    (.admitCompile w1 2 4 1 (by decide) (by decide) (by decide) (by decide) (by decide))

theorem w3_reachable : Reachable wCfg w3 :=
  .step w2_reachable (.admitTest w2 3 2 (by decide) (by decide) (by decide))

theorem w4_reachable : Reachable wCfg w4 :=
  .step w3_reachable (.reject429 w3 4 .test 1 (by decide) (Or.inl (by decide)))

theorem w5_reachable : Reachable wCfg w5 :=
  .step w4_reachable (.reject429 w4 7 .compile 4 (by decide) (Or.inr ⟨rfl, by decide⟩))

theorem w6_reachable : Reachable wCfg w6 :=
  .step w5_reachable (.admitFast w5 5)

theorem w7_reachable : Reachable wCfg w7 :=
  .step w6_reachable (.release w6 _ .finish (by decide))

theorem w8_reachable : Reachable wCfg w8 :=
  .step w7_reachable
    (.admitCompile w7 6 4 0 (by decide) (by decide) (by decide) (by decide) (by decide))

theorem w9_reachable : Reachable wCfg w9 :=
  .step w8_reachable (.release w8 _ .panic (by decide))

theorem w10_reachable : Reachable wCfg w10 :=
  .step w9_reachable (.release w9 _ .timeout (by decide))

theorem w11_reachable : Reachable wCfg w11 :=
  .step w10_reachable (.release w10 _ .cancel (by decide))

theorem w12_reachable : Reachable wCfg w12 :=
  .step w11_reachable (.finishFast w11 5 .finish (by decide))

/-- Full saturation is reachable: the whole budget is reserved and both slots are busy. -/
theorem witness_saturated :
    w3.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → w3.owner s ≠ none) ∧
    w3.owner 0 = some 1 ∧ w3.owner 1 = some 2 ∧ w3.active.length = 3 := by
  decide

/-- Both heavy lanes are refused with `429` while saturated; nothing is reserved by a refusal. -/
theorem witness_429 :
    w5.rejected = [(7, .compile), (4, .test)] ∧ w5.memUsed = wCfg.budget ∧
    w5.active.length = 3 := by
  decide

/-- A `FastAst` job runs concurrently with the saturated heavy lanes. -/
theorem witness_fast_while_saturated :
    5 ∈ w6.fast ∧ w6.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → w6.owner s ≠ none) := by
  decide

/-- The general theorem applies at the saturated witness state. -/
theorem witness_fast_lane_theorem_applies :
    ∃ st', Step wCfg w5 st' ∧ Reachable wCfg st' ∧ 5 ∈ st'.fast ∧
      st'.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → st'.owner s ≠ none) ∧
      st'.active = w5.active ∧ (∀ w, 0 < w → wCfg.budget < st'.memUsed + w) :=
  scheduler_fast_lane_nonblocking_saturated w5_reachable 5 (by decide) (by decide)

/-- A freed slot is reused by the next `Compile` job, again at full budget. -/
theorem witness_slot_reuse :
    w7.owner 0 = none ∧ w8.owner 0 = some 6 ∧ w8.memUsed = wCfg.budget := by
  decide

/-- Full drain after all four exit kinds: nothing reserved, every slot free. -/
theorem witness_drained :
    w11.active = [] ∧ w11.memUsed = 0 ∧
    w11.exits.map Prod.snd = [.cancel, .timeout, .panic, .finish] ∧ w12.fast = [] := by
  decide

theorem witness_all_slots_free : ∀ s, w11.owner s = none :=
  (scheduler_no_permit_leak w11_reachable (by decide)).2

end Witness

end SACE.ServerSchedulerLanes
