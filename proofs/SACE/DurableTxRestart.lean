/-!
# SACE.DurableTxRestart — Unbounded Proofs for Crash-Durable Transactions & Restart-Transparent Sessions (Model 20)

Matches Model 20 (`models/durable_tx_restart.qnt`, issues #98 / #99, `crates/sace-server`). The server
keeps, durably (SQLite, survives every crash): the monotonic `nextTxId` counter, one row per `tx_id`
(owning `(agent, session)`, staged ops, state `active | committed | aborted | expired`), the
idempotency-key log, the append-only `mainLog` and the configured HMAC key; and ephemerally (RAM,
wiped by every `crashAndRestart`): the verified-session cache `ramSessions` and the in-memory read
view `cache` of every transaction. Session tokens are stateless: `(agent, session, tag)` is accepted
iff `tag = mac hmacKey agent session`; several sessions may share one agent (bearer token).

The bounded model checks two sessions, a few ids / symbols / values and a bounded number of restarts;
the theorems here hold for ALL session, agent, symbol, value, idempotency-key, HMAC-key and MAC types,
EVERY MAC function, ALL request streams of any length by any number of sessions (including distinct
sessions sharing one agent) and ALL interleavings with ANY number of `crashAndRestart` steps and lease
expiries. Lean 4 core only (no Mathlib), no unproved goals, no custom axioms.

Abstraction choices (relative to Model 20): idempotency keys are an arbitrary client-chosen type `Key`
(Model 20's `(session, tx_id)` is the instance `Key := Ses × Nat`); a commit whose key already landed
mutates nothing (responses are not modelled); the volatile-counter bug only resets the counter.

1. **Monotonic, unreusable `tx_id`s** (`invNoTxIdReuse`).
   `durableTx_no_id_reuse` — every step (requests, lease expiry AND `crashAndRestart`) either leaves
   `nextTxId` and the issue history unchanged, or strictly increases `nextTxId` while issuing a `tx_id`
   that was never issued before; along every trace `nextTxId` never decreases and the history only
   grows; in every reachable state the issue history is strictly increasing in issue order (so no id
   is ever issued twice) and lies below `nextTxId`.
   `counter_witness_volatile_txid_counter` (`dtr_bug_ram_counter_reset`) — a restart that resets the
   counter re-issues `tx_id 0` to another session (the `tx 25` incident).
2. **Session binding** (`invNoCrossSessionAliasing`).
   `durableTx_no_cross_session_aliasing` — every recorded mutation (begin, stage, preview, commit,
   abort) on `tx_id` was performed by `ownerSession tx_id`; ownership is never transferred (restarts
   included); every request on `tx_id` from any other session — in particular another session of the
   SAME agent with a valid token — is refused.
   `counter_witness_agent_keyed_ownership` (`dtr_bug_agent_only_ownership`).
3. **Crash-durable staging** (`invAckedStageDurable`).
   `durableTx_stage_survives_crash` — `crashAndRestart` keeps every staged op, state and owner, does
   not depend on the pre-crash RAM at all, and rebuilds the read view from durable rows; along every
   trace the ops acknowledged to a still-open transaction are a prefix of its current staged ops, and
   the served view equals them.
   `counter_witness_drop_staged_on_crash` (`dtr_bug_drop_staged_on_crash`).
4. **Idempotent commit** (`invIdempotentCommit`).
   `durableTx_idempotent_commit` — in every reachable state the idempotency keys of `mainLog` are
   pairwise distinct (at most one commit per key ever lands; `mainLog` is append-only), no `tx_id` is
   committed twice, and a commit carrying an already-landed key mutates nothing.
   `counter_witness_volatile_idempotency_cache` (`dtr_bug_idem_log_in_ram`).
5. **Restart-transparent HMAC sessions** (`invSessionSurvivesRestart`).
   `durableTx_session_transparent` — a token valid before `crashAndRestart` resolves to the identical
   `(agent, session)` immediately after it; resolution ignores all RAM state; and along every trace
   every token resolves exactly as before.
   `counter_witness_ram_session_table` (`dtr_bug_ram_session_table`) and
   `counter_witness_rotating_hmac_key`.
6. **Non-vacuity.** `durableTx_nonvacuity_witness` — `login` ×2 (same agent) → `beginTx` → `stage` →
   `crashAndRestart` → `commit` is reachable and lands the staged op, while the second session (same
   agent, valid token) is refused on that `tx_id` for stage, preview, commit and abort.
-/

namespace SACE.DurableTxRestart

/-! ## Point update, traces, list helpers -/

def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- Reflexive-transitive closure of a step relation, from a fixed start state. -/
inductive Star {σ : Type} (R : σ → σ → Prop) (s : σ) : σ → Prop where
  | refl : Star R s s
  | tail {t u : σ} : Star R s t → R t u → Star R s u

theorem Star.induct_inv {σ : Type} {R : σ → σ → Prop} (P : σ → Prop)
    (hstep : ∀ s t, R s t → P s → P t) {s t : σ} (h : Star R s t) (hs : P s) : P t := by
  induction h with
  | refl => exact hs
  | tail _ hr ih => exact hstep _ _ hr ih

theorem Star.trans {σ : Type} {R : σ → σ → Prop} {a b c : σ} (h1 : Star R a b) (h2 : Star R b c) :
    Star R a c := by
  induction h2 with
  | refl => exact h1
  | tail _ hr ih => exact Star.tail ih hr

theorem prefix_trans {α : Type} {a b c : List α} (h1 : a <+: b) (h2 : b <+: c) : a <+: c := by
  obtain ⟨u, rfl⟩ := h1
  obtain ⟨w, rfl⟩ := h2
  exact ⟨u ++ w, by simp⟩

theorem suffix_trans {α : Type} {a b c : List α} (h1 : a <:+ b) (h2 : b <:+ c) : a <:+ c := by
  obtain ⟨u, rfl⟩ := h1
  obtain ⟨w, rfl⟩ := h2
  exact ⟨w ++ u, by simp⟩

theorem nodup_of_desc {l : List Nat} (h : l.Pairwise (fun a b => b < a)) : l.Nodup := by
  induction l with
  | nil => exact List.nodup_nil
  | cons a l ih =>
      rw [List.pairwise_cons] at h
      exact List.nodup_cons.2 ⟨fun hm => Nat.lt_irrefl _ (h.1 a hm), ih h.2⟩

/-! ## The durable server model -/

inductive TxStatus where
  | active | committed | aborted | expired
  deriving DecidableEq, Repr

/-- Kinds of recorded mutations on a transaction. -/
inductive Op where
  | beginOp | stageOp | previewOp | commitOp | abortOp
  deriving DecidableEq, Repr

/-- A stateless session token: the agent and session it names and its HMAC tag. -/
structure Tok (Ag Ses M : Type) where
  agent : Ag
  session : Ses
  tag : M

/-- Server state. Everything except `ramSessions` and `cache` is durable (committed to SQLite
    before a request is acknowledged); `ramSessions` (verified-session cache) and `cache` (in-memory
    read view of each transaction) live in RAM. -/
structure St (Ses Ag Sym Val Key K : Type) where
  hmacKey : K
  nextTxId : Nat
  allocated : List Nat
  ownerSession : Nat → Option Ses
  ownerAgent : Nat → Option Ag
  status : Nat → Option TxStatus
  staged : Nat → List (Sym × Val)
  idemDone : List Key
  mainLog : List (Nat × Key × List (Sym × Val))
  events : List (Ses × Nat × Op)
  ramSessions : List Ses
  cache : Nat → List (Sym × Val)

/-- Requests. Every transaction request carries a session token; `expire` is the lease reaper. -/
inductive Req (Ses Ag Sym Val Key M : Type) where
  | login (ses : Ses)
  | beginTx (tok : Tok Ag Ses M)
  | stage (tok : Tok Ag Ses M) (tid : Nat) (x : Sym) (v : Val)
  | preview (tok : Tok Ag Ses M) (tid : Nat)
  | commit (tok : Tok Ag Ses M) (tid : Nat) (k : Key)
  | abort (tok : Tok Ag Ses M) (tid : Nat)
  | expire (tid : Nat)

/-- Trace actions: a request or a crash followed by a restart. -/
inductive Act (Ses Ag Sym Val Key M : Type) where
  | req (r : Req Ses Ag Sym Val Key M)
  | crash

section Model

variable {Ses Ag Sym Val Key K M : Type} [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key]
  [DecidableEq M]

def initSt (k0 : K) : St Ses Ag Sym Val Key K :=
  { hmacKey := k0, nextTxId := 0, allocated := [], ownerSession := fun _ => none,
    ownerAgent := fun _ => none, status := fun _ => none, staged := fun _ => [], idemDone := [],
    mainLog := [], events := [], ramSessions := [], cache := fun _ => [] }

/-- Crash + restart: all RAM is lost (session cache emptied); the read view is rebuilt from the
    durable rows. The result does not depend on the pre-crash RAM. -/
def crashAndRestart (s : St Ses Ag Sym Val Key K) : St Ses Ag Sym Val Key K :=
  { s with cache := s.staged, ramSessions := [] }

/-- BUG (`dtr_bug_ram_counter_reset`): the `tx_id` counter lives in RAM and restarts at `0`. -/
def restartVolatileCounter (s : St Ses Ag Sym Val Key K) : St Ses Ag Sym Val Key K :=
  { crashAndRestart s with nextTxId := 0 }

/-- BUG (`dtr_bug_idem_log_in_ram`): the idempotency-key log lives in RAM. -/
def restartVolatileIdem (s : St Ses Ag Sym Val Key K) : St Ses Ag Sym Val Key K :=
  { crashAndRestart s with idemDone := [] }

/-- BUG (`dtr_bug_drop_staged_on_crash`): the row is durable but open txs' staged ops are RAM-only. -/
def restartDropStaged (s : St Ses Ag Sym Val Key K) : St Ses Ag Sym Val Key K :=
  { crashAndRestart s with
    staged := fun i => if s.status i = some .active then [] else s.staged i
    cache := fun i => if s.status i = some .active then [] else s.staged i }

/-- BUG: the HMAC key is regenerated on every boot. -/
def restartRotateKey (k' : K) (s : St Ses Ag Sym Val Key K) : St Ses Ag Sym Val Key K :=
  { crashAndRestart s with hmacKey := k' }

/-- BUG (`dtr_bug_ram_session_table`): sessions are looked up in the RAM cache, not HMAC-verified. -/
def authRam (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) : Bool :=
  decide (tok.session ∈ s.ramSessions)

/-- The correct mutation guard: authenticated, the row is bound to the token's `(agent, session)`,
    still open. -/
def ownGuard (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (tid : Nat) : Bool :=
  au s tok && decide (s.ownerAgent tid = some tok.agent) &&
    decide (s.ownerSession tid = some tok.session) && decide (s.status tid = some .active)

/-- BUG (`dtr_bug_agent_only_ownership`): ownership checks the agent only, not the session. -/
def agentGuard (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (tid : Nat) : Bool :=
  au s tok && decide (s.ownerAgent tid = some tok.agent) && decide (s.status tid = some .active)

/-- Request processing; `none` = refused (state unchanged). `au` authenticates, `g` guards
    mutations of an existing transaction. -/
def process (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (g : St Ses Ag Sym Val Key K → Tok Ag Ses M → Nat → Bool)
    (s : St Ses Ag Sym Val Key K) : Req Ses Ag Sym Val Key M → Option (St Ses Ag Sym Val Key K)
  | .login ses => some { s with ramSessions := ses :: s.ramSessions }
  | .beginTx tok =>
      if au s tok = true then
        some { s with
          nextTxId := s.nextTxId + 1
          allocated := s.nextTxId :: s.allocated
          ownerSession := upd s.ownerSession s.nextTxId (some tok.session)
          ownerAgent := upd s.ownerAgent s.nextTxId (some tok.agent)
          status := upd s.status s.nextTxId (some .active)
          staged := upd s.staged s.nextTxId []
          cache := upd s.cache s.nextTxId []
          events := (tok.session, s.nextTxId, .beginOp) :: s.events }
      else none
  | .stage tok tid x v =>
      if g s tok tid = true then
        some { s with
          staged := upd s.staged tid (s.staged tid ++ [(x, v)])
          cache := upd s.cache tid (s.cache tid ++ [(x, v)])
          events := (tok.session, tid, .stageOp) :: s.events }
      else none
  | .preview tok tid =>
      if g s tok tid = true then some { s with events := (tok.session, tid, .previewOp) :: s.events }
      else none
  | .commit tok tid k =>
      if g s tok tid = true then
        if k ∈ s.idemDone then some s
        else
          some { s with
            status := upd s.status tid (some .committed)
            idemDone := k :: s.idemDone
            mainLog := (tid, k, s.cache tid) :: s.mainLog
            events := (tok.session, tid, .commitOp) :: s.events }
      else none
  | .abort tok tid =>
      if g s tok tid = true then
        some { s with
          status := upd s.status tid (some .aborted)
          events := (tok.session, tid, .abortOp) :: s.events }
      else none
  | .expire tid =>
      if s.status tid = some .active then some { s with status := upd s.status tid (some .expired) }
      else none

/-- Server steps: any accepted request, or a crash + restart (`rst`), at any time. -/
inductive Step (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (g : St Ses Ag Sym Val Key K → Tok Ag Ses M → Nat → Bool)
    (rst : St Ses Ag Sym Val Key K → St Ses Ag Sym Val Key K) :
    St Ses Ag Sym Val Key K → St Ses Ag Sym Val Key K → Prop where
  | req (s t : St Ses Ag Sym Val Key K) (r : Req Ses Ag Sym Val Key M) :
      process au g s r = some t → Step au g rst s t
  | crash (s : St Ses Ag Sym Val Key K) : Step au g rst s (rst s)

/-- Executable trace runner (used for the concrete witnesses). -/
def runActs (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (g : St Ses Ag Sym Val Key K → Tok Ag Ses M → Nat → Bool)
    (rst : St Ses Ag Sym Val Key K → St Ses Ag Sym Val Key K) :
    St Ses Ag Sym Val Key K → List (Act Ses Ag Sym Val Key M) → Option (St Ses Ag Sym Val Key K)
  | s, [] => some s
  | s, .req r :: as => (process au g s r).bind (fun t => runActs au g rst t as)
  | s, .crash :: as => runActs au g rst (rst s) as

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq M] in
theorem runActs_star (au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool)
    (g : St Ses Ag Sym Val Key K → Tok Ag Ses M → Nat → Bool)
    (rst : St Ses Ag Sym Val Key K → St Ses Ag Sym Val Key K)
    (as : List (Act Ses Ag Sym Val Key M)) :
    ∀ s t, runActs au g rst s as = some t → Star (Step au g rst) s t := by
  induction as with
  | nil =>
      intro s t h
      simp only [runActs] at h
      cases h
      exact Star.refl
  | cons a as ih =>
      intro s t h
      cases a with
      | req r =>
          simp only [runActs] at h
          cases hp : process au g s r with
          | none => rw [hp] at h; cases h
          | some u =>
              rw [hp] at h
              exact Star.trans (Star.tail Star.refl (Step.req s u r hp)) (ih u t h)
      | crash =>
          simp only [runActs] at h
          exact Star.trans (Star.tail Star.refl (Step.crash s)) (ih _ t h)

omit [DecidableEq Key] [DecidableEq M] in
theorem ownGuard_spec {au : St Ses Ag Sym Val Key K → Tok Ag Ses M → Bool}
    {s : St Ses Ag Sym Val Key K} {tok : Tok Ag Ses M} {tid : Nat}
    (h : ownGuard au s tok tid = true) :
    au s tok = true ∧ s.ownerAgent tid = some tok.agent ∧ s.ownerSession tid = some tok.session ∧
      s.status tid = some .active := by
  unfold ownGuard at h
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact ⟨h.1.1.1, h.1.1.2, h.1.2, h.2⟩

/-! ## The reachable-state invariant -/

structure Inv (s : St Ses Ag Sym Val Key K) : Prop where
  fresh : ∀ i, s.nextTxId ≤ i → s.ownerSession i = none ∧ s.status i = none
  below : ∀ i ∈ s.allocated, i < s.nextTxId
  desc : s.allocated.Pairwise (fun a b => b < a)
  owned : ∀ e ∈ s.events, s.ownerSession e.2.1 = some e.1
  idem : s.mainLog.map (fun e => e.2.1) = s.idemDone
  idemNodup : s.idemDone.Nodup
  logged : ∀ e ∈ s.mainLog, s.status e.1 = some .committed
  logNodup : (s.mainLog.map (fun e => e.1)).Nodup
  coh : s.cache = s.staged

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key] in
theorem inv_init (k0 : K) : Inv (initSt k0 : St Ses Ag Sym Val Key K) :=
  ⟨fun _ _ => ⟨rfl, rfl⟩, fun _ h => (by simp [initSt] at h), List.Pairwise.nil,
   fun _ h => (by simp [initSt] at h), rfl, List.nodup_nil, fun _ h => (by simp [initSt] at h),
   List.nodup_nil, rfl⟩

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key] in
theorem fresh_upd {s : St Ses Ag Sym Val Key K} (hi : Inv s) {tid : Nat}
    (hact : s.status tid = some .active) (st : TxStatus) :
    ∀ i, s.nextTxId ≤ i → s.ownerSession i = none ∧ upd s.status tid (some st) i = none := by
  intro i hle
  have hf := hi.fresh i hle
  have hne : i ≠ tid := by
    intro he
    rw [he, hact] at hf
    cases hf.2
  rw [upd_other _ _ hne]
  exact hf

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key] in
theorem logged_upd {s : St Ses Ag Sym Val Key K} (hi : Inv s) {tid : Nat}
    (hact : s.status tid = some .active) (st : TxStatus) :
    ∀ e ∈ s.mainLog, upd s.status tid (some st) e.1 = some .committed := by
  intro e he
  have hl := hi.logged e he
  have hne : e.1 ≠ tid := by
    intro heq
    rw [heq, hact] at hl
    cases hl
  rw [upd_other _ _ hne]
  exact hl

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key] in
theorem keep_case {s t : St Ses Ag Sym Val Key K} {tid : Nat} (hne : s.status tid ≠ none)
    (hst : t.status tid = s.status tid) (hsg : t.staged tid = s.staged tid) :
    t.status tid ≠ none ∧
      (t.status tid = some .active → s.status tid = some .active ∧ s.staged tid <+: t.staged tid) := by
  rw [hst, hsg]
  exact ⟨hne, fun h => ⟨h, ⟨[], List.append_nil _⟩⟩⟩

omit [DecidableEq Ses] [DecidableEq Ag] [DecidableEq Key] in
theorem close_case {s t : St Ses Ag Sym Val Key K} {tid tid' : Nat} (st : TxStatus)
    (hst' : st ≠ .active) (hne : s.status tid ≠ none)
    (hst : t.status = upd s.status tid' (some st)) (hsg : t.staged = s.staged) :
    t.status tid ≠ none ∧
      (t.status tid = some .active → s.status tid = some .active ∧ s.staged tid <+: t.staged tid) := by
  by_cases hid : tid = tid'
  · subst hid
    rw [hst, upd_same]
    refine ⟨fun h => (by cases h), fun h => ?_⟩
    cases h
    exact absurd rfl hst'
  · apply keep_case hne
    · rw [hst, upd_other _ _ hid]
    · rw [hsg]

variable (mac : K → Ag → Ses → M)

/-- Stateless HMAC authentication: the tag is the HMAC, under the configured key, of exactly the
    token's `(agent, session)` pair. No server-side session table is consulted. -/
def authed (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) : Bool :=
  decide (tok.tag = mac s.hmacKey tok.agent tok.session)

/-- The identity a token resolves to (`none` = 401). -/
def resolve (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) : Option (Ag × Ses) :=
  if authed mac s tok = true then some (tok.agent, tok.session) else none

/-- Reachable from a fresh server with HMAC key `k0` under the real protocol. -/
abbrev Reach (k0 : K) (s : St Ses Ag Sym Val Key K) : Prop :=
  Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) (initSt k0) s

theorem inv_process (s t : St Ses Ag Sym Val Key K) (r : Req Ses Ag Sym Val Key M) (hi : Inv s)
    (h : process (authed mac) (ownGuard (authed mac)) s r = some t) : Inv t := by
  cases r with
  | login _ =>
      simp only [process] at h
      cases h
      exact ⟨hi.fresh, hi.below, hi.desc, hi.owned, hi.idem, hi.idemNodup, hi.logged, hi.logNodup,
        hi.coh⟩
  | beginTx tok =>
      simp only [process] at h
      split at h
      · cases h
        refine ⟨?_, ?_, ?_, ?_, hi.idem, hi.idemNodup, ?_, hi.logNodup, ?_⟩
        · intro i hle
          dsimp only at hle ⊢
          have hne : i ≠ s.nextTxId := by omega
          have hf := hi.fresh i (by omega)
          rw [upd_other _ _ hne, upd_other _ _ hne]
          exact hf
        · intro i hm
          dsimp only at hm ⊢
          rcases List.mem_cons.1 hm with rfl | hm
          · omega
          · have := hi.below i hm
            omega
        · dsimp only
          exact List.pairwise_cons.2 ⟨fun b hb => hi.below b hb, hi.desc⟩
        · intro e he
          dsimp only at he ⊢
          rcases List.mem_cons.1 he with rfl | he
          · exact upd_same _ _ _
          · have h1 := hi.owned e he
            have hne : e.2.1 ≠ s.nextTxId := by
              intro heq
              rw [heq, (hi.fresh _ (Nat.le_refl _)).1] at h1
              cases h1
            rw [upd_other _ _ hne]
            exact h1
        · intro e he
          dsimp only
          have hl := hi.logged e he
          have hne : e.1 ≠ s.nextTxId := by
            intro heq
            rw [heq, (hi.fresh _ (Nat.le_refl _)).2] at hl
            cases hl
          rw [upd_other _ _ hne]
          exact hl
        · dsimp only
          rw [hi.coh]
      · cases h
  | stage tok tid x v =>
      simp only [process] at h
      split at h
      · rename_i hg
        obtain ⟨_, _, hown, _⟩ := ownGuard_spec hg
        cases h
        refine ⟨hi.fresh, hi.below, hi.desc, ?_, hi.idem, hi.idemNodup, hi.logged, hi.logNodup, ?_⟩
        · intro e he
          dsimp only at he
          rcases List.mem_cons.1 he with rfl | he
          · exact hown
          · exact hi.owned e he
        · show upd s.cache tid (s.cache tid ++ [(x, v)]) = upd s.staged tid (s.staged tid ++ [(x, v)])
          rw [hi.coh]
      · cases h
  | preview tok tid =>
      simp only [process] at h
      split at h
      · rename_i hg
        obtain ⟨_, _, hown, _⟩ := ownGuard_spec hg
        cases h
        refine ⟨hi.fresh, hi.below, hi.desc, ?_, hi.idem, hi.idemNodup, hi.logged, hi.logNodup,
          hi.coh⟩
        intro e he
        dsimp only at he
        rcases List.mem_cons.1 he with rfl | he
        · exact hown
        · exact hi.owned e he
      · cases h
  | commit tok tid k =>
      simp only [process] at h
      split at h
      · rename_i hg
        obtain ⟨_, _, hown, hact⟩ := ownGuard_spec hg
        split at h
        · cases h
          exact hi
        · rename_i hk
          cases h
          refine ⟨fresh_upd hi hact _, hi.below, hi.desc, ?_, ?_,
            List.nodup_cons.2 ⟨hk, hi.idemNodup⟩, ?_, ?_, hi.coh⟩
          · intro e he
            dsimp only at he
            rcases List.mem_cons.1 he with rfl | he
            · exact hown
            · exact hi.owned e he
          · show k :: s.mainLog.map (fun e => e.2.1) = k :: s.idemDone
            rw [hi.idem]
          · intro e he
            dsimp only at he ⊢
            rcases List.mem_cons.1 he with rfl | he
            · exact upd_same _ _ _
            · exact logged_upd hi hact _ e he
          · show (tid :: s.mainLog.map (fun e => e.1)).Nodup
            refine List.nodup_cons.2 ⟨fun hm => ?_, hi.logNodup⟩
            obtain ⟨e, he, heq⟩ := List.mem_map.1 hm
            have h2 := hi.logged e he
            rw [show e.1 = tid from heq, hact] at h2
            cases h2
      · cases h
  | abort tok tid =>
      simp only [process] at h
      split at h
      · rename_i hg
        obtain ⟨_, _, hown, hact⟩ := ownGuard_spec hg
        cases h
        refine ⟨fresh_upd hi hact _, hi.below, hi.desc, ?_, hi.idem, hi.idemNodup,
          logged_upd hi hact _, hi.logNodup, hi.coh⟩
        intro e he
        dsimp only at he
        rcases List.mem_cons.1 he with rfl | he
        · exact hown
        · exact hi.owned e he
      · cases h
  | expire tid =>
      simp only [process] at h
      split at h
      · rename_i hact
        cases h
        exact ⟨fresh_upd hi hact _, hi.below, hi.desc, hi.owned, hi.idem, hi.idemNodup,
          logged_upd hi hact _, hi.logNodup, hi.coh⟩
      · cases h

theorem inv_step (s t : St Ses Ag Sym Val Key K)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) (hi : Inv s) : Inv t := by
  cases h with
  | req _ r hr => exact inv_process mac s t r hi hr
  | crash =>
      exact ⟨hi.fresh, hi.below, hi.desc, hi.owned, hi.idem, hi.idemNodup, hi.logged, hi.logNodup,
        rfl⟩

theorem reach_inv {k0 : K} {s : St Ses Ag Sym Val Key K} (h : Reach mac k0 s) : Inv s :=
  Star.induct_inv Inv (fun a b hab ha => inv_step mac a b hab ha) h (inv_init k0)

/-! ## 1. Monotonic, unreusable `tx_id`s -/

theorem step_counter (s t : St Ses Ag Sym Val Key K)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) :
    (t.nextTxId = s.nextTxId ∧ t.allocated = s.allocated) ∨
    (t.nextTxId = s.nextTxId + 1 ∧ t.allocated = s.nextTxId :: s.allocated) := by
  cases h with
  | crash => exact Or.inl ⟨rfl, rfl⟩
  | req _ r hr =>
      cases r <;> simp only [process] at hr <;> (repeat' split at hr) <;> cases hr <;>
        first
          | exact Or.inl ⟨rfl, rfl⟩
          | exact Or.inr ⟨rfl, rfl⟩

theorem star_counter {s t : St Ses Ag Sym Val Key K}
    (h : Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t) :
    s.nextTxId ≤ t.nextTxId ∧ s.allocated <:+ t.allocated := by
  induction h with
  | refl => exact ⟨Nat.le_refl _, ⟨[], rfl⟩⟩
  | tail _ hst ih =>
      obtain ⟨ih1, ih2⟩ := ih
      rcases step_counter mac _ _ hst with ⟨h1, h2⟩ | ⟨h1, h2⟩
      · refine ⟨by omega, ?_⟩
        rw [h2]
        exact ih2
      · refine ⟨by omega, ?_⟩
        rw [h2]
        exact suffix_trans ih2 ⟨[_], rfl⟩

/-- **Theorem 1 (Monotonic, Unreusable `tx_id`s):** for EVERY HMAC key and MAC function, every step
    from a reachable state — any accepted request by any session, a lease expiry, or
    `crashAndRestart` — either leaves `nextTxId` and the issue history untouched, or strictly
    increases `nextTxId` and issues the id `nextTxId`, which was NEVER issued before. Along every
    trace of any length (arbitrarily many restarts) `nextTxId` never decreases and the history only
    grows; in every reachable state the history (newest first) is strictly decreasing — i.e. ids are
    issued in strictly increasing order, so none is issued twice — and lies below `nextTxId`. -/
theorem durableTx_no_id_reuse (k0 : K) :
    (∀ s t : St Ses Ag Sym Val Key K, Reach mac k0 s →
      Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t →
      (t.nextTxId = s.nextTxId ∧ t.allocated = s.allocated) ∨
      (s.nextTxId < t.nextTxId ∧ t.allocated = s.nextTxId :: s.allocated ∧
        s.nextTxId ∉ s.allocated)) ∧
    (∀ s t : St Ses Ag Sym Val Key K,
      Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t →
      s.nextTxId ≤ t.nextTxId ∧ s.allocated <:+ t.allocated) ∧
    (∀ s : St Ses Ag Sym Val Key K, Reach mac k0 s →
      s.allocated.Pairwise (fun a b => b < a) ∧ s.allocated.Nodup ∧
        ∀ i ∈ s.allocated, i < s.nextTxId) := by
  refine ⟨fun s t hs hst => ?_, fun s t h => star_counter mac h, fun s hs => ?_⟩
  · have hi := reach_inv mac hs
    rcases step_counter mac s t hst with h | ⟨h1, h2⟩
    · exact Or.inl h
    · exact Or.inr ⟨by omega, h2, fun hm => Nat.lt_irrefl _ (hi.below _ hm)⟩
  · have hi := reach_inv mac hs
    exact ⟨hi.desc, nodup_of_desc hi.desc, hi.below⟩

/-! ## 2. Session binding -/

theorem owner_stable_step (s t : St Ses Ag Sym Val Key K) (hi : Inv s)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) (tid : Nat) (o : Ses)
    (ho : s.ownerSession tid = some o) : t.ownerSession tid = some o := by
  cases h with
  | crash => exact ho
  | req _ r hr =>
      cases r <;> simp only [process] at hr <;> (repeat' split at hr) <;> cases hr <;>
        first
          | exact ho
          | skip
      all_goals
        have hne : tid ≠ s.nextTxId := by
          intro he
          rw [he, (hi.fresh _ (Nat.le_refl _)).1] at ho
          cases ho
        show upd s.ownerSession s.nextTxId _ tid = some o
        rw [upd_other _ _ hne]
        exact ho

theorem owner_stable {k0 : K} {s t : St Ses Ag Sym Val Key K} (hs : Reach mac k0 s)
    (h : Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t) :
    ∀ tid o, s.ownerSession tid = some o → t.ownerSession tid = some o := by
  induction h with
  | refl => exact fun _ _ ho => ho
  | tail hst hstep ih =>
      intro tid o ho
      exact owner_stable_step mac _ _ (reach_inv mac (Star.trans hs hst)) hstep tid o (ih tid o ho)

theorem refuse_foreign (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (tid : Nat)
    (hne : s.ownerSession tid ≠ some tok.session) :
    (∀ (x : Sym) (v : Val),
      process (authed mac) (ownGuard (authed mac)) s (.stage tok tid x v) = none) ∧
    process (authed mac) (ownGuard (authed mac)) s (.preview tok tid) = none ∧
    (∀ k : Key, process (authed mac) (ownGuard (authed mac)) s (.commit tok tid k) = none) ∧
    process (authed mac) (ownGuard (authed mac)) s (.abort tok tid) = none := by
  have hg : ownGuard (authed mac) s tok tid = false := by
    cases hg : ownGuard (authed mac) s tok tid with
    | false => rfl
    | true => exact absurd (ownGuard_spec hg).2.2.1 hne
  refine ⟨fun x v => ?_, ?_, fun k => ?_, ?_⟩ <;> simp [process, hg]

/-- **Theorem 2 (No Cross-Session Aliasing):** in EVERY reachable state (any requests by any
    sessions, any number of restarts and expiries) every recorded mutation `(session, tx_id, op)` —
    begin, stage, preview, commit, abort — was performed by `ownerSession tx_id`; the owning session
    of a `tx_id` is never changed along any later trace (restarts included); and every stage /
    preview / commit / abort on `tx_id` by a token whose session is not the owner is refused — even
    when that token is validly signed for the very same agent as the owner. -/
theorem durableTx_no_cross_session_aliasing (k0 : K) :
    (∀ s : St Ses Ag Sym Val Key K, Reach mac k0 s →
      ∀ e ∈ s.events, s.ownerSession e.2.1 = some e.1) ∧
    (∀ s t : St Ses Ag Sym Val Key K, Reach mac k0 s →
      Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t →
      ∀ tid o, s.ownerSession tid = some o → t.ownerSession tid = some o) ∧
    (∀ (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (tid : Nat) (o : Ses),
      s.ownerSession tid = some o → tok.session ≠ o →
      (∀ (x : Sym) (v : Val),
        process (authed mac) (ownGuard (authed mac)) s (.stage tok tid x v) = none) ∧
      process (authed mac) (ownGuard (authed mac)) s (.preview tok tid) = none ∧
      (∀ k : Key, process (authed mac) (ownGuard (authed mac)) s (.commit tok tid k) = none) ∧
      process (authed mac) (ownGuard (authed mac)) s (.abort tok tid) = none) := by
  refine ⟨fun s hs => (reach_inv mac hs).owned, fun s t hs h => owner_stable mac hs h, ?_⟩
  intro s tok tid o ho hne
  apply refuse_foreign
  rw [ho]
  intro he
  cases he
  exact hne rfl

/-! ## 3. Crash-durable staging -/

theorem stage_step (s t : St Ses Ag Sym Val Key K) (hi : Inv s)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) (tid : Nat)
    (hne : s.status tid ≠ none) :
    t.status tid ≠ none ∧
      (t.status tid = some .active → s.status tid = some .active ∧ s.staged tid <+: t.staged tid) := by
  cases h with
  | crash => exact keep_case hne rfl rfl
  | req _ r hr =>
      cases r with
      | login _ =>
          simp only [process] at hr
          cases hr
          exact keep_case hne rfl rfl
      | beginTx _ =>
          simp only [process] at hr
          split at hr
          · cases hr
            have hid : tid ≠ s.nextTxId := fun he =>
              hne (by rw [he]; exact (hi.fresh _ (Nat.le_refl _)).2)
            exact keep_case hne (upd_other _ _ hid) (upd_other _ _ hid)
          · cases hr
      | stage _ tid' x v =>
          simp only [process] at hr
          split at hr
          · cases hr
            by_cases hid : tid = tid'
            · subst hid
              refine ⟨hne, fun h => ⟨h, ?_⟩⟩
              dsimp only
              rw [upd_same]
              exact ⟨[(x, v)], rfl⟩
            · exact keep_case hne rfl (upd_other _ _ hid)
          · cases hr
      | preview _ _ =>
          simp only [process] at hr
          split at hr
          · cases hr
            exact keep_case hne rfl rfl
          · cases hr
      | commit _ _ _ =>
          simp only [process] at hr
          split at hr
          · split at hr
            · cases hr
              exact keep_case hne rfl rfl
            · cases hr
              exact close_case .committed (by decide) hne rfl rfl
          · cases hr
      | abort _ _ =>
          simp only [process] at hr
          split at hr
          · cases hr
            exact close_case .aborted (by decide) hne rfl rfl
          · cases hr
      | expire _ =>
          simp only [process] at hr
          split at hr
          · cases hr
            exact close_case .expired (by decide) hne rfl rfl
          · cases hr

theorem stage_persists {k0 : K} {s t : St Ses Ag Sym Val Key K} (hs : Reach mac k0 s)
    (h : Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t) (tid : Nat)
    (hact : s.status tid = some .active) :
    t.status tid ≠ none ∧ (t.status tid = some .active → s.staged tid <+: t.staged tid) := by
  induction h with
  | refl => exact ⟨(by rw [hact]; exact fun h => (by cases h)), fun _ => ⟨[], List.append_nil _⟩⟩
  | tail hst hstep ih =>
      obtain ⟨ih1, ih2⟩ := ih
      have hi := reach_inv mac (Star.trans hs hst)
      obtain ⟨h1, h2⟩ := stage_step mac _ _ hi hstep tid ih1
      exact ⟨h1, fun ha => prefix_trans (ih2 (h2 ha).1) (h2 ha).2⟩

/-- **Theorem 3 (Crash-Durable Staging):** `crashAndRestart` keeps every transaction's staged ops,
    state and owner, empties the RAM session cache, rebuilds the read view from the durable rows,
    and does not depend on the pre-crash RAM at all. In every reachable state the served view equals
    the durable staged ops, and along EVERY trace (any requests by any sessions, any number of
    restarts and expiries) the ops acknowledged to a transaction that is still open are a prefix of
    its current staged ops — nothing acknowledged is ever lost or altered while the tx is open. -/
theorem durableTx_stage_survives_crash (k0 : K) :
    (∀ (s : St Ses Ag Sym Val Key K) (tid : Nat),
      (crashAndRestart s).staged tid = s.staged tid ∧ (crashAndRestart s).status tid = s.status tid ∧
      (crashAndRestart s).ownerSession tid = s.ownerSession tid ∧
      (crashAndRestart s).ownerAgent tid = s.ownerAgent tid ∧
      (crashAndRestart s).cache tid = s.staged tid ∧ (crashAndRestart s).ramSessions = []) ∧
    (∀ (s : St Ses Ag Sym Val Key K) (c : Nat → List (Sym × Val)) (rs : List Ses),
      crashAndRestart { s with cache := c, ramSessions := rs } = crashAndRestart s) ∧
    (∀ s : St Ses Ag Sym Val Key K, Reach mac k0 s → s.cache = s.staged) ∧
    (∀ (s t : St Ses Ag Sym Val Key K) (tid : Nat), Reach mac k0 s →
      Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t →
      s.status tid = some .active → t.status tid = some .active →
      s.staged tid <+: t.staged tid ∧ t.cache tid = t.staged tid) := by
  refine ⟨fun _ _ => ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩, fun _ _ _ => rfl,
    fun s hs => (reach_inv mac hs).coh, ?_⟩
  intro s t tid hs h hact hact'
  exact ⟨(stage_persists mac hs h tid hact).2 hact',
    congrFun (reach_inv mac (Star.trans hs h)).coh tid⟩

/-! ## 4. Idempotent commit -/

theorem step_log (s t : St Ses Ag Sym Val Key K)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) :
    t.mainLog = s.mainLog ∨ ∃ e, t.mainLog = e :: s.mainLog := by
  cases h with
  | crash => exact Or.inl rfl
  | req _ r hr =>
      cases r <;> simp only [process] at hr <;> (repeat' split at hr) <;> cases hr <;>
        first
          | exact Or.inl rfl
          | exact Or.inr ⟨_, rfl⟩

/-- **Theorem 4 (Idempotent Commit):** in EVERY reachable state (any retries, any sessions, any
    number of restarts between retries) the idempotency keys of `mainLog` are pairwise distinct —
    at most one commit per key ever lands, since `mainLog` is append-only along every trace — and no
    `tx_id` is committed twice; a commit carrying an already-landed key leaves the whole server state
    unchanged. -/
theorem durableTx_idempotent_commit (k0 : K) :
    (∀ s : St Ses Ag Sym Val Key K, Reach mac k0 s →
      (s.mainLog.map (fun e => e.2.1)).Nodup ∧ s.mainLog.map (fun e => e.2.1) = s.idemDone ∧
      (s.mainLog.map (fun e => e.1)).Nodup) ∧
    (∀ s t : St Ses Ag Sym Val Key K,
      Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t →
      s.mainLog <:+ t.mainLog) ∧
    (∀ (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (tid : Nat) (k : Key) t,
      k ∈ s.idemDone →
      process (authed mac) (ownGuard (authed mac)) s (.commit tok tid k) = some t → t = s) := by
  refine ⟨fun s hs => ?_, fun s t h => ?_, ?_⟩
  · have hi := reach_inv mac hs
    rw [hi.idem]
    exact ⟨hi.idemNodup, rfl, hi.logNodup⟩
  · induction h with
    | refl => exact ⟨[], rfl⟩
    | tail _ hst ih =>
        rcases step_log mac _ _ hst with h1 | ⟨e, h1⟩
        · rw [h1]
          exact ih
        · rw [h1]
          exact suffix_trans ih ⟨[e], rfl⟩
  · intro s tok tid k t hk h
    simp only [process, hk, ↓reduceIte] at h
    split at h
    · cases h
      rfl
    · cases h

/-! ## 5. Restart-transparent HMAC sessions -/

theorem step_key (s t : St Ses Ag Sym Val Key K)
    (h : Step (authed mac) (ownGuard (authed mac)) crashAndRestart s t) : t.hmacKey = s.hmacKey := by
  cases h with
  | crash => rfl
  | req _ r hr =>
      cases r <;> simp only [process] at hr <;> (repeat' split at hr) <;> cases hr <;> rfl

theorem star_key {s t : St Ses Ag Sym Val Key K}
    (h : Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t) :
    t.hmacKey = s.hmacKey := by
  induction h with
  | refl => rfl
  | tail _ hst ih => exact (step_key mac _ _ hst).trans ih

/-- **Theorem 5 (Restart-Transparent HMAC Sessions):** for EVERY MAC function and every state, a
    token valid before `crashAndRestart` resolves immediately after it to the identical
    `(agent, session)`; resolution is unchanged by a restart in both directions and ignores all RAM
    state (the session cache and every read view); and along EVERY trace (any requests, any number
    of restarts) every token resolves exactly as it did before. -/
theorem durableTx_session_transparent :
    (∀ (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M), authed mac s tok = true →
      resolve mac (crashAndRestart s) tok = some (tok.agent, tok.session)) ∧
    (∀ (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M),
      resolve mac (crashAndRestart s) tok = resolve mac s tok) ∧
    (∀ (s : St Ses Ag Sym Val Key K) (tok : Tok Ag Ses M) (c : Nat → List (Sym × Val))
      (rs : List Ses), resolve mac { s with cache := c, ramSessions := rs } tok = resolve mac s tok) ∧
    (∀ s t : St Ses Ag Sym Val Key K,
      Star (Step (authed mac) (ownGuard (authed mac)) crashAndRestart) s t →
      ∀ tok : Tok Ag Ses M, resolve mac t tok = resolve mac s tok) := by
  refine ⟨fun s tok h => ?_, fun _ _ => rfl, fun _ _ _ _ => rfl, fun s t h tok => ?_⟩
  · show (if authed mac s tok = true then some (tok.agent, tok.session) else none) = _
    simp [h]
  · unfold resolve authed
    rw [star_key mac h]

end Model

/-! ## 6. Non-vacuity witness and counter-witnesses -/

section Witness

abbrev WM := Nat × Nat × Nat
def wMac : Nat → Nat → Nat → WM := fun k a s => (k, a, s)
abbrev WSt := St Nat Nat Nat Nat Nat Nat
abbrev WAct := Act Nat Nat Nat Nat Nat WM

/-- Two sessions (`1`, `2`) of the SAME agent `7`, both validly signed under key `42`. -/
def tok1 : Tok Nat Nat WM := ⟨7, 1, (42, 7, 1)⟩
def tok2 : Tok Nat Nat WM := ⟨7, 2, (42, 7, 2)⟩

def goodRun (as : List WAct) : Option WSt :=
  runActs (authed wMac) (ownGuard (authed wMac)) crashAndRestart (initSt 42) as

def witnessActs : List WAct :=
  [.req (.login 1), .req (.login 2), .req (.beginTx tok1), .req (.stage tok1 0 3 9), .crash]

/-- State right after `crashAndRestart`. -/
def wBefore : WSt := (goodRun witnessActs).getD (initSt 42)
/-- State after the post-restart commit. -/
def wAfter : WSt := (goodRun (witnessActs ++ [.req (.commit tok1 0 5)])).getD (initSt 42)

/-- **Theorem 6 (Non-vacuity):** the trace `login 1` → `login 2` (same agent `7`) → `beginTx`
    (session 1 gets `tx_id 0`) → `stage 3 ↦ 9` → `crashAndRestart` → `commit` (key 5) is
    reachable. After the restart the RAM session cache is empty, yet both pre-crash tokens still
    resolve to `(7, 1)` and `(7, 2)`; the acknowledged op is still staged and served; session 2 is
    refused on `tx_id 0` for stage, preview, commit and abort; session 1's commit lands exactly
    `[(3, 9)]` on `main`. -/
theorem durableTx_nonvacuity_witness :
    Reach wMac 42 wBefore ∧ Reach wMac 42 wAfter ∧
    wBefore.ramSessions = [] ∧
    resolve wMac wBefore tok1 = some (7, 1) ∧ resolve wMac wBefore tok2 = some (7, 2) ∧
    wBefore.ownerSession 0 = some 1 ∧ wBefore.ownerAgent 0 = some 7 ∧
    wBefore.status 0 = some .active ∧
    wBefore.staged 0 = [(3, 9)] ∧ wBefore.cache 0 = [(3, 9)] ∧
    process (authed wMac) (ownGuard (authed wMac)) wBefore (.stage tok2 0 3 5) = none ∧
    process (authed wMac) (ownGuard (authed wMac)) wBefore (.preview tok2 0) = none ∧
    process (authed wMac) (ownGuard (authed wMac)) wBefore (.commit tok2 0 5) = none ∧
    process (authed wMac) (ownGuard (authed wMac)) wBefore (.abort tok2 0) = none ∧
    process (authed wMac) (ownGuard (authed wMac)) wBefore (.commit tok1 0 5) = some wAfter ∧
    wAfter.mainLog = [(0, 5, [(3, 9)])] ∧ wAfter.status 0 = some .committed := by
  refine ⟨runActs_star _ _ _ witnessActs _ _ rfl,
    runActs_star _ _ _ (witnessActs ++ [.req (.commit tok1 0 5)]) _ _ rfl,
    rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- `dtr_bug_ram_counter_reset`: a restart that resets the counter re-issues `tx_id 0` to session 2;
    session 1's recorded `begin` on `tx_id 0` now sits on a row owned by session 2. -/
def counterActs : List WAct :=
  [.req (.login 1), .req (.login 2), .req (.beginTx tok1), .crash, .req (.beginTx tok2)]

def badCounter : WSt :=
  (runActs (authed wMac) (ownGuard (authed wMac)) restartVolatileCounter (initSt 42)
    counterActs).getD (initSt 42)

theorem counter_witness_volatile_txid_counter :
    Star (Step (authed wMac) (ownGuard (authed wMac)) restartVolatileCounter) (initSt 42)
      badCounter ∧
    badCounter.allocated = [0, 0] ∧ ¬ badCounter.allocated.Nodup ∧
    badCounter.ownerSession 0 = some 2 ∧ (1, 0, Op.beginOp) ∈ badCounter.events := by
  refine ⟨runActs_star _ _ _ counterActs _ _ rfl, rfl, ?_, rfl, ?_⟩
  · intro h
    have e : badCounter.allocated = [0, 0] := rfl
    rw [e] at h
    exact (List.nodup_cons.1 h).1 (List.mem_singleton.2 rfl)
  · show (1, 0, Op.beginOp) ∈ [(2, 0, Op.beginOp), (1, 0, Op.beginOp)]
    decide

/-- `dtr_bug_agent_only_ownership`: session 2 (same agent) stages into session 1's transaction. -/
def badAgent : WSt :=
  (runActs (authed wMac) (agentGuard (authed wMac)) crashAndRestart (initSt 42)
    (witnessActs ++ [.req (.stage tok2 0 3 5)])).getD (initSt 42)

theorem counter_witness_agent_keyed_ownership :
    Star (Step (authed wMac) (agentGuard (authed wMac)) crashAndRestart) (initSt 42) badAgent ∧
    badAgent.ownerSession 0 = some 1 ∧ (2, 0, Op.stageOp) ∈ badAgent.events ∧
    badAgent.staged 0 = [(3, 9), (3, 5)] := by
  refine ⟨runActs_star _ _ _ (witnessActs ++ [.req (.stage tok2 0 3 5)]) _ _ rfl, rfl, ?_, rfl⟩
  show (2, 0, Op.stageOp) ∈ [(2, 0, Op.stageOp), (1, 0, Op.stageOp), (1, 0, Op.beginOp)]
  decide

/-- `dtr_bug_drop_staged_on_crash`: the acknowledged `3 ↦ 9` is gone after the restart and the
    commit lands an empty change set; the real protocol lands `[(3, 9)]`. -/
def badDrop : WSt :=
  (runActs (authed wMac) (ownGuard (authed wMac)) restartDropStaged (initSt 42)
    (witnessActs ++ [.req (.commit tok1 0 5)])).getD (initSt 42)

theorem counter_witness_drop_staged_on_crash :
    Star (Step (authed wMac) (ownGuard (authed wMac)) restartDropStaged) (initSt 42) badDrop ∧
    badDrop.mainLog = [(0, 5, [])] ∧ wAfter.mainLog = [(0, 5, [(3, 9)])] := by
  exact ⟨runActs_star _ _ _ (witnessActs ++ [.req (.commit tok1 0 5)]) _ _ rfl, rfl, rfl⟩

/-- A retry of commit key `5` in a fresh transaction after a restart. -/
def idemActs : List WAct :=
  [.req (.login 1), .req (.beginTx tok1), .req (.stage tok1 0 3 9), .req (.commit tok1 0 5),
   .crash, .req (.beginTx tok1), .req (.stage tok1 1 3 9), .req (.commit tok1 1 5)]

def badIdem : WSt :=
  (runActs (authed wMac) (ownGuard (authed wMac)) restartVolatileIdem (initSt 42)
    idemActs).getD (initSt 42)
def goodIdem : WSt := (goodRun idemActs).getD (initSt 42)

/-- `dtr_bug_idem_log_in_ram`: the retried key `5` lands twice; with the durable key log the
    retry lands nothing. -/
theorem counter_witness_volatile_idempotency_cache :
    Star (Step (authed wMac) (ownGuard (authed wMac)) restartVolatileIdem) (initSt 42) badIdem ∧
    badIdem.mainLog.map (fun e => e.2.1) = [5, 5] ∧
    ¬ (badIdem.mainLog.map (fun e => e.2.1)).Nodup ∧
    Reach wMac 42 goodIdem ∧ goodIdem.mainLog.map (fun e => e.2.1) = [5] := by
  refine ⟨runActs_star _ _ _ idemActs _ _ rfl, rfl, ?_, runActs_star _ _ _ idemActs _ _ rfl, rfl⟩
  intro h
  have e : badIdem.mainLog.map (fun e => e.2.1) = [5, 5] := rfl
  rw [e] at h
  exact (List.nodup_cons.1 h).1 (List.mem_singleton.2 rfl)

/-- `dtr_bug_ram_session_table`: authenticating from the RAM cache rejects session 1's validly
    signed pre-crash token after the restart, so its commit is refused. -/
def ramActs : List WAct :=
  [.req (.login 1), .req (.beginTx tok1), .req (.stage tok1 0 3 9), .crash]

abbrev wAuthRam : WSt → Tok Nat Nat WM → Bool := authRam

def badRam : WSt :=
  (runActs wAuthRam (ownGuard wAuthRam) crashAndRestart (initSt 42) ramActs).getD (initSt 42)

theorem counter_witness_ram_session_table :
    Star (Step wAuthRam (ownGuard wAuthRam) crashAndRestart) (initSt 42) badRam ∧
    authed wMac badRam tok1 = true ∧ wAuthRam badRam tok1 = false ∧
    process wAuthRam (ownGuard wAuthRam) badRam (.commit tok1 0 5) = none := by
  exact ⟨runActs_star _ _ _ ramActs _ _ rfl, rfl, rfl, rfl⟩

/-- Counter-witness (rotating HMAC key): a restart that regenerates the key invalidates session 1's
    live token; the durable-key restart keeps it valid. -/
theorem counter_witness_rotating_hmac_key :
    authed wMac wBefore tok1 = true ∧ authed wMac (restartRotateKey 43 wBefore) tok1 = false ∧
    authed wMac (crashAndRestart wBefore) tok1 = true := by
  exact ⟨rfl, rfl, rfl⟩

end Witness

end SACE.DurableTxRestart
