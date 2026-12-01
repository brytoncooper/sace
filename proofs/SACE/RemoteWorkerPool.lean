/-!
# SACE Proof: Self-Healing Supervised Sidecars & Stateless Remote Worker Pool (Unbounded)

Issues #98, #100 and #102. Models the supervisor of a pool of stateless remote compiler / test
workers (sidecars) for ANY slot type `W`, ANY job-id type `J`, ANY snapshot-id type `S`, ANY
validity predicate `valid : S → Prop`, ANY worker generations `Nat` and ANY interleaving of
crashes, OOMs, partitions, respawns, retries, duplicated and arbitrarily delayed messages.

* Each slot holds a `Worker`: health (`healthy` / `busy` / `dead` / `booting`), a generation
  counter `gen`, the overlay snapshot it currently mounts, the job it runs, and a `clean` flag
  (no leftover scratch state since the process was spawned).
* `submit`: a `Validate` job with a fixed target snapshot. `dispatch`: a healthy, clean, empty
  slot mounts exactly that snapshot. `compute`: an honest, clean, busy worker sends a reply
  stamped with its slot and CURRENT generation; it may report `fail` for any reason (flaky test,
  OOM inside the test) but `pass` only for a valid snapshot.
* The network keeps every message forever (arbitrary delay, duplication, reordering). `forge`
  injects ANY message a dead generation, a dirty worker, or an earlier generation could have
  emitted (partial output of an OOM-killed process, a partitioned worker that keeps talking
  after the supervisor gave up on it, corrupted bytes, ...).
* `accept`: the supervisor's fence — the reply's generation must equal the slot's current
  generation, the slot must be busy, clean, mounting exactly the reply's snapshot and running
  exactly the reply's job, and the job must still be open. Everything else is dropped.
* `taint` (leaked scratch state), `crash` (OOM / kill / heartbeat timeout), `respawn` (new
  process, `gen + 1`, empty overlay, clean), `ready` (boot finished), `release` (abandon a job
  so it can be retried elsewhere).

Proven:
1. `workerPool_fail_closed` — every accepted `pass` is for a target snapshot that truly
   satisfies `valid`, no matter which crashes / stale / forged replies occurred.
2. `workerPool_generation_monotone` — generations never decrease, change only on `respawn`
   (from `dead`, by exactly `+1`), and a reply from a stale generation is never accepted at any
   later point of any trace.
3. `workerPool_no_cross_slot_contamination` — every accepted result was computed by a clean,
   busy worker of that slot at the generation current at acceptance, mounting exactly
   `overlay = some snap` and running exactly that job.
4. `workerPool_crash_recoverable` — from any reachable state, a dead slot returns to `healthy`
   in two steps with `gen + 1`, empty overlay, no job and a clean process, touching nothing else.
5. `workerPool_nonvacuous` — a concrete reachable trace: a worker crashes mid-job, its corrupt
   `pass` for a broken snapshot stays in flight and is rejected by the generation fence alone
   (it matches every other check), the job is retried on the respawned generation and fails
   closed, and a second job on a valid snapshot passes cleanly.

Lean 4 core only (no Mathlib), no `sorry`, no custom axioms.
-/

namespace SACE.RemoteWorkerPool

/-- Reflexive-transitive closure (source fixed as a parameter). -/
inductive Star {α : Type} (R : α → α → Prop) (a : α) : α → Prop where
  | refl : Star R a a
  | tail {b c : α} : Star R a b → R b c → Star R a c

theorem Star.trans {α : Type} {R : α → α → Prop} {a b c : α}
    (h₁ : Star R a b) (h₂ : Star R b c) : Star R a c := by
  induction h₂ with
  | refl => exact h₁
  | tail _ hr ih => exact Star.tail ih hr

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

inductive Health where
  | healthy
  | busy
  | dead
  | booting
  deriving DecidableEq

inductive Verdict where
  | pass
  | fail
  deriving DecidableEq

/-- The supervisor's view of one sidecar slot. -/
structure Worker (J S : Type) where
  health : Health
  gen : Nat
  overlay : Option S
  job : Option J
  clean : Bool

/-- A reply on the wire, stamped with the slot and generation that (claims to have) produced it. -/
structure Msg (W J S : Type) where
  slot : W
  job : J
  snap : S
  gen : Nat
  verdict : Verdict

/-- Ghost record: a message together with the slot's worker state at the moment of the event. -/
structure Rec (W J S : Type) where
  msg : Msg W J S
  worker : Worker J S

structure State (W J S : Type) where
  slots : W → Worker J S
  /-- `Validate` jobs and the snapshot each one must validate. -/
  target : J → Option S
  /-- Accepted verdicts. -/
  result : J → Option Verdict
  /-- Every message ever sent (never removed: arbitrary delay and duplication). -/
  net : Msg W J S → Prop
  /-- Ghost: honest computations, with the computing worker's state. -/
  computed : Rec W J S → Prop
  /-- Ghost: acceptances, with the accepting slot's state. -/
  acc : Rec W J S → Prop

variable {W J S : Type}

def freshWorker : Worker J S :=
  { health := .healthy, gen := 0, overlay := none, job := none, clean := true }

def initState : State W J S :=
  { slots := fun _ => freshWorker
    target := fun _ => none
    result := fun _ => none
    net := fun _ => False
    computed := fun _ => False
    acc := fun _ => False }

def setSlot [DecidableEq W] (st : State W J S) (w : W) (x : Worker J S) : State W J S :=
  { st with slots := upd st.slots w x }

@[simp] theorem setSlot_at [DecidableEq W] {st : State W J S} {w : W} {x : Worker J S} :
    (setSlot st w x).slots w = x := by
  simp [setSlot, upd]

theorem setSlot_ne [DecidableEq W] {st : State W J S} {w v : W} {x : Worker J S} (h : v ≠ w) :
    (setSlot st w x).slots v = st.slots v := by
  simp [setSlot, upd, h]

def submitF [DecidableEq J] (st : State W J S) (j : J) (s : S) : State W J S :=
  { st with target := upd st.target j (some s) }

def dispatchF [DecidableEq W] (st : State W J S) (w : W) (j : J) (s : S) : State W J S :=
  setSlot st w { st.slots w with health := .busy, overlay := some s, job := some j }

def replyMsg (st : State W J S) (w : W) (j : J) (s : S) (v : Verdict) : Msg W J S :=
  { slot := w, job := j, snap := s, gen := (st.slots w).gen, verdict := v }

def computeF (st : State W J S) (w : W) (j : J) (s : S) (v : Verdict) : State W J S :=
  { st with
    net := fun m => st.net m ∨ m = replyMsg st w j s v
    computed := fun r => st.computed r ∨ r = { msg := replyMsg st w j s v, worker := st.slots w } }

/-- The supervisor's acceptance fence. -/
structure Acceptable (st : State W J S) (m : Msg W J S) : Prop where
  inNet : st.net m
  busy : (st.slots m.slot).health = .busy
  gen : (st.slots m.slot).gen = m.gen
  clean : (st.slots m.slot).clean = true
  overlay : (st.slots m.slot).overlay = some m.snap
  job : (st.slots m.slot).job = some m.job
  target : st.target m.job = some m.snap
  fresh : st.result m.job = none

def recordF [DecidableEq J] (st : State W J S) (m : Msg W J S) : State W J S :=
  { st with
    result := upd st.result m.job (some m.verdict)
    acc := fun r => st.acc r ∨ r = { msg := m, worker := st.slots m.slot } }

def acceptF [DecidableEq W] [DecidableEq J] (st : State W J S) (m : Msg W J S) : State W J S :=
  setSlot (recordF st m) m.slot
    { st.slots m.slot with health := .healthy, overlay := none, job := none }

def releaseF [DecidableEq W] (st : State W J S) (w : W) : State W J S :=
  setSlot st w { st.slots w with health := .healthy, overlay := none, job := none }

def taintF [DecidableEq W] (st : State W J S) (w : W) : State W J S :=
  setSlot st w { st.slots w with clean := false }

def crashF [DecidableEq W] (st : State W J S) (w : W) : State W J S :=
  setSlot st w { st.slots w with health := .dead }

def forgeF (st : State W J S) (m : Msg W J S) : State W J S :=
  { st with net := fun x => st.net x ∨ x = m }

def respawnF [DecidableEq W] (st : State W J S) (w : W) : State W J S :=
  setSlot st w
    { health := .booting, gen := (st.slots w).gen + 1, overlay := none, job := none, clean := true }

def readyF [DecidableEq W] (st : State W J S) (w : W) : State W J S :=
  setSlot st w { st.slots w with health := .healthy }

/-- What the adversarial network may inject: anything stamped with an earlier generation, or
    with the current generation of a dead or dirty worker. -/
def ForgeAllowed (st : State W J S) (m : Msg W J S) : Prop :=
  m.gen < (st.slots m.slot).gen ∨
  (m.gen = (st.slots m.slot).gen ∧
    ((st.slots m.slot).health = .dead ∨ (st.slots m.slot).clean = false))

inductive Step [DecidableEq W] [DecidableEq J] (valid : S → Prop) :
    State W J S → State W J S → Prop where
  | submit (st : State W J S) (j : J) (s : S) (hNew : st.target j = none) :
      Step valid st (submitF st j s)
  | dispatch (st : State W J S) (w : W) (j : J) (s : S)
      (hH : (st.slots w).health = .healthy) (hC : (st.slots w).clean = true)
      (hO : (st.slots w).overlay = none) (hJ : (st.slots w).job = none)
      (hT : st.target j = some s) (hR : st.result j = none) :
      Step valid st (dispatchF st w j s)
  | compute (st : State W J S) (w : W) (j : J) (s : S) (v : Verdict)
      (hB : (st.slots w).health = .busy) (hC : (st.slots w).clean = true)
      (hO : (st.slots w).overlay = some s) (hJ : (st.slots w).job = some j)
      (hV : v = .pass → valid s) :
      Step valid st (computeF st w j s v)
  | accept (st : State W J S) (m : Msg W J S) (hA : Acceptable st m) :
      Step valid st (acceptF st m)
  | release (st : State W J S) (w : W) (hB : (st.slots w).health = .busy) :
      Step valid st (releaseF st w)
  | taint (st : State W J S) (w : W) : Step valid st (taintF st w)
  | crash (st : State W J S) (w : W) : Step valid st (crashF st w)
  | forge (st : State W J S) (m : Msg W J S) (hF : ForgeAllowed st m) :
      Step valid st (forgeF st m)
  | respawn (st : State W J S) (w : W) (hD : (st.slots w).health = .dead) :
      Step valid st (respawnF st w)
  | ready (st : State W J S) (w : W) (hB : (st.slots w).health = .booting) :
      Step valid st (readyF st w)

abbrev Reachable [DecidableEq W] [DecidableEq J] (valid : S → Prop) (st : State W J S) : Prop :=
  Star (Step valid) initState st

/-- A worker state that is allowed to produce / have accepted the reply `r.msg`. -/
structure Honest (valid : S → Prop) (r : Rec W J S) : Prop where
  busy : r.worker.health = .busy
  clean : r.worker.clean = true
  gen : r.worker.gen = r.msg.gen
  overlay : r.worker.overlay = some r.msg.snap
  job : r.worker.job = some r.msg.job
  sound : r.msg.verdict = .pass → valid r.msg.snap

structure Inv (valid : S → Prop) (st : State W J S) : Prop where
  netGenLe : ∀ m, st.net m → m.gen ≤ (st.slots m.slot).gen
  netHonest : ∀ m, st.net m → m.gen = (st.slots m.slot).gen →
    (st.slots m.slot).health ≠ .dead → (st.slots m.slot).clean = true →
    ∃ r, st.computed r ∧ r.msg = m
  computedOk : ∀ r, st.computed r → Honest valid r
  accOk : ∀ r, st.acc r → Honest valid r ∧ st.target r.msg.job = some r.msg.snap ∧
    ∃ c, st.computed c ∧ c.msg = r.msg
  resultOk : ∀ j v, st.result j = some v → ∃ s, st.target j = some s ∧ (v = .pass → valid s)

section Invariant

variable {valid : S → Prop}

theorem inv_init : Inv valid (initState : State W J S) where
  netGenLe := fun _ h => False.elim h
  netHonest := fun _ h => False.elim h
  computedOk := fun _ h => False.elim h
  accOk := fun _ h => False.elim h
  resultOk := fun _ _ h => by simp [initState] at h

theorem acceptable_computed {st : State W J S} (h : Inv valid st) {m : Msg W J S}
    (hA : Acceptable st m) :
    ∃ c, st.computed c ∧ c.msg = m ∧ (m.verdict = .pass → valid m.snap) := by
  obtain ⟨c, hc, hcm⟩ := h.netHonest m hA.inNet hA.gen.symm
    (fun he => by rw [hA.busy] at he; cases he) hA.clean
  have hs := (h.computedOk c hc).sound
  rw [hcm] at hs
  exact ⟨c, hc, hcm, hs⟩

/-- Any update of one slot that keeps its generation and never revives a dead or dirty
    worker preserves the invariant. -/
theorem inv_setSlot [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W)
    (x : Worker J S) (hGen : x.gen = (st.slots w).gen)
    (hLive : x.health ≠ .dead → (st.slots w).health ≠ .dead)
    (hClean : x.clean = true → (st.slots w).clean = true) :
    Inv valid (setSlot st w x) where
  netGenLe := fun m hm => by
    have hle := h.netGenLe m hm
    by_cases hw : m.slot = w
    · subst hw; rw [setSlot_at, hGen]; exact hle
    · rw [setSlot_ne hw]; exact hle
  netHonest := fun m hm hg hd hc => by
    by_cases hw : m.slot = w
    · subst hw
      rw [setSlot_at] at hg hd hc
      exact h.netHonest m hm (hg.trans hGen) (hLive hd) (hClean hc)
    · rw [setSlot_ne hw] at hg hd hc
      exact h.netHonest m hm hg hd hc
  computedOk := h.computedOk
  accOk := h.accOk
  resultOk := h.resultOk

theorem inv_submit [DecidableEq J] {st : State W J S} (h : Inv valid st) (j : J) (s : S)
    (hNew : st.target j = none) : Inv valid (submitF st j s) where
  netGenLe := h.netGenLe
  netHonest := h.netHonest
  computedOk := h.computedOk
  accOk := fun r hr => by
    obtain ⟨hh, ht, hc⟩ := h.accOk r hr
    have hne : r.msg.job ≠ j := fun he => by rw [he, hNew] at ht; cases ht
    refine ⟨hh, ?_, hc⟩
    show upd st.target j (some s) r.msg.job = some r.msg.snap
    simp [upd, hne, ht]
  resultOk := fun j' v hv => by
    obtain ⟨s', ht, hp⟩ := h.resultOk j' v hv
    have hne : j' ≠ j := fun he => by rw [he, hNew] at ht; cases ht
    refine ⟨s', ?_, hp⟩
    show upd st.target j (some s) j' = some s'
    simp [upd, hne, ht]

theorem inv_dispatch [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W) (j : J)
    (s : S) (hH : (st.slots w).health = .healthy) : Inv valid (dispatchF st w j s) :=
  inv_setSlot h w { st.slots w with health := .busy, overlay := some s, job := some j } rfl
    (fun _ he => by rw [hH] at he; cases he) id

theorem inv_compute {st : State W J S} (h : Inv valid st) (w : W) (j : J) (s : S) (v : Verdict)
    (hB : (st.slots w).health = .busy) (hC : (st.slots w).clean = true)
    (hO : (st.slots w).overlay = some s) (hJ : (st.slots w).job = some j)
    (hV : v = .pass → valid s) : Inv valid (computeF st w j s v) where
  netGenLe := fun m hm => by
    rcases hm with hm | hm
    · exact h.netGenLe m hm
    · subst hm; exact Nat.le_refl _
  netHonest := fun m hm hg hd hc => by
    rcases hm with hm | hm
    · obtain ⟨r, hr, hrm⟩ := h.netHonest m hm hg hd hc
      exact ⟨r, Or.inl hr, hrm⟩
    · exact ⟨{ msg := replyMsg st w j s v, worker := st.slots w }, Or.inr rfl, hm.symm⟩
  computedOk := fun r hr => by
    rcases hr with hr | hr
    · exact h.computedOk r hr
    · subst hr
      exact ⟨hB, hC, rfl, hO, hJ, hV⟩
  accOk := fun r hr => by
    obtain ⟨hh, ht, c, hc, hcm⟩ := h.accOk r hr
    exact ⟨hh, ht, c, Or.inl hc, hcm⟩
  resultOk := h.resultOk

theorem inv_record [DecidableEq J] {st : State W J S} (h : Inv valid st) (m : Msg W J S)
    (hA : Acceptable st m) : Inv valid (recordF st m) where
  netGenLe := h.netGenLe
  netHonest := h.netHonest
  computedOk := h.computedOk
  accOk := fun r hr => by
    rcases hr with hr | hr
    · exact h.accOk r hr
    · subst hr
      obtain ⟨c, hc, hcm, hs⟩ := acceptable_computed h hA
      exact ⟨⟨hA.busy, hA.clean, hA.gen, hA.overlay, hA.job, hs⟩, hA.target, c, hc, hcm⟩
  resultOk := fun j v hv => by
    change upd st.result m.job (some m.verdict) j = some v at hv
    by_cases hj : j = m.job
    · subst hj
      simp [upd] at hv
      subst hv
      obtain ⟨_, _, _, hs⟩ := acceptable_computed h hA
      exact ⟨m.snap, hA.target, hs⟩
    · simp [upd, hj] at hv
      exact h.resultOk j v hv

theorem inv_accept [DecidableEq W] [DecidableEq J] {st : State W J S} (h : Inv valid st)
    (m : Msg W J S) (hA : Acceptable st m) : Inv valid (acceptF st m) :=
  inv_setSlot (inv_record h m hA) m.slot
    { st.slots m.slot with health := .healthy, overlay := none, job := none } rfl
    (fun _ he => by
      have he' : (st.slots m.slot).health = .dead := he
      rw [hA.busy] at he'
      cases he')
    id

theorem inv_release [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W)
    (hB : (st.slots w).health = .busy) : Inv valid (releaseF st w) :=
  inv_setSlot h w { st.slots w with health := .healthy, overlay := none, job := none } rfl
    (fun _ he => by rw [hB] at he; cases he) id

theorem inv_taint [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W) :
    Inv valid (taintF st w) :=
  inv_setSlot h w { st.slots w with clean := false } rfl id (fun hc => by simp at hc)

theorem inv_crash [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W) :
    Inv valid (crashF st w) :=
  inv_setSlot h w { st.slots w with health := .dead } rfl (fun hx => (hx rfl).elim) id

theorem inv_ready [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W)
    (hB : (st.slots w).health = .booting) : Inv valid (readyF st w) :=
  inv_setSlot h w { st.slots w with health := .healthy } rfl
    (fun _ he => by rw [hB] at he; cases he) id

theorem inv_forge {st : State W J S} (h : Inv valid st) (m₀ : Msg W J S)
    (hF : ForgeAllowed st m₀) : Inv valid (forgeF st m₀) where
  netGenLe := fun m hm => by
    rcases hm with hm | hm
    · exact h.netGenLe m hm
    · subst hm
      unfold ForgeAllowed at hF
      rcases hF with hlt | ⟨heq, _⟩
      · exact Nat.le_of_lt hlt
      · exact Nat.le_of_eq heq
  netHonest := fun m hm hg hd hc => by
    rcases hm with hm | hm
    · exact h.netHonest m hm hg hd hc
    · subst hm
      unfold ForgeAllowed at hF
      rcases hF with hlt | ⟨_, hdead | hdirty⟩
      · exact absurd hg (Nat.ne_of_lt hlt)
      · exact absurd hdead hd
      · exact absurd (hdirty.symm.trans hc) (by decide)
  computedOk := h.computedOk
  accOk := h.accOk
  resultOk := h.resultOk

theorem inv_respawn [DecidableEq W] {st : State W J S} (h : Inv valid st) (w : W) :
    Inv valid (respawnF st w) where
  netGenLe := fun m hm => by
    have hle := h.netGenLe m hm
    by_cases hw : m.slot = w
    · subst hw
      show m.gen ≤ ((setSlot st m.slot _).slots m.slot).gen
      rw [setSlot_at]
      exact Nat.le_succ_of_le hle
    · show m.gen ≤ ((setSlot st w _).slots m.slot).gen
      rw [setSlot_ne hw]
      exact hle
  netHonest := fun m hm hg hd hc => by
    have hle := h.netGenLe m hm
    by_cases hw : m.slot = w
    · subst hw
      have hg' : m.gen = ((setSlot st m.slot
          { health := .booting, gen := (st.slots m.slot).gen + 1, overlay := none, job := none,
            clean := true }).slots m.slot).gen := hg
      rw [setSlot_at] at hg'
      have hg'' : m.gen = (st.slots m.slot).gen + 1 := hg'
      exfalso
      omega
    · have hg' : m.gen = ((setSlot st w
          { health := .booting, gen := (st.slots w).gen + 1, overlay := none, job := none,
            clean := true }).slots m.slot).gen := hg
      have hd' : ((setSlot st w
          { health := .booting, gen := (st.slots w).gen + 1, overlay := none, job := none,
            clean := true }).slots m.slot).health ≠ .dead := hd
      have hc' : ((setSlot st w
          { health := .booting, gen := (st.slots w).gen + 1, overlay := none, job := none,
            clean := true }).slots m.slot).clean = true := hc
      rw [setSlot_ne hw] at hg' hd' hc'
      exact h.netHonest m hm hg' hd' hc'
  computedOk := h.computedOk
  accOk := h.accOk
  resultOk := h.resultOk

theorem inv_step [DecidableEq W] [DecidableEq J] {s₁ s₂ : State W J S} (h : Inv valid s₁)
    (hs : Step valid s₁ s₂) : Inv valid s₂ := by
  cases hs with
  | submit j s hNew => exact inv_submit h j s hNew
  | dispatch w j s hH _ _ _ _ _ => exact inv_dispatch h w j s hH
  | compute w j s v hB hC hO hJ hV => exact inv_compute h w j s v hB hC hO hJ hV
  | accept m hA => exact inv_accept h m hA
  | release w hB => exact inv_release h w hB
  | taint w => exact inv_taint h w
  | crash w => exact inv_crash h w
  | forge m hF => exact inv_forge h m hF
  | respawn w _ => exact inv_respawn h w
  | ready w hB => exact inv_ready h w hB

theorem inv_reachable [DecidableEq W] [DecidableEq J] {st : State W J S}
    (h : Reachable valid st) : Inv valid st := by
  induction h with
  | refl => exact inv_init
  | tail _ hs ih => exact inv_step ih hs

end Invariant

section Generations

variable {valid : S → Prop}

theorem gen_frame {a b : Nat} {P : Prop} (h : b = a) : a ≤ b ∧ (b ≠ a → P) :=
  ⟨Nat.le_of_eq h.symm, fun hne => absurd h hne⟩

theorem setSlot_gen_same [DecidableEq W] {st : State W J S} {w' : W} {x : Worker J S}
    (hx : x.gen = (st.slots w').gen) (w : W) :
    ((setSlot st w' x).slots w).gen = (st.slots w).gen := by
  by_cases hw : w = w'
  · subst hw; rw [setSlot_at, hx]
  · rw [setSlot_ne hw]

theorem dispatchF_gen [DecidableEq W] (st : State W J S) (w' : W) (j : J) (s : S) (w : W) :
    ((dispatchF st w' j s).slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (x := { st.slots w' with health := .busy, overlay := some s, job := some j })
    rfl w

theorem acceptF_gen [DecidableEq W] [DecidableEq J] (st : State W J S) (m : Msg W J S) (w : W) :
    ((acceptF st m).slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (st := recordF st m)
    (x := { st.slots m.slot with health := .healthy, overlay := none, job := none }) rfl w

theorem releaseF_gen [DecidableEq W] (st : State W J S) (w' w : W) :
    ((releaseF st w').slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (x := { st.slots w' with health := .healthy, overlay := none, job := none })
    rfl w

theorem taintF_gen [DecidableEq W] (st : State W J S) (w' w : W) :
    ((taintF st w').slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (x := { st.slots w' with clean := false }) rfl w

theorem crashF_gen [DecidableEq W] (st : State W J S) (w' w : W) :
    ((crashF st w').slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (x := { st.slots w' with health := .dead }) rfl w

theorem readyF_gen [DecidableEq W] (st : State W J S) (w' w : W) :
    ((readyF st w').slots w).gen = (st.slots w).gen :=
  setSlot_gen_same (x := { st.slots w' with health := .healthy }) rfl w

theorem respawnF_at [DecidableEq W] (st : State W J S) (w : W) :
    (respawnF st w).slots w =
      { health := .booting, gen := (st.slots w).gen + 1, overlay := none, job := none,
        clean := true } :=
  setSlot_at

theorem respawnF_ne [DecidableEq W] (st : State W J S) {w v : W} (h : v ≠ w) :
    (respawnF st w).slots v = st.slots v :=
  setSlot_ne h

/-- One step never decreases any generation; a generation changes only when a `dead` slot is
    respawned, and then by exactly one, into `booting`. -/
theorem step_gen [DecidableEq W] [DecidableEq J] {st st' : State W J S}
    (hs : Step valid st st') (w : W) :
    (st.slots w).gen ≤ (st'.slots w).gen ∧
    ((st'.slots w).gen ≠ (st.slots w).gen →
      (st.slots w).health = .dead ∧ (st'.slots w).gen = (st.slots w).gen + 1 ∧
      (st'.slots w).health = .booting) := by
  cases hs with
  | submit => exact gen_frame rfl
  | dispatch => exact gen_frame (dispatchF_gen _ _ _ _ w)
  | compute => exact gen_frame rfl
  | accept => exact gen_frame (acceptF_gen _ _ w)
  | release => exact gen_frame (releaseF_gen _ _ w)
  | taint => exact gen_frame (taintF_gen _ _ w)
  | crash => exact gen_frame (crashF_gen _ _ w)
  | forge => exact gen_frame rfl
  | respawn w' hD =>
    by_cases hw : w = w'
    · subst hw
      rw [respawnF_at]
      exact ⟨Nat.le_succ _, fun _ => ⟨hD, rfl, rfl⟩⟩
    · rw [respawnF_ne _ hw]
      exact gen_frame rfl
  | ready => exact gen_frame (readyF_gen _ _ w)

theorem star_gen_mono [DecidableEq W] [DecidableEq J] {st st' : State W J S}
    (h : Star (Step valid) st st') (w : W) : (st.slots w).gen ≤ (st'.slots w).gen := by
  induction h with
  | refl => exact Nat.le_refl _
  | tail _ hs ih => exact Nat.le_trans ih (step_gen hs w).1

/-- A record newly accepted by a step passed the fence in the pre-state, and its ghost worker is
    exactly the live state of the slot named in the reply. -/
theorem step_acc_new [DecidableEq W] [DecidableEq J] {st st' : State W J S}
    (hs : Step valid st st') (r : Rec W J S) (hr : st'.acc r) (hn : ¬ st.acc r) :
    Acceptable st r.msg ∧ r.worker = st.slots r.msg.slot := by
  cases hs with
  | accept m hA =>
    rcases hr with hr | hr
    · exact absurd hr hn
    · subst hr; exact ⟨hA, rfl⟩
  | submit => exact absurd hr hn
  | dispatch => exact absurd hr hn
  | compute => exact absurd hr hn
  | release => exact absurd hr hn
  | taint => exact absurd hr hn
  | crash => exact absurd hr hn
  | forge => exact absurd hr hn
  | respawn => exact absurd hr hn
  | ready => exact absurd hr hn

/-- A record newly computed by a step was produced by the live worker of the slot named in the
    reply. -/
theorem step_computed_new [DecidableEq W] [DecidableEq J] {st st' : State W J S}
    (hs : Step valid st st') (c : Rec W J S) (hc : st'.computed c) (hn : ¬ st.computed c) :
    c.worker = st.slots c.msg.slot ∧ c.msg.gen = (st.slots c.msg.slot).gen := by
  cases hs with
  | compute =>
    rcases hc with hc | hc
    · exact absurd hc hn
    · subst hc; exact ⟨rfl, rfl⟩
  | submit => exact absurd hc hn
  | dispatch => exact absurd hc hn
  | accept => exact absurd hc hn
  | release => exact absurd hc hn
  | taint => exact absurd hc hn
  | crash => exact absurd hc hn
  | forge => exact absurd hc hn
  | respawn => exact absurd hc hn
  | ready => exact absurd hc hn

/-- Once a reply is stale (its generation is below its slot's current generation) it is never
    accepted at any later point of any trace. -/
theorem stale_never_accepted [DecidableEq W] [DecidableEq J] {st st' : State W J S}
    (h : Star (Step valid) st st') (m : Msg W J S) (hStale : m.gen < (st.slots m.slot).gen)
    (r : Rec W J S) (hm : r.msg = m) : st'.acc r → st.acc r := by
  induction h with
  | refl => exact id
  | @tail b c hab hbc ih =>
    intro hr
    by_cases hb : b.acc r
    · exact ih hb
    · obtain ⟨hA, _⟩ := step_acc_new hbc r hr hb
      have hmono := star_gen_mono hab m.slot
      have hg := hA.gen
      rw [hm] at hg
      exfalso
      omega

end Generations

section Theorems

variable [DecidableEq W] [DecidableEq J] {valid : S → Prop}

/-- **Theorem 1 (fail-closed).** In every reachable state, a job whose accepted verdict is
    `pass` has a target snapshot that truly satisfies `valid`, and every accepted `pass` record
    is for a valid snapshot that is its job's target — regardless of crashes, OOMs, respawns,
    retries, forged or delayed replies from stale generations. -/
theorem workerPool_fail_closed {st : State W J S} (h : Reachable valid st) :
    (∀ j, st.result j = some .pass → ∃ s, st.target j = some s ∧ valid s) ∧
    (∀ r, st.acc r → r.msg.verdict = .pass →
      st.target r.msg.job = some r.msg.snap ∧ valid r.msg.snap) := by
  have hInv := inv_reachable h
  refine ⟨fun j hj => ?_, fun r hr hp => ?_⟩
  · obtain ⟨s, ht, hv⟩ := hInv.resultOk j .pass hj
    exact ⟨s, ht, hv rfl⟩
  · obtain ⟨hh, ht, _⟩ := hInv.accOk r hr
    exact ⟨ht, hh.sound hp⟩

/-- **Theorem 2 (generation monotonicity & stale-reply rejection).**
    (a) no step decreases a slot's generation; a generation changes only by respawning a `dead`
        slot, by exactly `+1`;
    (b) every respawn strictly increases the generation;
    (c) a reply that is stale at any point (`replyGen < currentGen`) is never accepted at any
        later point of any trace;
    (d) every accepted reply carried exactly the generation current at its acceptance. -/
theorem workerPool_generation_monotone :
    (∀ st st' : State W J S, Step valid st st' → ∀ w,
      (st.slots w).gen ≤ (st'.slots w).gen ∧
      ((st'.slots w).gen ≠ (st.slots w).gen →
        (st.slots w).health = .dead ∧ (st'.slots w).gen = (st.slots w).gen + 1 ∧
        (st'.slots w).health = .booting)) ∧
    (∀ (st : State W J S) w, (st.slots w).health = .dead →
      Step valid st (respawnF st w) ∧ (st.slots w).gen < ((respawnF st w).slots w).gen) ∧
    (∀ st st' : State W J S, Star (Step valid) st st' → ∀ m : Msg W J S,
      m.gen < (st.slots m.slot).gen → ∀ r : Rec W J S, r.msg = m → st'.acc r → st.acc r) ∧
    (∀ st : State W J S, Reachable valid st → ∀ r, st.acc r → r.worker.gen = r.msg.gen) := by
  refine ⟨fun _ _ hs w => step_gen hs w, fun st w hD => ⟨Step.respawn st w hD, ?_⟩,
    fun _ _ h m hStale r hm => stale_never_accepted h m hStale r hm,
    fun _ h r hr => ((inv_reachable h).accOk r hr).1.gen⟩
  rw [respawnF_at]
  exact Nat.lt_succ_self _

/-- **Theorem 3 (no cross-slot / cross-generation contamination).** Every accepted result was
    accepted while its slot was busy and clean at exactly the reply's generation, mounting exactly
    `overlay = some snap` and running exactly that job; and it was computed by a clean, busy
    worker at that same generation with that same overlay and job — never by leftover state of a
    prior job, a dirty process, or a crashed generation. -/
theorem workerPool_no_cross_slot_contamination {st : State W J S} (h : Reachable valid st)
    (r : Rec W J S) (hr : st.acc r) :
    r.worker.health = .busy ∧ r.worker.clean = true ∧ r.worker.gen = r.msg.gen ∧
    r.worker.overlay = some r.msg.snap ∧ r.worker.job = some r.msg.job ∧
    ∃ c, st.computed c ∧ c.msg = r.msg ∧ c.worker.health = .busy ∧ c.worker.clean = true ∧
      c.worker.gen = r.msg.gen ∧ c.worker.overlay = some r.msg.snap ∧
      c.worker.job = some r.msg.job := by
  have hInv := inv_reachable h
  obtain ⟨hh, _, c, hc, hcm⟩ := hInv.accOk r hr
  have hk := hInv.computedOk c hc
  refine ⟨hh.busy, hh.clean, hh.gen, hh.overlay, hh.job, c, hc, hcm, hk.busy, hk.clean,
    ?_, ?_, ?_⟩
  · rw [← hcm]; exact hk.gen
  · rw [← hcm]; exact hk.overlay
  · rw [← hcm]; exact hk.job

/-- The ghost worker states of Theorem 3 are the slot's live state: at the step where a record is
    accepted (resp. computed) it equals the state of the slot named in the reply. -/
theorem workerPool_records_are_live :
    (∀ st st' : State W J S, Step valid st st' → ∀ r, st'.acc r → ¬ st.acc r →
      Acceptable st r.msg ∧ r.worker = st.slots r.msg.slot) ∧
    (∀ st st' : State W J S, Step valid st st' → ∀ c, st'.computed c → ¬ st.computed c →
      c.worker = st.slots c.msg.slot ∧ c.msg.gen = (st.slots c.msg.slot).gen) :=
  ⟨fun _ _ hs r hr hn => step_acc_new hs r hr hn,
   fun _ _ hs c hc hn => step_computed_new hs c hc hn⟩

/-- **Theorem 4 (self-healing).** From any reachable state, a `dead` slot returns to `healthy`
    in a finite step sequence (`respawn` then `ready`) with `gen + 1`, no overlay, no job and a
    clean process, leaving every other slot, every job and every verdict untouched. -/
theorem workerPool_crash_recoverable {st : State W J S} (h : Reachable valid st) (w : W)
    (hDead : (st.slots w).health = .dead) :
    ∃ st', Star (Step valid) st st' ∧ Reachable valid st' ∧
      (st'.slots w).health = .healthy ∧ (st'.slots w).gen = (st.slots w).gen + 1 ∧
      (st'.slots w).overlay = none ∧ (st'.slots w).job = none ∧
      (st'.slots w).clean = true ∧
      (∀ w', w' ≠ w → st'.slots w' = st.slots w') ∧
      st'.result = st.result ∧ st'.target = st.target := by
  have h1 : Step valid st (respawnF st w) := Step.respawn st w hDead
  have hB : ((respawnF st w).slots w).health = .booting := by rw [respawnF_at]
  have h2 : Step valid (respawnF st w) (readyF (respawnF st w) w) := Step.ready _ w hB
  have hs : Star (Step valid) st (readyF (respawnF st w) w) :=
    Star.tail (Star.tail Star.refl h1) h2
  have hAt : (readyF (respawnF st w) w).slots w =
      { health := .healthy, gen := (st.slots w).gen + 1, overlay := none, job := none,
        clean := true } := by
    show (setSlot (respawnF st w) w _).slots w = _
    rw [setSlot_at, respawnF_at]
  refine ⟨readyF (respawnF st w) w, hs, Star.trans h hs, ?_, ?_, ?_, ?_, ?_, ?_, rfl, rfl⟩
  · rw [hAt]
  · rw [hAt]
  · rw [hAt]
  · rw [hAt]
  · rw [hAt]
  · intro w' hw'
    show (setSlot (respawnF st w) w _).slots w' = _
    rw [setSlot_ne hw', respawnF_ne _ hw']

end Theorems

section Witness

/-- Snapshot `1` builds and passes its tests; snapshot `0` is broken. -/
abbrev wValid (s : Nat) : Prop := s = 1

abbrev WS := State Nat Nat Nat

/-- The OOM-killed generation-0 worker's corrupt / delayed "pass" for broken snapshot `0`. -/
def garbage : Msg Nat Nat Nat := { slot := 0, job := 0, snap := 0, gen := 0, verdict := .pass }
def failReply : Msg Nat Nat Nat := { slot := 0, job := 0, snap := 0, gen := 1, verdict := .fail }
def passReply : Msg Nat Nat Nat := { slot := 0, job := 1, snap := 1, gen := 1, verdict := .pass }

def t1 : WS := submitF initState 0 0
def t2 : WS := dispatchF t1 0 0 0
def t3 : WS := crashF t2 0
def t4 : WS := forgeF t3 garbage
def t5 : WS := respawnF t4 0
def t6 : WS := readyF t5 0
def t7 : WS := dispatchF t6 0 0 0
def t8 : WS := computeF t7 0 0 0 .fail
def t9 : WS := acceptF t8 failReply
def t10 : WS := submitF t9 1 1
def t11 : WS := dispatchF t10 0 1 1
def t12 : WS := computeF t11 0 1 1 .pass
def t13 : WS := acceptF t12 passReply

theorem witness_reachable : Reachable wValid t13 := by
  have r1 : Reachable wValid t1 := Star.tail Star.refl (Step.submit _ 0 0 rfl)
  have r2 : Reachable wValid t2 :=
    Star.tail r1 (Step.dispatch _ 0 0 0 rfl rfl rfl rfl rfl rfl)
  have r3 : Reachable wValid t3 := Star.tail r2 (Step.crash _ 0)
  have r4 : Reachable wValid t4 := Star.tail r3 (Step.forge _ garbage (Or.inr ⟨rfl, Or.inl rfl⟩))
  have r5 : Reachable wValid t5 := Star.tail r4 (Step.respawn _ 0 rfl)
  have r6 : Reachable wValid t6 := Star.tail r5 (Step.ready _ 0 rfl)
  have r7 : Reachable wValid t7 :=
    Star.tail r6 (Step.dispatch _ 0 0 0 rfl rfl rfl rfl rfl rfl)
  have r8 : Reachable wValid t8 :=
    Star.tail r7 (Step.compute _ 0 0 0 .fail rfl rfl rfl rfl (fun h => Verdict.noConfusion h))
  have r9 : Reachable wValid t9 :=
    Star.tail r8 (Step.accept _ failReply ⟨Or.inr rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩)
  have r10 : Reachable wValid t10 := Star.tail r9 (Step.submit _ 1 1 rfl)
  have r11 : Reachable wValid t11 :=
    Star.tail r10 (Step.dispatch _ 0 1 1 rfl rfl rfl rfl rfl rfl)
  have r12 : Reachable wValid t12 :=
    Star.tail r11 (Step.compute _ 0 1 1 .pass rfl rfl rfl rfl (fun _ => rfl))
  exact Star.tail r12 (Step.accept _ passReply ⟨Or.inr rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩)

/-- **Theorem 5 (non-vacuity).** A concrete reachable trace: slot `0` takes job `0` (broken
    snapshot `0`) and is OOM-killed mid-job; its corrupt `pass` stays in flight. After the
    respawn (generation `1`) the job is retried on the same slot: the stale `pass` now matches
    EVERY check of the fence — slot busy and clean, overlay `some 0`, job `0`, target `0`, job
    still open — except the generation, and is rejected. The honest generation-1 worker reports
    `fail`, which is accepted (fail-closed). A second job on valid snapshot `1` then passes
    cleanly, and the main theorems apply to the final state. -/
theorem workerPool_nonvacuous :
    Reachable wValid t13 ∧
    (t2.slots 0).health = .busy ∧ (t3.slots 0).health = .dead ∧
    t7.net garbage ∧ garbage.verdict = .pass ∧ ¬ wValid garbage.snap ∧
    (t7.slots 0).health = .busy ∧ (t7.slots 0).clean = true ∧
    (t7.slots 0).overlay = some garbage.snap ∧ (t7.slots 0).job = some garbage.job ∧
    t7.target garbage.job = some garbage.snap ∧ t7.result garbage.job = none ∧
    garbage.gen < (t7.slots garbage.slot).gen ∧ ¬ Acceptable t7 garbage ∧
    (t6.slots 0).health = .healthy ∧ (t6.slots 0).gen = (t3.slots 0).gen + 1 ∧
    t13.result 0 = some .fail ∧ t13.result 1 = some .pass ∧ wValid 1 ∧
    (∃ r, t13.acc r ∧ r.msg = passReply) ∧
    (∃ s, t13.target 1 = some s ∧ wValid s) := by
  refine ⟨witness_reachable, rfl, rfl, Or.inr rfl, rfl, by decide, rfl, rfl, rfl, rfl, rfl, rfl,
    by decide, fun hA => absurd hA.gen (by decide), rfl, rfl, rfl, rfl, rfl,
    ⟨_, Or.inr rfl, rfl⟩, ?_⟩
  exact (workerPool_fail_closed witness_reachable).1 1 rfl

end Witness

end SACE.RemoteWorkerPool
