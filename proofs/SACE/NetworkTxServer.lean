/-!
# SACE.NetworkTxServer — Unbounded Proofs for the Networked Transaction Server (Model 17)

Matches Model 17 (the `crates/sace-server` lease-backed transaction store, idempotency cache,
lock-free Phase-1 / serialized Phase-2 commit pipeline, failed-commit survival and
read-your-own-staged-tx views). The bounded model checks a handful of agents, keys, symbols and
ticks; the theorems here hold for ALL agent, key, transaction-id, symbol, value, snapshot, request,
result, history and operation types, ALL lease durations, ALL clocks, ALL dependency graphs and
validators (any repository size), ALL interleavings of any number of concurrent workers and ALL
traces of any length. Lean 4 core only (no Mathlib), no unproved goals, no custom axioms.

1. **Lease expiry & reaper pin safety.**
   `expired_tx_cannot_commit` — along EVERY trace, once an active transaction has
   `now ≥ lease_expires_at` it can never reach `committed` (heartbeats cannot revive it, the clock
   is monotone); every logged commit happened strictly before its lease expired.
   `lease_reaper_releases_all_expired_pins` — after a reaper pass every snapshot pin belongs to a
   live, unexpired, active transaction (no dead VM can wedge GC), the reaper keeps every live pin,
   and GC roots are exactly the live transactions' snapshots.
   `counter_witness_reaper_pin_leak` — a reaper that aborts the expired transaction but forgets its
   pin leaves GC pinned by a dead transaction.
   `counter_witness_commit_without_lease_check` — a commit path that skips the lease check commits
   an expired transaction.
2. **Idempotent retry exact-once.**
   `idempotent_retry_exact_once` — `n + 1` retries of `(agent, key)` leave store / history / cache
   identical to ONE execution and return the same cached result every time; a retry carrying a
   different payload is still answered from the cache; along ANY interleaved request stream each
   `(agent, key)` is executed exactly once (`count = 1`) iff it was requested and every response
   for that key equals the single cached result.
   `counter_witness_unkeyed_retry_duplicates` — without the key cache two retries double-apply.
3. **Lock-free parallel Phase 1 + serialized Phase 2 CAS.**
   `phase2_cas_sound` / `parallel_phase1_cas_phase2_sound` — if Phase 1 validated `(tx, base)` on
   every symbol the transaction writes or impacts, and the Phase-2 CAS verifies that no symbol in
   `tx.deps ∪ impacted(tx.writes) ∪ deps(impacted)` changed between `base` and `HEAD`, applying
   `tx` to a valid `HEAD` yields a valid `HEAD` — for every repository (any symbol type, any
   dependency graph, any local validator) and every serialized queue of results produced by any
   number of lock-free workers against arbitrary (even stale) bases.
   `counter_witness_phase2_skip_drift_check` — skipping the drift check lands a call to a symbol
   that a concurrent commit removed. `counter_witness_cas_without_impacted_deps` — checking only
   `tx.deps ∪ impacted` (not the impacted symbols' own deps) is unsound.
4. **Tx survival on failed commit.**
   `failed_commit_preserves_tx_and_pin` — a rejected commit returns the server state unchanged
   (active transactions, staged ops, snapshot pins, HEAD), other agents' operations never touch
   the transaction, and a later fix + retry commits cleanly (HEAD = staged ++ fix applied, the
   transaction and exactly its pins released, everyone else untouched).
   `counter_witness_failed_commit_drops_tx` — dropping the transaction on rejection makes the fix
   and the retry fail with `unknownTx`.
5. **Read-your-own-staged-tx equivalence & isolation.**
   `staged_read_equiv_overlay` — in every reachable state the incrementally maintained transaction
   view equals `overlay(base, tx.staged)` on every symbol and every container.
   `uncommitted_isolation` — `read(main)` (symbols and containers) is invariant under every finite
   sequence of uncommitted operations by any transactions, and staging in one transaction never
   changes another transaction's view.
   `counter_witness_staged_read_leaks_to_main` — a write-through staging path leaks an uncommitted
   write to `read(main)`.
-/

namespace SACE.NetworkTxServer

/-! ## Point update -/

def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- Reflexive-transitive closure of a step relation. -/
inductive Star {σ : Type} (R : σ → σ → Prop) : σ → σ → Prop where
  | refl (s : σ) : Star R s s
  | tail {s t u : σ} : Star R s t → R t u → Star R s u

theorem Star.induct_inv {σ : Type} {R : σ → σ → Prop} (P : σ → Prop)
    (hstep : ∀ s t, R s t → P s → P t) : ∀ {s t}, Star R s t → P s → P t := by
  intro s t h
  induction h with
  | refl => exact id
  | tail _ hr ih => exact fun hp => hstep _ _ hr (ih hp)

/-! ## 1. Lease expiry & reaper pin safety -/

section Lease

variable {T B : Type} [DecidableEq T]

inductive Status where
  | idle | active | committed | aborted
  deriving DecidableEq, Repr

/-- Lease-backed transaction table: clock, per-tx status and `lease_expires_at`, the snapshot pins
    `(tx, snapshot)` that GC treats as roots, and the commit log `(tx, now, lease_expires_at)`. -/
structure LSt (T B : Type) where
  now : Nat
  status : T → Status
  lease : T → Nat
  pins : List (T × B)
  log : List (T × Nat × Nat)

/-- `t` is active and its lease has expired (`now ≥ lease_expires_at`). -/
def expired (s : LSt T B) (t : T) : Bool :=
  s.status t == .active && decide (s.lease t ≤ s.now)

/-- The lease reaper: abort every expired active tx and drop every pin it holds. -/
def reap (s : LSt T B) : LSt T B :=
  { s with
    status := fun t => if expired s t then .aborted else s.status t
    pins := s.pins.filter (fun p => !expired s p.1) }

/-- BUG 1: the reaper aborts the expired tx but leaves its pin behind. -/
def reapLeaky (s : LSt T B) : LSt T B :=
  { s with status := fun t => if expired s t then .aborted else s.status t }

def releasePins (pins : List (T × B)) (t : T) : List (T × B) :=
  pins.filter (fun p => !(p.1 == t))

/-- Server transitions for lease duration `d`. Every transition is available to any agent at any
    time; the reaper and clock ticks interleave arbitrarily. `reaper` is the reaper used. -/
inductive LStep (d : Nat) (reaper : LSt T B → LSt T B) : LSt T B → LSt T B → Prop where
  | tick (s : LSt T B) : LStep d reaper s { s with now := s.now + 1 }
  | begin (s : LSt T B) (t : T) (b : B) : s.status t = .idle →
      LStep d reaper s { s with status := upd s.status t .active, lease := upd s.lease t (s.now + d),
                                pins := (t, b) :: s.pins }
  | renew (s : LSt T B) (t : T) : s.status t = .active → s.now < s.lease t →
      LStep d reaper s { s with lease := upd s.lease t (s.now + d) }
  | commit (s : LSt T B) (t : T) : s.status t = .active → s.now < s.lease t →
      LStep d reaper s { s with status := upd s.status t .committed, pins := releasePins s.pins t,
                                log := (t, s.now, s.lease t) :: s.log }
  | abort (s : LSt T B) (t : T) : s.status t = .active →
      LStep d reaper s { s with status := upd s.status t .aborted, pins := releasePins s.pins t }
  | reap (s : LSt T B) : LStep d reaper s (reaper s)

/-- BUG 1b: a commit path that never consults the lease. -/
inductive LStepNoLease (d : Nat) : LSt T B → LSt T B → Prop where
  | begin (s : LSt T B) (t : T) (b : B) : s.status t = .idle →
      LStepNoLease d s { s with status := upd s.status t .active, lease := upd s.lease t (s.now + d),
                                pins := (t, b) :: s.pins }
  | tick (s : LSt T B) : LStepNoLease d s { s with now := s.now + 1 }
  | commit (s : LSt T B) (t : T) : s.status t = .active →
      LStepNoLease d s { s with status := upd s.status t .committed, pins := releasePins s.pins t,
                                log := (t, s.now, s.lease t) :: s.log }

def lInit : LSt T B := { now := 0, status := fun _ => .idle, lease := fun _ => 0, pins := [], log := [] }

theorem mem_releasePins {pins : List (T × B)} {t : T} {p : T × B} :
    p ∈ releasePins pins t ↔ p ∈ pins ∧ p.1 ≠ t := by
  simp [releasePins]

/-- "Dead or doomed": `t` is active with an expired lease, or already aborted. -/
def Doomed (s : LSt T B) (t : T) : Prop :=
  (s.status t = .active ∧ s.lease t ≤ s.now) ∨ s.status t = .aborted

theorem doomed_step (d : Nat) (t : T) :
    ∀ s s', LStep d (reap : LSt T B → LSt T B) s s' → Doomed s t → Doomed s' t := by
  intro s s' h hd
  cases h with
  | tick =>
      rcases hd with ⟨h1, h2⟩ | h1
      · exact Or.inl ⟨h1, Nat.le_succ_of_le h2⟩
      · exact Or.inr h1
  | begin t' b hi =>
      by_cases ht : t = t'
      · subst ht; rcases hd with ⟨h1, _⟩ | h1 <;> simp_all
      · simp only [Doomed, upd_other _ _ ht]; exact hd
  | renew t' ha hl =>
      by_cases ht : t = t'
      · subst ht; rcases hd with ⟨_, h2⟩ | h1
        · exact absurd hl (Nat.not_lt.mpr h2)
        · simp_all
      · simp only [Doomed, upd_other _ _ ht]; exact hd
  | commit t' ha hl =>
      by_cases ht : t = t'
      · subst ht; rcases hd with ⟨_, h2⟩ | h1
        · exact absurd hl (Nat.not_lt.mpr h2)
        · simp_all
      · simp only [Doomed, upd_other _ _ ht]; exact hd
  | abort t' ha =>
      by_cases ht : t = t'
      · subst ht; exact Or.inr (upd_same _ _ _)
      · simp only [Doomed, upd_other _ _ ht]; exact hd
  | reap =>
      rcases hd with ⟨h1, h2⟩ | h1
      · right; simp [reap, expired, h1, h2]
      · right; simp [reap, expired, h1]

/-- Commit-log invariant: every logged commit happened strictly before its lease expired. -/
theorem log_step (d : Nat) :
    ∀ s s', LStep d (reap : LSt T B → LSt T B) s s' →
      (∀ e ∈ s.log, e.2.1 < e.2.2) → (∀ e ∈ s'.log, e.2.1 < e.2.2) := by
  intro s s' h hl
  cases h with
  | commit t ha hlt =>
      intro e he
      simp only [List.mem_cons] at he
      rcases he with rfl | he
      · exact hlt
      · exact hl e he
  | tick | begin | renew | abort | reap => exact hl

/-- **Theorem 1a (Expired Tx Cannot Commit):** for EVERY lease duration and EVERY trace (any
    number of ticks, heartbeats, begins, commits, aborts and reaper passes in any order), a
    transaction that is active with `now ≥ lease_expires_at` in some state is NEVER `committed` in
    any later state; in particular no single step commits it, and every commit recorded along a
    trace from the initial state happened strictly before its lease expired. -/
theorem expired_tx_cannot_commit (d : Nat) :
    (∀ (s s' : LSt T B) (t : T), Star (LStep d reap) s s' →
        s.status t = .active → s.lease t ≤ s.now → s'.status t ≠ .committed) ∧
    (∀ (s s' : LSt T B) (t : T), LStep d reap s s' →
        s.status t = .active → s.lease t ≤ s.now → s'.status t ≠ .committed) ∧
    (∀ (s : LSt T B), Star (LStep d reap) lInit s → ∀ e ∈ s.log, e.2.1 < e.2.2) := by
  have hmain : ∀ (s s' : LSt T B) (t : T), Star (LStep d reap) s s' →
      s.status t = .active → s.lease t ≤ s.now → s'.status t ≠ .committed := by
    intro s s' t hs ha hl
    have hd : Doomed s' t := Star.induct_inv (Doomed · t) (doomed_step d t) hs (Or.inl ⟨ha, hl⟩)
    rcases hd with ⟨h, _⟩ | h <;> rw [h] <;> decide
  refine ⟨hmain, fun s s' t h => hmain s s' t (.tail (.refl s) h), ?_⟩
  intro s hs
  exact Star.induct_inv (fun s => ∀ e ∈ s.log, e.2.1 < e.2.2) (log_step d) hs (by simp [lInit])

/-- Pin invariant: every pin belongs to an active transaction. -/
def PinsActive (s : LSt T B) : Prop := ∀ p ∈ s.pins, s.status p.1 = .active

theorem pinsActive_step (d : Nat) :
    ∀ s s', LStep d (reap : LSt T B → LSt T B) s s' → PinsActive s → PinsActive s' := by
  intro s s' h hp
  cases h with
  | tick => exact hp
  | begin t b hi =>
      intro p hm
      simp only [List.mem_cons] at hm
      rcases hm with rfl | hm
      · exact upd_same _ _ _
      · have hpa := hp p hm
        have hne : p.1 ≠ t := fun he => by rw [he, hi] at hpa; cases hpa
        show upd s.status t .active p.1 = .active
        rw [upd_other _ _ hne]; exact hpa
  | renew => exact hp
  | commit t _ _ =>
      intro p hm
      rw [mem_releasePins] at hm
      show upd s.status t .committed p.1 = .active
      rw [upd_other _ _ hm.2]; exact hp p hm.1
  | abort t _ =>
      intro p hm
      rw [mem_releasePins] at hm
      show upd s.status t .aborted p.1 = .active
      rw [upd_other _ _ hm.2]; exact hp p hm.1
  | reap =>
      intro p hm
      simp only [reap, List.mem_filter, Bool.not_eq_true'] at hm
      simp only [reap, hm.2]
      exact hp p hm.1

/-- **Theorem 1b (Lease Reaper Releases All Expired Pins):** in EVERY state reachable from the
    initial state (any lease duration, any trace), after a reaper pass every snapshot pin belongs
    to a live, active transaction whose lease has NOT expired; no expired transaction keeps any
    pin; the reaper keeps every pin of a live unexpired transaction; and the GC root set (pinned
    snapshots) is exactly the set of snapshots pinned by live unexpired transactions. -/
theorem lease_reaper_releases_all_expired_pins (d : Nat) (s : LSt T B)
    (hs : Star (LStep d reap) lInit s) :
    (∀ p ∈ (reap s).pins, (reap s).status p.1 = .active ∧ s.now < s.lease p.1) ∧
    (∀ t b, s.status t = .active → s.lease t ≤ s.now → (t, b) ∉ (reap s).pins) ∧
    (∀ p ∈ s.pins, s.now < s.lease p.1 → p ∈ (reap s).pins) ∧
    (∀ b, b ∈ (reap s).pins.map Prod.snd ↔
      ∃ t, (t, b) ∈ s.pins ∧ s.status t = .active ∧ s.now < s.lease t) := by
  have hinv : PinsActive s := Star.induct_inv PinsActive (pinsActive_step d) hs (by simp [PinsActive, lInit])
  have hmem : ∀ p, p ∈ (reap s).pins ↔ p ∈ s.pins ∧ s.now < s.lease p.1 := by
    intro p
    show p ∈ s.pins.filter _ ↔ _
    rw [List.mem_filter]
    constructor
    · rintro ⟨h1, h2⟩
      refine ⟨h1, ?_⟩
      simp [expired, hinv p h1] at h2
      omega
    · rintro ⟨h1, h2⟩
      refine ⟨h1, ?_⟩
      simp [expired, hinv p h1]
      omega
  have hst : ∀ p ∈ (reap s).pins, (reap s).status p.1 = .active := by
    intro p hm
    have hm' := (hmem p).1 hm
    simp [reap, expired, hinv p hm'.1, Nat.not_le.mpr hm'.2]
  refine ⟨fun p hm => ⟨hst p hm, ((hmem p).1 hm).2⟩, ?_, fun p hp hl => (hmem p).2 ⟨hp, hl⟩, ?_⟩
  · intro t b _ hl hm
    exact Nat.not_lt.mpr hl ((hmem (t, b)).1 hm).2
  · intro b
    simp only [List.mem_map]
    constructor
    · rintro ⟨⟨t, b'⟩, hm, rfl⟩
      have := (hmem _).1 hm
      exact ⟨t, this.1, hinv _ this.1, this.2⟩
    · rintro ⟨t, hm, _, hl⟩
      exact ⟨(t, b), (hmem _).2 ⟨hm, hl⟩, rfl⟩

def cwBegun : LSt Nat Nat :=
  { now := 0, status := upd (fun _ => .idle) 0 .active, lease := upd (fun _ => 0) 0 1,
    pins := [(0, 7)], log := [] }

def cwTicked (n : Nat) : LSt Nat Nat := { cwBegun with now := n }

theorem cwTicked_reach (R : LSt Nat Nat → LSt Nat Nat → Prop)
    (hb : R lInit cwBegun) (ht : ∀ n, R (cwTicked n) (cwTicked (n + 1))) :
    ∀ n, Star R lInit (cwTicked n) := by
  intro n
  induction n with
  | zero => exact .tail (.refl _) hb
  | succ n ih => exact .tail ih (ht n)

/-- **Theorem 1c (Counter-witness: Leaky Reaper Wedges GC):** VM `0` begins a tx pinning snapshot
    `7` with a 1-tick lease and dies; the clock passes the lease and a reaper that aborts but keeps
    pins leaves snapshot `7` pinned by an ABORTED transaction — a GC root forever. The correct
    reaper releases it from the very same state. -/
theorem counter_witness_reaper_pin_leak :
    ∃ s : LSt Nat Nat, Star (LStep 1 reapLeaky) lInit s ∧
      ∃ p ∈ s.pins, s.status p.1 ≠ .active ∧
      (reap (cwTicked 1)).pins = [] := by
  have hr := cwTicked_reach (LStep 1 reapLeaky) (.begin lInit 0 7 rfl) (fun n => .tick (cwTicked n)) 1
  refine ⟨reapLeaky (cwTicked 1), .tail hr (.reap _), (0, 7), by simp [reapLeaky, cwTicked, cwBegun], ?_, ?_⟩
  · simp [reapLeaky, expired, cwTicked, cwBegun, upd]
  · simp [reap, expired, cwTicked, cwBegun, upd]

/-- **Theorem 1d (Counter-witness: Commit Without Lease Check):** without the lease check, a
    transaction with a 1-tick lease commits two ticks after it began (the log records a commit at
    `now = 2 ≥ lease_expires_at = 1`). -/
theorem counter_witness_commit_without_lease_check :
    ∃ s : LSt Nat Nat, Star (LStepNoLease 1) lInit s ∧ s.status 0 = .committed ∧
      ∃ e ∈ s.log, e.2.2 ≤ e.2.1 := by
  have hr := cwTicked_reach (LStepNoLease 1) (.begin lInit 0 7 rfl) (fun n => .tick (cwTicked n)) 2
  refine ⟨_, .tail hr (.commit (cwTicked 2) 0 (by simp [cwTicked, cwBegun])), by simp,
    (0, 2, 1), by simp [cwTicked, cwBegun], by decide⟩

end Lease

/-! ## 2. Idempotent retry exact-once -/

section Idem

variable {A K Q R St H : Type} [DecidableEq A] [DecidableEq K]

/-- Server state seen by the idempotency layer: the repository store, the commit / op history,
    the `(agent, key) ↦ result` cache, and the log of keys whose handler actually executed. -/
structure Srv (A K R St H : Type) where
  store : St
  hist : List H
  cache : A × K → Option R
  execLog : List (A × K)

/-- Handle one keyed request: a cache hit returns the cached result and changes NOTHING; a miss runs
    the (arbitrary) handler `exec`, appends its history, and caches the result under `(a, k)`. -/
def handle (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K) (q : Q) :
    Srv A K R St H × R :=
  match s.cache (a, k) with
  | some r => (s, r)
  | none =>
      let o := exec s.store q
      ({ store := o.1, hist := s.hist ++ o.2.2, cache := upd s.cache (a, k) (some o.2.1),
         execLog := (a, k) :: s.execLog }, o.2.1)

/-- `n` client retries of the same `(agent, key, request)`; returns the final state and every
    response the client saw. -/
def retryN (exec : St → Q → St × R × List H) (a : A) (k : K) (q : Q) :
    Nat → Srv A K R St H → Srv A K R St H × List R
  | 0, s => (s, [])
  | n + 1, s =>
      let p := handle exec s a k q
      let r := retryN exec a k q n p.1
      (r.1, p.2 :: r.2)

/-- An arbitrary interleaved request stream from any number of agents. -/
def runAll (exec : St → Q → St × R × List H) :
    Srv A K R St H → List (A × K × Q) → Srv A K R St H × List R
  | s, [] => (s, [])
  | s, (a, k, q) :: rest =>
      let p := handle exec s a k q
      let r := runAll exec p.1 rest
      (r.1, p.2 :: r.2)

def srv0 (st : St) : Srv A K R St H := { store := st, hist := [], cache := fun _ => none, execLog := [] }

def reqKey (r : A × K × Q) : A × K := (r.1, r.2.1)

theorem handle_cached (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K)
    (q : Q) {r : R} (h : s.cache (a, k) = some r) : handle exec s a k q = (s, r) := by
  simp [handle, h]

theorem handle_caches (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K)
    (q : Q) : (handle exec s a k q).1.cache (a, k) = some (handle exec s a k q).2 := by
  unfold handle
  split
  · next r h => exact h
  · exact upd_same _ _ _

theorem handle_idem (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K)
    (q q' : Q) : handle exec (handle exec s a k q).1 a k q' = handle exec s a k q := by
  rw [handle_cached exec _ a k q' (handle_caches exec s a k q)]

theorem handle_mono (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K)
    (q : Q) {ak : A × K} {r : R} (h : s.cache ak = some r) :
    (handle exec s a k q).1.cache ak = some r := by
  unfold handle
  split
  · exact h
  · next hn =>
      have hne : ak ≠ (a, k) := fun he => by rw [he, hn] at h; cases h
      show upd s.cache (a, k) _ ak = some r
      rw [upd_other _ _ hne]; exact h

/-- Bookkeeping invariant: a key was executed iff it is cached, and never twice. -/
def SrvInv (s : Srv A K R St H) : Prop :=
  (∀ ak, ak ∈ s.execLog ↔ (s.cache ak).isSome) ∧ s.execLog.Nodup

theorem handle_inv (exec : St → Q → St × R × List H) (s : Srv A K R St H) (a : A) (k : K)
    (q : Q) (hi : SrvInv s) :
    SrvInv (handle exec s a k q).1 ∧
      ∀ ak, ak ∈ (handle exec s a k q).1.execLog ↔ ak ∈ s.execLog ∨ ak = (a, k) := by
  unfold handle
  split
  · next r h =>
      refine ⟨hi, fun ak => ⟨Or.inl, ?_⟩⟩
      rintro (h' | rfl)
      · exact h'
      · exact (hi.1 _).2 (by simp [h])
  · next hn =>
      have hnot : (a, k) ∉ s.execLog := fun hm => by have := (hi.1 _).1 hm; simp [hn] at this
      refine ⟨⟨fun ak => ?_, List.nodup_cons.2 ⟨hnot, hi.2⟩⟩, fun ak => ?_⟩
      · show ak ∈ (a, k) :: s.execLog ↔ (upd s.cache (a, k) _ ak).isSome
        by_cases he : ak = (a, k)
        · subst he; simp
        · rw [upd_other _ _ he, List.mem_cons, ← hi.1 ak]; simp [he]
      · show ak ∈ (a, k) :: s.execLog ↔ _
        rw [List.mem_cons]; exact Or.comm

theorem runAll_spec (exec : St → Q → St × R × List H) :
    ∀ (reqs : List (A × K × Q)) (s : Srv A K R St H), SrvInv s →
      SrvInv (runAll exec s reqs).1 ∧
      (∀ ak, ak ∈ (runAll exec s reqs).1.execLog ↔ ak ∈ s.execLog ∨ ak ∈ reqs.map reqKey) ∧
      (∀ ak r, s.cache ak = some r → (runAll exec s reqs).1.cache ak = some r) ∧
      (∀ x ∈ reqs.zip (runAll exec s reqs).2, (runAll exec s reqs).1.cache (reqKey x.1) = some x.2) := by
  intro reqs
  induction reqs with
  | nil => intro s hi; simp [runAll, hi]
  | cons rq rest ih =>
      intro s hi
      obtain ⟨a, k, q⟩ := rq
      obtain ⟨hi1, hmem1⟩ := handle_inv exec s a k q hi
      obtain ⟨h1, h2, h3, h4⟩ := ih (handle exec s a k q).1 hi1
      refine ⟨h1, fun ak => ?_, fun ak r h => h3 ak r (handle_mono exec s a k q h), ?_⟩
      · show ak ∈ (runAll exec (handle exec s a k q).1 rest).1.execLog ↔ _
        rw [h2, hmem1]
        simp only [List.map_cons, List.mem_cons, reqKey]
        constructor
        · rintro ((h | h) | h)
          · exact Or.inl h
          · exact Or.inr (Or.inl h)
          · exact Or.inr (Or.inr h)
        · rintro (h | h | h)
          · exact Or.inl (Or.inl h)
          · exact Or.inl (Or.inr h)
          · exact Or.inr h
      · intro x hx
        show (runAll exec (handle exec s a k q).1 rest).1.cache (reqKey x.1) = some x.2
        have hx' : x ∈ ((a, k, q) :: rest).zip
            ((handle exec s a k q).2 :: (runAll exec (handle exec s a k q).1 rest).2) := hx
        simp only [List.zip_cons_cons, List.mem_cons] at hx'
        rcases hx' with rfl | hx'
        · exact h3 _ _ (handle_caches exec s a k q)
        · exact h4 x hx'

/-- **Theorem 2a (Idempotent Retry Exact-Once):** for EVERY handler `exec` (any store, request,
    result and history types):
    * `n + 1` retries of the same `(agent, key)` leave store, history and cache IDENTICAL to a
      single execution and every retry returns exactly the first result, for EVERY `n`;
    * a retry is answered from the cache even if its payload differs, without touching state;
    * along EVERY interleaved request stream from any number of agents, starting from an empty
      cache, each `(agent, key)` is executed exactly once if it was requested (never otherwise),
      and EVERY response for that key equals the single cached result. -/
theorem idempotent_retry_exact_once (exec : St → Q → St × R × List H) :
    (∀ (n : Nat) (s : Srv A K R St H) (a : A) (k : K) (q : Q),
        retryN exec a k q (n + 1) s =
          ((handle exec s a k q).1, List.replicate (n + 1) (handle exec s a k q).2)) ∧
    (∀ (s : Srv A K R St H) (a : A) (k : K) (q q' : Q),
        handle exec (handle exec s a k q).1 a k q' = handle exec s a k q) ∧
    (∀ (st : St) (reqs : List (A × K × Q)) (ak : A × K),
        (runAll exec (srv0 (H := H) st) reqs).1.execLog.count ak =
          if ak ∈ reqs.map reqKey then 1 else 0) ∧
    (∀ (st : St) (reqs : List (A × K × Q)),
        ∀ x ∈ reqs.zip (runAll exec (srv0 (H := H) st) reqs).2,
          (runAll exec (srv0 st) reqs).1.cache (reqKey x.1) = some x.2) := by
  have h0 : ∀ st : St, SrvInv (srv0 (A := A) (K := K) (R := R) (H := H) st) :=
    fun _ => ⟨fun _ => by simp [srv0], List.nodup_nil⟩
  refine ⟨?_, handle_idem exec, ?_, fun st reqs => (runAll_spec exec reqs _ (h0 st)).2.2.2⟩
  · intro n
    induction n with
    | zero => intro s a k q; rfl
    | succ n ih =>
        intro s a k q
        have e : retryN exec a k q (n + 2) s =
            ((retryN exec a k q (n + 1) (handle exec s a k q).1).1,
              (handle exec s a k q).2 :: (retryN exec a k q (n + 1) (handle exec s a k q).1).2) := rfl
        rw [e, ih, handle_idem]
        rfl
  · intro st reqs ak
    obtain ⟨hi, hm, _, _⟩ := runAll_spec exec reqs _ (h0 st)
    have hk : ak ∈ (runAll exec (srv0 (H := H) st) reqs).1.execLog ↔ ak ∈ reqs.map reqKey := by
      rw [hm ak]; simp [srv0]
    rw [hi.2.count]
    simp only [hk]

/-- **Theorem 2b (Counter-witness: Unkeyed Retry Duplicates):** a handler that appends to the
    history and bumps the store; two unkeyed retries (lost-ACK resend) apply it twice, while two
    keyed retries apply it once and return the same result. -/
def bump (n : Nat) (_ : Unit) : Nat × Nat × List Nat := (n + 1, n + 1, [n])

def handleUnkeyed (exec : St → Q → St × R × List H) (s : Srv A K R St H) (q : Q) :
    Srv A K R St H × R :=
  let o := exec s.store q
  ({ s with store := o.1, hist := s.hist ++ o.2.2 }, o.2.1)

theorem counter_witness_unkeyed_retry_duplicates :
    let s0 : Srv Nat Nat Nat Nat Nat := srv0 0
    let u1 := handleUnkeyed bump s0 ()
    let u2 := handleUnkeyed bump u1.1 ()
    let kr := retryN bump 0 0 () 2 s0
    u2.1.store = 2 ∧ u2.1.hist = [0, 1] ∧ u1.2 ≠ u2.2 ∧
    kr.1.store = 1 ∧ kr.1.hist = [0] ∧ kr.2 = [1, 1] := by
  decide

end Idem

/-! ## 3. Lock-free parallel Phase 1 + serialized Phase 2 CAS -/

section Cas

variable {S V : Type} [DecidableEq S]

/-- Apply a transaction's writes to a snapshot. -/
def applyW (σ : S → V) (ws : List (S × V)) : S → V := ws.foldl (fun σ w => upd σ w.1 w.2) σ

theorem applyW_not_written : ∀ (ws : List (S × V)) (σ : S → V) (x : S),
    x ∉ ws.map Prod.fst → applyW σ ws x = σ x := by
  intro ws
  induction ws with
  | nil => intro σ x _; rfl
  | cons w rest ih =>
      intro σ x hx
      simp only [List.map_cons, List.mem_cons, not_or] at hx
      show applyW (upd σ w.1 w.2) rest x = σ x
      rw [ih _ _ hx.2, upd_other _ _ hx.1]

theorem applyW_congr : ∀ (ws : List (S × V)) (σ τ : S → V) (x : S),
    (x ∉ ws.map Prod.fst → σ x = τ x) → applyW σ ws x = applyW τ ws x := by
  intro ws
  induction ws with
  | nil => intro σ τ x h; exact h (by simp)
  | cons w rest ih =>
      intro σ τ x h
      show applyW (upd σ w.1 w.2) rest x = applyW (upd τ w.1 w.2) rest x
      apply ih
      intro hx
      by_cases he : x = w.1
      · subst he; simp
      · rw [upd_other _ _ he, upd_other _ _ he]
        exact h (by rw [List.map_cons, List.mem_cons]; exact fun h' => h'.elim he hx)

/-- A repository's validator: every symbol has a check that depends only on its declared deps
    (the reference graph). Arbitrary symbol type ⇒ arbitrary repository size. -/
structure Checks (S V : Type) where
  deps : S → List S
  ok : S → (S → V) → Bool
  isLocal : ∀ s σ τ, (∀ d ∈ deps s, σ d = τ d) → ok s σ = ok s τ

def Valid (c : Checks S V) (σ : S → V) : Prop := ∀ s, c.ok s σ = true

/-- `impacted(tx.writes)`: symbols whose check reads a written symbol (reverse deps). -/
def Impacted (c : Checks S V) (ws : List (S × V)) (s : S) : Prop := ∃ d ∈ c.deps s, d ∈ ws.map Prod.fst

def Touched (c : Checks S V) (ws : List (S × V)) (s : S) : Prop :=
  s ∈ ws.map Prod.fst ∨ Impacted c ws s

/-- Phase 1 (lock-free, any worker, any base): every written or impacted symbol checks on
    `base ⊕ tx`. -/
def Phase1 (c : Checks S V) (base : S → V) (ws : List (S × V)) : Prop :=
  ∀ s, Touched c ws s → c.ok s (applyW base ws) = true

/-- `tx.deps`: what the written symbols read. -/
def TxDeps (c : Checks S V) (ws : List (S × V)) (x : S) : Prop := ∃ w ∈ ws.map Prod.fst, x ∈ c.deps w

/-- The Phase-2 CAS set: `tx.deps ∪ impacted(tx.writes) ∪ deps(impacted)`. -/
def CasSet (c : Checks S V) (ws : List (S × V)) (x : S) : Prop :=
  TxDeps c ws x ∨ Impacted c ws x ∨ ∃ s, Impacted c ws s ∧ x ∈ c.deps s

def NoDrift (c : Checks S V) (ws : List (S × V)) (base head : S → V) : Prop :=
  ∀ x, CasSet c ws x → head x = base x

/-- **Theorem 3a (Phase-2 CAS Soundness, one commit):** for EVERY repository, base and HEAD: if
    Phase 1 validated `(tx, base)` and the CAS finds no drift on the CAS set between `base` and a
    valid `HEAD`, then `HEAD ⊕ tx` is globally valid. -/
theorem phase2_cas_sound (c : Checks S V) (base head : S → V) (ws : List (S × V))
    (h1 : Phase1 c base ws) (hd : NoDrift c ws base head) (hv : Valid c head) :
    Valid c (applyW head ws) := by
  intro s
  by_cases ht : Touched c ws s
  · rw [← h1 s ht]
    apply c.isLocal
    intro d hdm
    apply applyW_congr
    intro _
    apply hd
    rcases ht with hw | himp
    · exact Or.inl ⟨s, hw, hdm⟩
    · exact Or.inr (Or.inr ⟨s, himp, hdm⟩)
  · have hnw : s ∉ ws.map Prod.fst := fun h => ht (Or.inl h)
    have hni : ∀ d ∈ c.deps s, d ∉ ws.map Prod.fst := fun d hd h => ht (Or.inr ⟨d, hd, h⟩)
    rw [c.isLocal s (applyW head ws) head (fun d hdm => applyW_not_written ws head d (hni d hdm))]
    exact hv s

/-- Phase 2: the serialized commit queue. Workers' Phase-1 results arrive in ANY order; each is
    CAS-checked against the CURRENT HEAD and applied or rejected. -/
def phase2Queue (cas : (S → V) → (S → V) → List (S × V) → Bool) :
    (S → V) → List ((S → V) × List (S × V)) → (S → V)
  | h, [] => h
  | h, (b, ws) :: rest => phase2Queue cas (if cas h b ws then applyW h ws else h) rest

/-- **Theorem 3b (Lock-Free Parallel Phase 1 + Serialized Phase 2 CAS Soundness):** for EVERY
    repository, EVERY CAS implementation that is sound for the CAS set (`cas = true` ⇒ no drift),
    and EVERY queue of results produced by ANY number of concurrent lock-free Phase-1 workers
    against ARBITRARY (possibly stale) bases, arriving in ANY order: if HEAD starts valid, it is
    valid after the queue drains. -/
theorem parallel_phase1_cas_phase2_sound (c : Checks S V)
    (cas : (S → V) → (S → V) → List (S × V) → Bool)
    (hcas : ∀ h b ws, cas h b ws = true → NoDrift c ws b h) :
    ∀ (jobs : List ((S → V) × List (S × V))) (head : S → V),
      Valid c head → (∀ j ∈ jobs, Phase1 c j.1 j.2) → Valid c (phase2Queue cas head jobs) := by
  intro jobs
  induction jobs with
  | nil => intro head hv _; exact hv
  | cons j rest ih =>
      intro head hv hj
      obtain ⟨b, ws⟩ := j
      apply ih
      · by_cases hc : cas head b ws = true
        · simp only [hc]
          exact phase2_cas_sound c b head ws (hj _ (List.mem_cons_self ..)) (hcas _ _ _ hc) hv
        · simp only [hc]; exact hv
      · exact fun j hm => hj j (List.mem_cons_of_mem _ hm)

inductive Sym2 where
  | f | g
  deriving DecidableEq

/-- `f`'s value `true` = "f calls g"; `g`'s value `true` = "g exists". -/
def cw2 : Checks Sym2 Bool where
  deps := fun | .f => [.f, .g] | .g => []
  ok := fun s σ => match s with | .f => !σ .f || σ .g | .g => true
  isLocal := by
    intro s σ τ h
    cases s
    · simp only; rw [h .f (by simp), h .g (by simp)]
    · rfl

def cw2Base : Sym2 → Bool := fun | .f => false | .g => true
def cw2Head : Sym2 → Bool := fun _ => false

/-- **Theorem 3c (Counter-witness: Phase 2 Skips the Drift Check):** the agent's tx makes `f` call
    `g`; Phase 1 validates it on a base where `g` exists. Concurrently another agent deletes `g`
    (HEAD stays valid: nobody calls it). Applying the tx to HEAD without the drift check lands a
    dangling call; the drift check on `tx.deps ∋ g` rejects it. -/
theorem counter_witness_phase2_skip_drift_check :
    Valid cw2 cw2Base ∧ Valid cw2 cw2Head ∧ Phase1 cw2 cw2Base [(.f, true)] ∧
    ¬ Valid cw2 (applyW cw2Head [(.f, true)]) ∧ ¬ NoDrift cw2 [(.f, true)] cw2Base cw2Head := by
  refine ⟨fun s => by cases s <;> rfl, fun s => by cases s <;> rfl,
    fun s _ => by cases s <;> rfl, fun h => absurd (h .f) (by decide), fun h => ?_⟩
  have := h .g (Or.inl ⟨.f, by simp, by simp [cw2]⟩)
  cases this

inductive Sym3 where
  | f | h | k
  deriving DecidableEq

/-- `h` calls `f` and `k`; it breaks only if BOTH `f`'s signature changed and `k` changed. -/
def cw3 : Checks Sym3 Bool where
  deps := fun | .h => [.f, .k] | _ => []
  ok := fun s σ => match s with | .h => !(σ .f && σ .k) | _ => true
  isLocal := by
    intro s σ τ hd
    cases s
    · rfl
    · simp only; rw [hd .f (by simp), hd .k (by simp)]
    · rfl

/-- The weaker CAS set `tx.deps ∪ impacted` (without the impacted symbols' own deps). -/
def WeakNoDrift (c : Checks S V) (ws : List (S × V)) (base head : S → V) : Prop :=
  ∀ x, (TxDeps c ws x ∨ Impacted c ws x) → head x = base x

/-- **Theorem 3d (Counter-witness: CAS Without the Impacted Symbols' Deps):** the tx changes `f`;
    `h` (impacted) also reads `k`, which a concurrent commit changed. Neither `tx.deps = ∅` nor
    `impacted = {h}` drifted, so the weak CAS passes, but `HEAD ⊕ tx` breaks `h`; the full CAS
    set contains `k` and rejects. -/
theorem counter_witness_cas_without_impacted_deps :
    let base : Sym3 → Bool := fun _ => false
    let head : Sym3 → Bool := fun | .k => true | _ => false
    Valid cw3 base ∧ Valid cw3 head ∧ Phase1 cw3 base [(.f, true)] ∧
    WeakNoDrift cw3 [(.f, true)] base head ∧
    ¬ Valid cw3 (applyW head [(.f, true)]) ∧ ¬ NoDrift cw3 [(.f, true)] base head := by
  intro base head
  refine ⟨fun s => by cases s <;> rfl, fun s => by cases s <;> rfl,
    fun s _ => by cases s <;> rfl, ?_, fun hv => absurd (hv .h) (by decide), fun hn => ?_⟩
  · intro x hx
    rcases hx with ⟨w, hw, hx⟩ | ⟨d, hd, hdw⟩
    · simp at hw; subst hw; simp [cw3] at hx
    · cases x <;> first | rfl | simp [cw3] at hd
  · have := hn .k (Or.inr (Or.inr ⟨.h, ⟨.f, by simp [cw3], by simp⟩, by simp [cw3]⟩))
    cases this

end Cas

/-! ## 4. Tx survival on failed commit -/

section Survive

variable {T B Snap Op : Type} [DecidableEq T]

inductive CRes where
  | ok | rejected | unknownTx
  deriving DecidableEq, Repr

structure TxC (B Op : Type) where
  base : B
  staged : List Op

/-- Commit-path server state: HEAD, the active transaction table, and snapshot pins. -/
structure CSt (T B Snap Op : Type) where
  head : Snap
  active : T → Option (TxC B Op)
  pins : List (T × B)

variable (applyOps : Snap → List Op → Snap) (validate : Snap → List Op → Bool)

def beginC (s : CSt T B Snap Op) (t : T) (b : B) : CSt T B Snap Op × CRes :=
  match s.active t with
  | some _ => (s, .rejected)
  | none => ({ s with active := upd s.active t (some { base := b, staged := [] }),
                      pins := (t, b) :: s.pins }, .ok)

def stageC (s : CSt T B Snap Op) (t : T) (ops : List Op) : CSt T B Snap Op × CRes :=
  match s.active t with
  | none => (s, .unknownTx)
  | some tx => ({ s with active := upd s.active t (some { tx with staged := tx.staged ++ ops }) }, .ok)

def abortC (s : CSt T B Snap Op) (t : T) : CSt T B Snap Op × CRes :=
  ({ s with active := upd s.active t none, pins := releasePins s.pins t }, .ok)

/-- The fixed commit: a rejected commit returns the state UNCHANGED. -/
def commitC (s : CSt T B Snap Op) (t : T) : CSt T B Snap Op × CRes :=
  match s.active t with
  | none => (s, .unknownTx)
  | some tx =>
      if validate s.head tx.staged then
        ({ head := applyOps s.head tx.staged, active := upd s.active t none,
           pins := releasePins s.pins t }, .ok)
      else (s, .rejected)

/-- BUG 4: the rejection path tears the transaction down (and releases its pin). -/
def commitDropping (s : CSt T B Snap Op) (t : T) : CSt T B Snap Op × CRes :=
  match s.active t with
  | none => (s, .unknownTx)
  | some tx =>
      if validate s.head tx.staged then
        ({ head := applyOps s.head tx.staged, active := upd s.active t none,
           pins := releasePins s.pins t }, .ok)
      else ({ s with active := upd s.active t none, pins := releasePins s.pins t }, .rejected)

/-- Any operation by an agent OTHER than the owner of `t` (begins, staging, commits — successful
    or not — and aborts of other transactions), interleaved arbitrarily. -/
inductive OtherStep (t : T) : CSt T B Snap Op → CSt T B Snap Op → Prop where
  | begin (s : CSt T B Snap Op) (t' : T) (b : B) : t' ≠ t → OtherStep t s (beginC s t' b).1
  | stage (s : CSt T B Snap Op) (t' : T) (ops : List Op) : t' ≠ t → OtherStep t s (stageC s t' ops).1
  | commit (s : CSt T B Snap Op) (t' : T) : t' ≠ t → OtherStep t s (commitC applyOps validate s t').1
  | abort (s : CSt T B Snap Op) (t' : T) : t' ≠ t → OtherStep t s (abortC s t').1

theorem releasePins_other {pins : List (T × B)} {t t' : T} (h : t' ≠ t) (b : B) :
    (t, b) ∈ releasePins pins t' ↔ (t, b) ∈ pins := by
  rw [mem_releasePins]
  exact ⟨fun h' => h'.1, fun h' => ⟨h', fun he => h he.symm⟩⟩

theorem otherStep_preserves (t : T) :
    ∀ s s', OtherStep (B := B) applyOps validate t s s' →
      s'.active t = s.active t ∧ ∀ b, ((t, b) ∈ s'.pins ↔ (t, b) ∈ s.pins) := by
  intro s s' h
  cases h with
  | begin t' b hne =>
      unfold beginC
      split
      · exact ⟨rfl, fun _ => Iff.rfl⟩
      · refine ⟨upd_other _ _ (Ne.symm hne), fun b' => ?_⟩
        show (t, b') ∈ (t', b) :: s.pins ↔ _
        simp only [List.mem_cons, Prod.mk.injEq]
        exact ⟨fun h' => h'.elim (fun he => absurd he.1.symm hne) id, Or.inr⟩
  | stage t' ops hne =>
      unfold stageC
      split
      · exact ⟨rfl, fun _ => Iff.rfl⟩
      · exact ⟨upd_other _ _ (Ne.symm hne), fun _ => Iff.rfl⟩
  | commit t' hne =>
      unfold commitC
      split
      · exact ⟨rfl, fun _ => Iff.rfl⟩
      · split
        · exact ⟨upd_other _ _ (Ne.symm hne), fun b => releasePins_other hne b⟩
        · exact ⟨rfl, fun _ => Iff.rfl⟩
  | abort t' hne => exact ⟨upd_other _ _ (Ne.symm hne), fun b => releasePins_other hne b⟩

/-- **Theorem 4a (Failed Commit Preserves Tx and Pin):** for EVERY operation semantics and EVERY
    validator: if `t`'s staged ops fail validation against HEAD, the commit is `rejected` and the
    server state is returned UNCHANGED (active transactions, `t`'s staged ops, snapshot pins and
    HEAD); along EVERY interleaving of other agents' operations afterwards `t` and its pins
    survive; and once the agent stages a fix that validates against the (possibly advanced) HEAD,
    the fix is accepted and the retry commits cleanly: HEAD becomes `staged ++ fix` applied, `t`
    and exactly its pins are released, and every other transaction and pin is untouched. -/
theorem failed_commit_preserves_tx_and_pin (s : CSt T B Snap Op) (t : T) (tx : TxC B Op)
    (hact : s.active t = some tx) (hfail : validate s.head tx.staged = false) :
    commitC applyOps validate s t = (s, .rejected) ∧
    (commitC applyOps validate s t).1.active = s.active ∧
    (commitC applyOps validate s t).1.pins = s.pins ∧
    (commitC applyOps validate s t).1.head = s.head ∧
    ((commitC applyOps validate s t).1.active t).map TxC.staged = some tx.staged ∧
    (∀ s', Star (OtherStep applyOps validate t) (commitC applyOps validate s t).1 s' →
      s'.active t = some tx ∧ ∀ b, ((t, b) ∈ s'.pins ↔ (t, b) ∈ s.pins)) ∧
    (∀ s' (fix : List Op), Star (OtherStep applyOps validate t) (commitC applyOps validate s t).1 s' →
      validate s'.head (tx.staged ++ fix) = true →
      (stageC s' t fix).2 = .ok ∧
      (commitC applyOps validate (stageC s' t fix).1 t).2 = .ok ∧
      (commitC applyOps validate (stageC s' t fix).1 t).1.head = applyOps s'.head (tx.staged ++ fix) ∧
      (commitC applyOps validate (stageC s' t fix).1 t).1.active t = none ∧
      (∀ t', t' ≠ t → (commitC applyOps validate (stageC s' t fix).1 t).1.active t' = s'.active t') ∧
      (∀ p, p ∈ (commitC applyOps validate (stageC s' t fix).1 t).1.pins ↔ p ∈ s'.pins ∧ p.1 ≠ t)) := by
  have hrej : commitC applyOps validate s t = (s, .rejected) := by
    simp [commitC, hact, hfail]
  have hsurv : ∀ s', Star (OtherStep applyOps validate t) (commitC applyOps validate s t).1 s' →
      s'.active t = some tx ∧ ∀ b, ((t, b) ∈ s'.pins ↔ (t, b) ∈ s.pins) := by
    intro s' hs
    rw [hrej] at hs
    have := Star.induct_inv (fun x : CSt T B Snap Op => x.active t = some tx ∧
        ∀ b, ((t, b) ∈ x.pins ↔ (t, b) ∈ s.pins))
      (fun x y hxy ⟨h1, h2⟩ => by
        obtain ⟨e1, e2⟩ := otherStep_preserves applyOps validate t x y hxy
        exact ⟨e1.trans h1, fun b => (e2 b).trans (h2 b)⟩) hs ⟨hact, fun _ => Iff.rfl⟩
    exact this
  refine ⟨hrej, by rw [hrej], by rw [hrej], by rw [hrej], by rw [hrej, hact]; rfl, hsurv, ?_⟩
  intro s' fix hs hv
  have ha' := (hsurv s' hs).1
  have hst : stageC s' t fix =
      ({ s' with active := upd s'.active t (some { tx with staged := tx.staged ++ fix }) }, .ok) := by
    simp [stageC, ha']
  rw [hst]
  have hc : commitC applyOps validate
      { s' with active := upd s'.active t (some { tx with staged := tx.staged ++ fix }) } t =
      ({ head := applyOps s'.head (tx.staged ++ fix),
         active := upd (upd s'.active t (some { tx with staged := tx.staged ++ fix })) t none,
         pins := releasePins s'.pins t }, .ok) := by
    simp [commitC, hv]
  rw [hc]
  refine ⟨rfl, rfl, rfl, upd_same _ _ _, fun t' hne => ?_, fun p => mem_releasePins⟩
  show upd (upd s'.active t _) t none t' = s'.active t'
  rw [upd_other _ _ hne, upd_other _ _ hne]

def cw4State : CSt Nat Nat Nat Nat :=
  { head := 0, active := fun t => if t = 0 then some { base := 5, staged := [0] } else none,
    pins := [(0, 5)] }

def cw4Apply (h : Nat) (ops : List Nat) : Nat := h + ops.length
def cw4Validate (_ : Nat) (ops : List Nat) : Bool := ops.contains 1

/-- **Theorem 4b (Counter-witness: Failed Commit Drops the Tx):** the agent's tx stages op `0`,
    which fails validation (the fix is op `1`). With the dropping rejection path the transaction
    and its pin are gone: staging the fix and retrying both answer `unknownTx`. The fixed commit
    path keeps the tx, accepts the fix and commits. -/
theorem counter_witness_failed_commit_drops_tx :
    (commitDropping cw4Apply cw4Validate cw4State 0).2 = .rejected ∧
    (commitDropping cw4Apply cw4Validate cw4State 0).1.active 0 = none ∧
    (commitDropping cw4Apply cw4Validate cw4State 0).1.pins = [] ∧
    (stageC (commitDropping cw4Apply cw4Validate cw4State 0).1 0 [1]).2 = .unknownTx ∧
    (commitC cw4Apply cw4Validate
      (stageC (commitDropping cw4Apply cw4Validate cw4State 0).1 0 [1]).1 0).2 = .unknownTx ∧
    (commitC cw4Apply cw4Validate cw4State 0).2 = .rejected ∧
    (commitC cw4Apply cw4Validate
      (stageC (commitC cw4Apply cw4Validate cw4State 0).1 0 [1]).1 0).2 = .ok := by
  decide

end Survive

/-! ## 5. Read-your-own-staged-tx equivalence & isolation -/

section Overlay

variable {T S V C : Type} [DecidableEq T] [DecidableEq S]

inductive SOp (S V : Type) where
  | put (x : S) (v : V)
  | del (x : S)

def applyOp (σ : S → Option V) : SOp S V → S → Option V
  | .put x v => upd σ x (some v)
  | .del x => upd σ x none

/-- `overlay(base, staged)`: replay the staged ops on the base snapshot. -/
def overlay (base : S → Option V) (staged : List (SOp S V)) : S → Option V :=
  staged.foldl applyOp base

/-- A transaction: its base snapshot, its staged ops, and the INCREMENTALLY maintained view that
    `read(tx)` serves (updated in place on every staging op, never recomputed). -/
structure TxV (S V : Type) where
  base : S → Option V
  staged : List (SOp S V)
  view : S → Option V

structure VSt (T S V : Type) where
  head : S → Option V
  txs : T → Option (TxV S V)

/-- Container view: the symbols a container holds (membership may depend on the symbol's current
    value, e.g. a move between files). -/
def containerView (inC : S → V → C → Bool) (σ : S → Option V) (c : C) : S → Option V :=
  fun x => match σ x with
    | some v => if inC x v c then some v else none
    | none => none

def readMain (s : VSt T S V) (x : S) : Option V := s.head x
def readMainC (inC : S → V → C → Bool) (s : VSt T S V) (c : C) : S → Option V :=
  containerView inC s.head c
def readTx (s : VSt T S V) (t : T) (x : S) : Option (Option V) := (s.txs t).map (·.view x)
def readTxC (inC : S → V → C → Bool) (s : VSt T S V) (t : T) (c : C) : Option (S → Option V) :=
  (s.txs t).map (fun tx => containerView inC tx.view c)

def beginV (s : VSt T S V) (t : T) : VSt T S V :=
  { s with txs := upd s.txs t (some { base := s.head, staged := [], view := s.head }) }

def stageV (s : VSt T S V) (t : T) (tx : TxV S V) (op : SOp S V) : VSt T S V :=
  { s with txs := upd s.txs t (some { tx with staged := tx.staged ++ [op], view := applyOp tx.view op }) }

/-- BUG 5: write-through staging also applies the op to `main`. -/
def stageLeaky (s : VSt T S V) (t : T) (tx : TxV S V) (op : SOp S V) : VSt T S V :=
  { head := applyOp s.head op,
    txs := upd s.txs t (some { tx with staged := tx.staged ++ [op], view := applyOp tx.view op }) }

def abortV (s : VSt T S V) (t : T) : VSt T S V := { s with txs := upd s.txs t none }

def commitV (s : VSt T S V) (t : T) (tx : TxV S V) : VSt T S V :=
  { head := overlay s.head tx.staged, txs := upd s.txs t none }

/-- Uncommitted operations: begin, stage, abort, rejected commit / plain reads (no-ops). -/
inductive UStep : VSt T S V → VSt T S V → Prop where
  | begin (s : VSt T S V) (t : T) : s.txs t = none → UStep s (beginV s t)
  | stage (s : VSt T S V) (t : T) (tx : TxV S V) (op : SOp S V) : s.txs t = some tx →
      UStep s (stageV s t tx op)
  | abort (s : VSt T S V) (t : T) : UStep s (abortV s t)
  | noop (s : VSt T S V) : UStep s s

/-- All operations, including commits. -/
inductive VStep : VSt T S V → VSt T S V → Prop where
  | u {s s' : VSt T S V} : UStep s s' → VStep s s'
  | commit (s : VSt T S V) (t : T) (tx : TxV S V) : s.txs t = some tx → VStep s (commitV s t tx)

def vInit (h0 : S → Option V) : VSt T S V := { head := h0, txs := fun _ => none }

def ViewInv (s : VSt T S V) : Prop := ∀ t tx, s.txs t = some tx → tx.view = overlay tx.base tx.staged

theorem overlay_snoc (base : S → Option V) (staged : List (SOp S V)) (op : SOp S V) :
    overlay base (staged ++ [op]) = applyOp (overlay base staged) op := by
  simp [overlay, List.foldl_append]

theorem viewInv_upd_none {s : VSt T S V} (hi : ViewInv s) (t : T) (h : S → Option V) :
    ViewInv ({ head := h, txs := upd s.txs t none } : VSt T S V) := by
  intro t' tx' ht
  by_cases he : t' = t
  · subst he; simp at ht
  · exact hi t' tx' (by simpa [upd_other _ _ he] using ht)

theorem viewInv_step : ∀ s s' : VSt T S V, VStep s s' → ViewInv s → ViewInv s' := by
  intro s s' h hi
  cases h with
  | u hu =>
      cases hu with
      | begin t _ =>
          intro t' tx' ht
          by_cases he : t' = t
          · subst he; simp [beginV] at ht; subst ht; rfl
          · exact hi t' tx' (by simpa [beginV, upd_other _ _ he] using ht)
      | stage t tx op htx =>
          intro t' tx' ht
          by_cases he : t' = t
          · subst he; simp [stageV] at ht; subst ht
            simp only [overlay_snoc, hi t' tx htx]
          · exact hi t' tx' (by simpa [stageV, upd_other _ _ he] using ht)
      | abort t => exact viewInv_upd_none hi t s.head
      | noop => exact hi
  | commit t tx _ => exact viewInv_upd_none hi t _

/-- **Theorem 5a (Read-Your-Own-Staged-Tx Equivalence):** in EVERY state reachable from ANY
    initial HEAD along ANY trace (begins, staging, aborts, rejected and successful commits by any
    number of transactions), `read(tx)` — served from the incrementally maintained view — equals
    `overlay(base, tx.staged)` on EVERY symbol and on EVERY container (for every membership
    relation). -/
theorem staged_read_equiv_overlay (inC : S → V → C → Bool) (h0 : S → Option V) (s : VSt T S V)
    (hs : Star VStep (vInit h0) s) (t : T) (tx : TxV S V) (ht : s.txs t = some tx) :
    (∀ x, readTx s t x = some (overlay tx.base tx.staged x)) ∧
    (∀ c, readTxC inC s t c = some (containerView inC (overlay tx.base tx.staged) c)) := by
  have hi : ViewInv s := Star.induct_inv ViewInv viewInv_step hs (fun _ _ h => by simp [vInit] at h)
  have hv := hi t tx ht
  exact ⟨fun x => by simp [readTx, ht, hv], fun c => by simp [readTxC, ht, hv]⟩

/-- **Theorem 5b (Uncommitted Isolation):** for EVERY finite sequence of uncommitted operations by
    ANY transactions, `read(main)` is unchanged on every symbol and every container; staging in
    transaction `t` never changes what another transaction `t'` reads; and a commit by another
    transaction does not change `t`'s view (snapshot isolation). -/
theorem uncommitted_isolation (inC : S → V → C → Bool) :
    (∀ s s' : VSt T S V, Star UStep s s' →
      (∀ x, readMain s' x = readMain s x) ∧ (∀ c, readMainC inC s' c = readMainC inC s c)) ∧
    (∀ (s : VSt T S V) t tx op t', t' ≠ t → ∀ x, readTx (stageV s t tx op) t' x = readTx s t' x) ∧
    (∀ (s : VSt T S V) t tx t', t' ≠ t → ∀ x, readTx (commitV s t tx) t' x = readTx s t' x) := by
  refine ⟨fun s s' h => ?_, fun s t tx op t' hne x => ?_, fun s t tx t' hne x => ?_⟩
  · have : s'.head = s.head := Star.induct_inv (fun x : VSt T S V => x.head = s.head)
      (fun x y hxy hx => by cases hxy <;> exact hx) h rfl
    exact ⟨fun x => by simp [readMain, this], fun c => by simp [readMainC, this]⟩
  · simp [readTx, stageV, upd_other _ _ hne]
  · simp [readTx, commitV, upd_other _ _ hne]

/-- **Theorem 5c (Counter-witness: Staged Read Leaks to Main):** transaction `0` begins on an
    empty `main` and stages `put 0 7` through the write-through path: without any commit,
    `read(main)` now returns `7` (other agents see an uncommitted write). The correct staging path
    leaves `main` empty while `read(tx)` sees `7`. -/
theorem counter_witness_staged_read_leaks_to_main :
    let s0 : VSt Nat Nat Nat := vInit (fun _ => none)
    let s1 := beginV s0 0
    let tx : TxV Nat Nat := { base := fun _ => none, staged := [], view := fun _ => none }
    s1.txs 0 = some tx →
    readMain s1 0 = none ∧ readMain (stageLeaky s1 0 tx (.put 0 7)) 0 = some 7 ∧
    readMain (stageV s1 0 tx (.put 0 7)) 0 = none ∧ readTx (stageV s1 0 tx (.put 0 7)) 0 0 = some (some 7) := by
  intro s0 s1 tx _
  refine ⟨rfl, ?_, rfl, ?_⟩ <;> simp [readMain, readTx, stageLeaky, stageV, applyOp, upd]

end Overlay

end SACE.NetworkTxServer
