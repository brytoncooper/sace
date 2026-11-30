/-!
# SACE Proof 4: Unbounded Memory Efficiency, Hard RAM Ceiling & Exact GC Reclamation

Proves for ARBITRARY repository size `repoSyms : Nat`, ARBITRARY commit count `T`,
ARBITRARY bounded cache capacity `cacheCap : Nat`, ARBITRARY staging limit `maxStaged : Nat`,
and ARBITRARY number of concurrent active agents:

Main Theorems (zero `sorry`):
  1. `ram_strictly_bounded`:
     In EVERY reachable state, resident server RAM (`ramCache.length + totalStaged`) is
     strictly bounded by `cacheCap + activeAgents.length * maxStaged` — completely
     INDEPENDENT of repository size `repoSyms` AND independent of total commit history!
  2. `incremental_storage_bound`:
     In EVERY reachable state, total content-addressed symbol blobs on disk is strictly
     bounded by `repoSyms + commits * maxStaged` (O(k) per commit, NEVER O(N)!).
  3. `cache_eviction_preserves_durability`:
     Evicting cold snapshots from RAM cache never loses any ref-reachable or tx-pinned
     snapshot; RAM cache is always a subset of durable disk storage.
  4. `no_pin_leak_and_exact_gc`:
     Idle agents hold zero GC pins, and immediately after `gcSweep`, every surviving
     snapshot on disk is strictly a live GC root (`refs ∪ active_pins`).
-/

namespace SACE.Memory

abbrev SnapId := Nat

/-- Memory state of one agent's open transaction (handle-only: `baseSnapId` + staged writes,
    NEVER cloning the full repository snapshot!). -/
structure TxMem where
  active      : Bool
  baseSnap    : SnapId
  stagedCount : Nat
  deriving DecidableEq

def idleTxMem : TxMem :=
  { active := false, baseSnap := 0, stagedCount := 0 }

/-- Configuration constants for the memory-bounded SACE server. -/
structure MemConfig where
  repoSyms  : Nat
  cacheCap  : Nat
  maxStaged : Nat
  deriving DecidableEq

/-- Full state of the memory-bounded server parameterized over arbitrary `AgentId` & `RefId`. -/
structure State (AgentId RefId : Type) where
  diskSnaps     : SnapId → Prop
  diskBlobCount : Nat
  ramCache      : List SnapId        -- bounded LRU list (length ≤ cacheCap)
  refs          : RefId → SnapId
  nextSnap      : SnapId
  commits       : Nat
  tx            : AgentId → TxMem
  activeAgents  : List AgentId       -- exact active transaction list
  pins          : AgentId → SnapId → Prop
  justSwept     : Bool

/-- Exact sum of staged writes across all active transactions. -/
def totalStaged {AgentId : Type} (tx : AgentId → TxMem) : List AgentId → Nat
  | []      => 0
  | a :: as => (tx a).stagedCount + totalStaged tx as

/-- Pure arithmetic lemma: if every agent stages at most `maxStaged` writes,
    total staged RAM across ANY list of active agents is `≤ activeAgents.length * maxStaged`. -/
theorem totalStaged_le {AgentId : Type} (tx : AgentId → TxMem) (maxStaged : Nat)
    (hEach : ∀ a, (tx a).stagedCount ≤ maxStaged) :
    ∀ (L : List AgentId), totalStaged tx L ≤ L.length * maxStaged
  | [] => by simp [totalStaged]
  | a :: as => by
    simp only [totalStaged, List.length_cons]
    have ha := hEach a
    have ih := totalStaged_le tx maxStaged hEach as
    have hMul : (as.length + 1) * maxStaged = as.length * maxStaged + maxStaged :=
      Nat.succ_mul as.length maxStaged
    omega

/-- A snapshot is a live GC root iff referenced by a ref or pinned by an agent. -/
def isRoot {AgentId RefId : Type} (st : State AgentId RefId) (sid : SnapId) : Prop :=
  (∃ r : RefId, st.refs r = sid) ∨ (∃ a : AgentId, st.pins a sid)

/-- Bounded LRU insertion keeping `length ≤ cacheCap`. -/
def lruInsert (cacheCap : Nat) (cache : List SnapId) (sid : SnapId) : List SnapId :=
  if cacheCap = 0 then []
  else
    let without := cache.filter (fun x => x != sid)
    (sid :: without).take cacheCap

theorem lruInsert_length_le (cacheCap : Nat) (cache : List SnapId) (sid : SnapId) :
    (lruInsert cacheCap cache sid).length ≤ cacheCap := by
  unfold lruInsert
  split
  · rename_i h; subst h; simp
  · exact List.length_take_le cacheCap _

theorem lruInsert_subset {disk : SnapId → Prop} (cacheCap : Nat) (cache : List SnapId) (sid : SnapId)
    (hCache : ∀ x, x ∈ cache → disk x) (hSid : disk sid) :
    ∀ x, x ∈ lruInsert cacheCap cache sid → disk x := by
  intro x hx
  unfold lruInsert at hx
  split at hx
  · cases hx
  · have hMem : x ∈ sid :: cache.filter (fun y => y != sid) := List.mem_of_mem_take hx
    rcases List.mem_cons.mp hMem with rfl | hFilt
    · exact hSid
    · exact hCache x (List.mem_filter.mp hFilt).1

/-- Initial server state with root snapshot 0 and `cfg.repoSyms` initial symbol blobs. -/
def initState {AgentId RefId : Type} (cfg : MemConfig) : State AgentId RefId :=
  { diskSnaps     := fun s => s = 0
    diskBlobCount := cfg.repoSyms
    ramCache      := lruInsert cfg.cacheCap [] 0
    refs          := fun _ => 0
    nextSnap      := 1
    commits       := 0
    tx            := fun _ => idleTxMem
    activeAgents  := []
    pins          := fun _ _ => False
    justSwept     := false }

/-- Transition relation for the memory-bounded SACE server. -/
inductive Step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) :
    State AgentId RefId → State AgentId RefId → Prop where

  /-- Open a handle-only transaction on ref `r` (0 staged writes, O(1) RAM, pins `refs r`). -/
  | beginTx (st : State AgentId RefId) (a : AgentId) (r : RefId)
      (hIdle : (st.tx a).active = false) :
      Step cfg st
        { st with
          ramCache     := lruInsert cfg.cacheCap st.ramCache (st.refs r)
          tx           := fun a' =>
            if a' = a then { active := true, baseSnap := st.refs r, stagedCount := 0 } else st.tx a'
          activeAgents := a :: st.activeAgents
          pins         := fun a' s => if a' = a then s = st.refs r else st.pins a' s
          justSwept    := false }

  /-- Stage one symbol write (capped at `cfg.maxStaged` per transaction). -/
  | stageWrite (st : State AgentId RefId) (a : AgentId)
      (hActive : (st.tx a).active = true)
      (hCap : (st.tx a).stagedCount < cfg.maxStaged) :
      Step cfg st
        { st with
          tx        := fun a' =>
            if a' = a then { st.tx a with stagedCount := (st.tx a).stagedCount + 1 } else st.tx a'
          justSwept := false }

  /-- Commit staged writes on ref `r`:
      allocates ONLY `(st.tx a).stagedCount` new symbol blobs (O(k), never O(repoSyms)!),
      updates bounded LRU cache, releases tx staging memory & GC pin. -/
  | commitTx (st : State AgentId RefId) (a : AgentId) (r : RefId)
      (hActive : (st.tx a).active = true) :
      Step cfg st
        { st with
          diskSnaps     := fun s => st.diskSnaps s ∨ s = st.nextSnap
          diskBlobCount := st.diskBlobCount + (st.tx a).stagedCount
          ramCache      := lruInsert cfg.cacheCap st.ramCache st.nextSnap
          refs          := fun r' => if r' = r then st.nextSnap else st.refs r'
          nextSnap      := st.nextSnap + 1
          commits       := st.commits + 1
          tx            := fun a' => if a' = a then idleTxMem else st.tx a'
          activeAgents  := st.activeAgents.filter (fun x => x != a)
          pins          := fun a' s => if a' = a then False else st.pins a' s
          justSwept     := false }

  /-- Abort or expire a transaction: frees all staged RAM and releases its GC pin. -/
  | abortTx (st : State AgentId RefId) (a : AgentId)
      (hActive : (st.tx a).active = true) :
      Step cfg st
        { st with
          tx           := fun a' => if a' = a then idleTxMem else st.tx a'
          activeAgents := st.activeAgents.filter (fun x => x != a)
          pins         := fun a' s => if a' = a then False else st.pins a' s
          justSwept    := false }

  /-- Evict a cold snapshot from the RAM cache (disk remains untouched). -/
  | evictCache (st : State AgentId RefId) (sid : SnapId) :
      Step cfg st
        { st with
          ramCache  := st.ramCache.filter (fun x => x != sid)
          justSwept := false }

  /-- Offline mark-and-sweep GC: deletes all non-root snapshots from disk & clears RAM cache. -/
  | gcSweep (st : State AgentId RefId) :
      Step cfg st
        { st with
          diskSnaps := fun s => st.diskSnaps s ∧ isRoot st s
          ramCache  := []
          justSwept := true }

/-- Any reachable state from `initState cfg` in any finite number of steps. -/
inductive Reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) :
    State AgentId RefId → Prop where
  | base : Reachable cfg (initState cfg)
  | step {s₁ s₂} : Reachable cfg s₁ → Step cfg s₁ s₂ → Reachable cfg s₂

/-- Full inductive memory-efficiency & durability invariant. -/
def MemInv {AgentId RefId : Type} (cfg : MemConfig) (st : State AgentId RefId) : Prop :=
  st.ramCache.length ≤ cfg.cacheCap ∧
  (∀ a, (st.tx a).stagedCount ≤ cfg.maxStaged) ∧
  st.diskBlobCount ≤ cfg.repoSyms + st.commits * cfg.maxStaged ∧
  (∀ x, x ∈ st.ramCache → st.diskSnaps x) ∧
  (∀ r, st.diskSnaps (st.refs r)) ∧
  (∀ a, (st.tx a).active = true → st.pins a (st.tx a).baseSnap ∧ st.diskSnaps (st.tx a).baseSnap) ∧
  (∀ a s, (st.tx a).active = false → ¬ st.pins a s) ∧
  (st.justSwept = true → ∀ s, st.diskSnaps s → isRoot st s)

theorem memInv_init {AgentId RefId : Type} (cfg : MemConfig) :
    MemInv cfg (initState (AgentId := AgentId) (RefId := RefId) cfg) := by
  refine ⟨lruInsert_length_le cfg.cacheCap [] 0, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro _; simp [initState, idleTxMem]
  · simp [initState]
  · exact lruInsert_subset cfg.cacheCap [] 0 (fun _ h => by cases h) rfl
  · intro _; rfl
  · intro _ h; simp [initState, idleTxMem] at h
  · intro _ _ _ h; cases h
  · intro h; simp [initState] at h

theorem memInv_step {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {s₁ s₂ : State AgentId RefId}
    (hInv : MemInv cfg s₁) (hStep : Step cfg s₁ s₂) :
    MemInv cfg s₂ := by
  rcases hInv with ⟨hCacheLen, hStagedEach, hBlobs, hCacheSub, hRefs, hTxDur, hNoLeak, _⟩
  cases hStep with
  | beginTx a r hIdle =>
    refine ⟨lruInsert_length_le cfg.cacheCap s₁.ramCache (s₁.refs r), ?_, hBlobs, ?_, hRefs, ?_, ?_, ?_⟩
    · intro a'
      by_cases ha : a' = a
      · subst a'; simp
      · simp [ha]; exact hStagedEach a'
    · exact lruInsert_subset cfg.cacheCap s₁.ramCache (s₁.refs r) hCacheSub (hRefs r)
    · intro a' hAct
      by_cases ha : a' = a
      · subst a'; simp; exact hRefs r
      · simp [ha] at hAct ⊢; exact hTxDur a' hAct
    · intro a' s hInact
      by_cases ha : a' = a
      · subst a'; simp at hInact
      · simp [ha] at hInact ⊢; exact hNoLeak a' s hInact
    · intro h; simp at h
  | stageWrite a hActive hCap =>
    refine ⟨hCacheLen, ?_, hBlobs, hCacheSub, hRefs, ?_, ?_, ?_⟩
    · intro a'
      by_cases ha : a' = a
      · subst a'; simp; omega
      · simp [ha]; exact hStagedEach a'
    · intro a' hAct
      by_cases ha : a' = a
      · subst a'; simp; exact hTxDur a hActive
      · simp [ha] at hAct ⊢; exact hTxDur a' hAct
    · intro a' s hInact
      by_cases ha : a' = a
      · subst a'; simp [hActive] at hInact
      · simp [ha] at hInact ⊢; exact hNoLeak a' s hInact
    · intro h; simp at h
  | commitTx a r hActive =>
    refine ⟨lruInsert_length_le cfg.cacheCap s₁.ramCache s₁.nextSnap, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
    · intro a'
      by_cases ha : a' = a
      · subst a'; simp [idleTxMem]
      · simp [ha]; exact hStagedEach a'
    · dsimp only
      have hEach := hStagedEach a
      have hStepMul : (s₁.commits + 1) * cfg.maxStaged = s₁.commits * cfg.maxStaged + cfg.maxStaged :=
        Nat.succ_mul s₁.commits cfg.maxStaged
      omega
    · exact lruInsert_subset cfg.cacheCap s₁.ramCache s₁.nextSnap
        (fun x hx => Or.inl (hCacheSub x hx)) (Or.inr rfl)
    · intro r'
      by_cases hr : r' = r
      · subst hr; simp
      · simp [hr]; exact Or.inl (hRefs r')
    · intro a' hAct
      by_cases ha : a' = a
      · subst a'; simp [idleTxMem] at hAct
      · simp [ha] at hAct ⊢
        rcases hTxDur a' hAct with ⟨hP, hD⟩
        exact ⟨hP, Or.inl hD⟩
    · intro a' s hInact
      by_cases ha : a' = a
      · subst a'; simp
      · simp [ha] at hInact ⊢; exact hNoLeak a' s hInact
    · intro h; simp at h
  | abortTx a hActive =>
    refine ⟨hCacheLen, ?_, hBlobs, hCacheSub, hRefs, ?_, ?_, ?_⟩
    · intro a'
      by_cases ha : a' = a
      · subst a'; simp [idleTxMem]
      · simp [ha]; exact hStagedEach a'
    · intro a' hAct
      by_cases ha : a' = a
      · subst a'; simp [idleTxMem] at hAct
      · simp [ha] at hAct ⊢; exact hTxDur a' hAct
    · intro a' s hInact
      by_cases ha : a' = a
      · subst a'; simp
      · simp [ha] at hInact ⊢; exact hNoLeak a' s hInact
    · intro h; simp at h
  | evictCache sid =>
    refine ⟨?_, hStagedEach, hBlobs, ?_, hRefs, hTxDur, hNoLeak, ?_⟩
    · exact Nat.le_trans (List.length_filter_le _ _) hCacheLen
    · intro x hx
      exact hCacheSub x (List.mem_filter.mp hx).1
    · intro h; simp at h
  | gcSweep =>
    refine ⟨by simp, hStagedEach, hBlobs, ?_, ?_, ?_, hNoLeak, ?_⟩
    · intro _ h; cases h
    · intro r; exact ⟨hRefs r, Or.inl ⟨r, rfl⟩⟩
    · intro a hAct
      rcases hTxDur a hAct with ⟨hP, hD⟩
      exact ⟨hP, hD, Or.inr ⟨a, hP⟩⟩
    · intro _ s hDisk; exact hDisk.2

theorem memInv_reachable {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {st : State AgentId RefId} (h : Reachable cfg st) :
    MemInv cfg st := by
  induction h with
  | base => exact memInv_init cfg
  | step _ hStep ih => exact memInv_step cfg ih hStep

/-- **Theorem 1 (`ram_strictly_bounded`)**:
    For ANY repository size `cfg.repoSyms` (10 or 10,000,000) and ANY number of commits,
    resident server RAM (`ramCache.length + totalStaged`) NEVER exceeds
    `cfg.cacheCap + st.activeAgents.length * cfg.maxStaged`. -/
theorem ram_strictly_bounded {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {st : State AgentId RefId} (h : Reachable cfg st) :
    st.ramCache.length + totalStaged st.tx st.activeAgents ≤
      cfg.cacheCap + st.activeAgents.length * cfg.maxStaged := by
  have hInv := memInv_reachable cfg h
  have hCache := hInv.1
  have hStaged := totalStaged_le st.tx cfg.maxStaged hInv.2.1 st.activeAgents
  omega

/-- **Theorem 2 (`incremental_storage_bound`)**:
    Every commit allocates at most `cfg.maxStaged` new content-addressed symbol blobs —
    total disk blobs stay bounded by `cfg.repoSyms + st.commits * cfg.maxStaged` (never O(T * N)!). -/
theorem incremental_storage_bound {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {st : State AgentId RefId} (h : Reachable cfg st) :
    st.diskBlobCount ≤ cfg.repoSyms + st.commits * cfg.maxStaged :=
  (memInv_reachable cfg h).2.2.1

/-- **Theorem 3 (`cache_eviction_preserves_durability`)**:
    In every reachable state, RAM cache entries exist on disk, every ref exists on disk,
    and every active transaction's base snapshot exists on disk. -/
theorem cache_eviction_preserves_durability {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {st : State AgentId RefId} (h : Reachable cfg st) :
    (∀ x, x ∈ st.ramCache → st.diskSnaps x) ∧
    (∀ r, st.diskSnaps (st.refs r)) ∧
    (∀ a, (st.tx a).active = true → st.diskSnaps (st.tx a).baseSnap) := by
  have hInv := memInv_reachable cfg h
  exact ⟨hInv.2.2.2.1, hInv.2.2.2.2.1, fun a ha => (hInv.2.2.2.2.2.1 a ha).2⟩

/-- **Theorem 4 (`no_pin_leak_and_exact_gc`)**:
    Idle agents never leak GC pins, and immediately after `gcSweep` every remaining
    snapshot on disk is strictly a live GC root. -/
theorem no_pin_leak_and_exact_gc {AgentId RefId : Type} [DecidableEq AgentId] [DecidableEq RefId]
    (cfg : MemConfig) {st : State AgentId RefId} (h : Reachable cfg st) :
    (∀ a s, (st.tx a).active = false → ¬ st.pins a s) ∧
    (st.justSwept = true → ∀ s, st.diskSnaps s → isRoot st s) := by
  have hInv := memInv_reachable cfg h
  exact ⟨hInv.2.2.2.2.2.2.1, hInv.2.2.2.2.2.2.2⟩

end SACE.Memory
