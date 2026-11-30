/-!
# SACE Proof 19: Atomic Live Adapter Promotion (Unbounded)

Mirrors `models/adapter_promotion.qnt` and `crates/sace-server/src/promote.rs` /
`RepoRegistry::add_adapters` for ANY container type `Ctr`, ANY agent type `Agent`, ANY language
type `Lang`, and ANY unbounded interleaving of promotion attempts (each adding a fresh language),
agent transactions, and crash-restarts.

A promotion is a multi-step protocol (each step its own transition, so a crash may hit any gap):

* `requestOk` / `requestFail` / `reject`: RBAC, then the gate. `requestOk` records the new
  adapter's projection `proj` of every candidate and requires the byte-exact gate
  `proj c = bytes c`; any spawn / import / diagnostic / byte failure is `requestFail`
  (`422`, nothing mutated).
* `writeJournal`: the write-ahead intent `{repo}.promotion.json`.
* `commitOk` / `commitConflict`: ONE MVCC commit on `main` (candidates re-languaged, their
  `sym_ver` bumped) or, when a candidate's `sym_ver` moved since validation, a conflict that
  writes nothing and drops the journal.
* `persist`: `registry.json` gains the language. `hotSwap`: live routers := registry, journal
  removed. `crash`: in-memory txs lost, journal rolled forward iff its commit landed.

Proven for every reachable state (`Reachable`):
1. `promotion_byteExactPreserved` — projected bytes only ever change by agent edits.
2. `promotion_failClosed` — right after a failed attempt, `registry.json`, the live routers and
   the journal equal their pre-attempt values and no container gained the new language.
3. `promotion_registryGraphCoherent` — every language on `main` is served by `registry.json` or
   by a landed journal (so any crash recovers coherently); when idle, live routers = registry.
4. `promotion_concurrentTxSafe` — an open tx on a container no promotion touched since it began
   is exactly as valid as agent edits alone make it, and a promoted container always carries the
   language it was promoted to (no stale tx overwrites it).
5. `promotion_adminGated` — only Admins are accepted; stdio command adapters only from `*`.
-/

namespace SACE.AdapterPromotion

inductive Phase where
  | idle
  | validated
  | journaled
  | committed
  | persisted
  deriving DecidableEq

/-- Bearer identities: Admin on `*`, Admin scoped to the repo, and non-admins. -/
inductive Actor where
  | adminAll
  | adminRepo
  | committer
  | reader
  deriving DecidableEq

/-- `lang=builtin` (in-process) vs. a stdio command adapter (runs a program on the host). -/
inductive Kind where
  | builtin
  | stdio
  deriving DecidableEq

/-- The RBAC gate of `POST /v1/repos/{repo}/adapters`. -/
def allowed : Actor → Kind → Prop
  | .adminAll, _ => True
  | .adminRepo, .builtin => True
  | _, _ => False

/-- An open agent transaction: its container, the language it saw, and its MVCC baseline. -/
structure Tx (Ctr Lang : Type) where
  ctr : Ctr
  lang : Lang
  baseVer : Nat
  baseEdits : Nat
  gen : Nat

structure State (Ctr Agent Lang : Type) where
  lang : Ctr → Lang
  bytes : Ctr → Nat
  /-- Ghost: bytes as written by agent edits only. -/
  ghost : Ctr → Nat
  symVer : Ctr → Nat
  /-- Ghost: agent edit commits per container. -/
  edits : Ctr → Nat
  /-- Ghost: promotion generation that last promoted the container (`0` = never). -/
  promotedAt : Ctr → Nat
  promotedLang : Ctr → Lang
  seq : Nat
  gen : Nat
  /-- Persisted `registry.json` languages. -/
  reg : Lang → Prop
  /-- Live router languages of the open repo handle. -/
  live : Lang → Prop
  journal : Option Lang
  landed : Bool
  phase : Phase
  newLang : Lang
  pend : Ctr → Bool
  pendVer : Ctr → Nat
  pendBytes : Ctr → Nat
  pendProj : Ctr → Nat
  attemptReg : Lang → Prop
  attemptLive : Lang → Prop
  attemptLang : Ctr → Lang
  failed : Bool
  accepted : Actor → Kind → Prop
  txs : Agent → Option (Tx Ctr Lang)

variable {Ctr Agent Lang : Type}

/-- Day 0: every container is tracked by the opaque `base` adapter (e.g. `text=builtin`). -/
def initState (base : Lang) : State Ctr Agent Lang :=
  { lang := fun _ => base
    bytes := fun _ => 0
    ghost := fun _ => 0
    symVer := fun _ => 0
    edits := fun _ => 0
    promotedAt := fun _ => 0
    promotedLang := fun _ => base
    seq := 0
    gen := 0
    reg := fun l => l = base
    live := fun l => l = base
    journal := none
    landed := false
    phase := .idle
    newLang := base
    pend := fun _ => false
    pendVer := fun _ => 0
    pendBytes := fun _ => 0
    pendProj := fun _ => 0
    attemptReg := fun l => l = base
    attemptLive := fun l => l = base
    attemptLang := fun _ => base
    failed := false
    accepted := fun _ _ => False
    txs := fun _ => none }

inductive Step [DecidableEq Ctr] [DecidableEq Agent] :
    State Ctr Agent Lang → State Ctr Agent Lang → Prop where
  /-- `401` / `403`: refused before anything else. -/
  | reject (st : State Ctr Agent Lang) (actor : Actor) (kind : Kind)
      (hDenied : ¬ allowed actor kind) :
      Step st { st with failed := false }
  /-- `422` (spawn / import / diagnostics / byte mismatch) or `400`: nothing mutated. -/
  | requestFail (st : State Ctr Agent Lang) (actor : Actor) (kind : Kind) (new : Lang)
      (hAllowed : allowed actor kind) (hIdle : st.phase = .idle) (hNew : ¬ st.reg new) :
      Step st
        { st with
          failed := true
          newLang := new
          attemptReg := st.reg
          attemptLive := st.live
          attemptLang := st.lang
          accepted := fun a k => st.accepted a k ∨ (a = actor ∧ k = kind) }
  /-- Validation passed: every candidate imports with zero diagnostics and the new adapter's
      projection `proj` is byte-identical to the current bytes (the byte-exact gate). -/
  | requestOk (st : State Ctr Agent Lang) (actor : Actor) (kind : Kind) (new : Lang)
      (cands : Ctr → Bool) (proj : Ctr → Nat)
      (hAllowed : allowed actor kind) (hIdle : st.phase = .idle) (hNew : ¬ st.reg new)
      (hCands : ∀ c, cands c = true → st.lang c ≠ new)
      (hGate : ∀ c, cands c = true → proj c = st.bytes c) :
      Step st
        { st with
          phase := .validated
          newLang := new
          pend := cands
          pendVer := st.symVer
          pendBytes := st.bytes
          pendProj := proj
          attemptReg := st.reg
          attemptLive := st.live
          attemptLang := st.lang
          failed := false
          accepted := fun a k => st.accepted a k ∨ (a = actor ∧ k = kind) }
  /-- Write-ahead journal (intent) before the commit is stored. -/
  | writeJournal (st : State Ctr Agent Lang) (hPhase : st.phase = .validated) :
      Step st
        { st with journal := some st.newLang, landed := false, phase := .journaled,
                  failed := false }
  /-- A candidate changed since validation: `409`, the CAS moves nothing, journal dropped. -/
  | commitConflict (st : State Ctr Agent Lang) (c : Ctr) (hPhase : st.phase = .journaled)
      (hPend : st.pend c = true) (hMoved : st.symVer c ≠ st.pendVer c) :
      Step st
        { st with journal := none, landed := false, phase := .idle, pend := fun _ => false,
                  failed := true }
  /-- ONE MVCC commit: candidates take the new language and the gated projection, their
      `sym_ver` is bumped (tombstones of the opaque symbols). -/
  | commitOk (st : State Ctr Agent Lang) (hPhase : st.phase = .journaled)
      (hSame : ∀ c, st.pend c = true → st.symVer c = st.pendVer c) :
      Step st
        { st with
          lang := fun c => if st.pend c then st.newLang else st.lang c
          bytes := fun c => if st.pend c then st.pendProj c else st.bytes c
          symVer := fun c => if st.pend c then st.seq + 1 else st.symVer c
          promotedAt := fun c => if st.pend c then st.gen + 1 else st.promotedAt c
          promotedLang := fun c => if st.pend c then st.newLang else st.promotedLang c
          seq := st.seq + 1
          gen := st.gen + 1
          landed := true
          phase := .committed
          failed := false }
  /-- `registry.json` gains the language (atomic temp + fsync + rename). -/
  | persist (st : State Ctr Agent Lang) (hPhase : st.phase = .committed) :
      Step st
        { st with reg := fun l => st.reg l ∨ l = st.newLang, phase := .persisted,
                  failed := false }
  /-- Hot-swap the live routers in place, then remove the journal. -/
  | hotSwap (st : State Ctr Agent Lang) (hPhase : st.phase = .persisted) :
      Step st
        { st with live := st.reg, journal := none, landed := false, phase := .idle,
                  pend := fun _ => false, failed := false }
  /-- Crash + restart: txs and the in-flight attempt are lost; the journal is rolled forward
      iff its commit landed; live routers come from disk. -/
  | crash (st : State Ctr Agent Lang) :
      Step st
        { st with
          reg := fun l => st.reg l ∨ (st.journal = some l ∧ st.landed = true)
          live := fun l => st.reg l ∨ (st.journal = some l ∧ st.landed = true)
          journal := none
          landed := false
          phase := .idle
          pend := fun _ => false
          failed := false
          txs := fun _ => none }
  | beginTx (st : State Ctr Agent Lang) (a : Agent) (c : Ctr) (hIdle : st.txs a = none) :
      Step st
        { st with
          txs := fun a' => if a' = a then
              some { ctr := c, lang := st.lang c, baseVer := st.symVer c,
                     baseEdits := st.edits c, gen := st.gen }
            else st.txs a'
          failed := false }
  /-- Phase 2 `sym_ver` check passed and the tx's language is live: the edit lands, written
      back in the language the tx saw. -/
  | commitTxOk (st : State Ctr Agent Lang) (a : Agent) (t : Tx Ctr Lang)
      (hTx : st.txs a = some t) (hVer : st.symVer t.ctr = t.baseVer) (hLive : st.live t.lang) :
      Step st
        { st with
          lang := fun c => if c = t.ctr then t.lang else st.lang c
          bytes := fun c => if c = t.ctr then st.bytes c + 1 else st.bytes c
          ghost := fun c => if c = t.ctr then st.ghost c + 1 else st.ghost c
          symVer := fun c => if c = t.ctr then st.seq + 1 else st.symVer c
          edits := fun c => if c = t.ctr then st.edits c + 1 else st.edits c
          seq := st.seq + 1
          txs := fun a' => if a' = a then none else st.txs a'
          failed := false }
  /-- Conflict (or language not live): refused, nothing written. -/
  | commitTxRefused (st : State Ctr Agent Lang) (a : Agent) (t : Tx Ctr Lang)
      (hTx : st.txs a = some t) :
      Step st { st with txs := fun a' => if a' = a then none else st.txs a', failed := false }

inductive Reachable [DecidableEq Ctr] [DecidableEq Agent] (base : Lang) :
    State Ctr Agent Lang → Prop where
  | init : Reachable base (initState base)
  | step {s₁ s₂ : State Ctr Agent Lang} : Reachable base s₁ → Step s₁ s₂ → Reachable base s₂

/-- The five safety properties plus the auxiliary facts that make them inductive. -/
structure Inv (st : State Ctr Agent Lang) : Prop where
  bytesExact : ∀ c, st.bytes c = st.ghost c
  failClosed : st.failed = true →
    (∀ l, st.reg l ↔ st.attemptReg l) ∧ (∀ l, st.live l ↔ st.attemptLive l) ∧
    st.journal = none ∧ (∀ c, st.lang c = st.newLang → st.attemptLang c = st.newLang)
  coherentMain : ∀ c, st.reg (st.lang c) ∨ (st.journal = some (st.lang c) ∧ st.landed = true)
  coherentIdle : st.phase = .idle → (∀ l, st.live l ↔ st.reg l) ∧ st.journal = none
  txUnrelated : ∀ a t, st.txs a = some t → st.promotedAt t.ctr ≤ t.gen →
    (st.symVer t.ctr = t.baseVer ↔ st.edits t.ctr = t.baseEdits)
  txPromoted : ∀ c, 0 < st.promotedAt c → st.lang c = st.promotedLang c
  adminGated : ∀ a k, st.accepted a k → allowed a k
  -- auxiliary
  liveReg : ∀ l, st.live l → st.reg l
  symVerLe : ∀ c, st.symVer c ≤ st.seq
  promLe : ∀ c, st.promotedAt c ≤ st.gen
  txBaseLe : ∀ a t, st.txs a = some t → t.baseVer ≤ st.symVer t.ctr
  txEditsLe : ∀ a t, st.txs a = some t → t.baseEdits ≤ st.edits t.ctr
  txGenLe : ∀ a t, st.txs a = some t → t.gen ≤ st.gen
  txStale : ∀ a t, st.txs a = some t → t.gen < st.promotedAt t.ctr → t.baseVer < st.symVer t.ctr
  txLang : ∀ a t, st.txs a = some t → 0 < st.promotedAt t.ctr → st.promotedAt t.ctr ≤ t.gen →
    t.lang = st.promotedLang t.ctr
  inFlight : (st.phase = .validated ∨ st.phase = .journaled) →
    st.landed = false ∧ ¬ st.reg st.newLang ∧
    (∀ l, st.reg l ↔ st.attemptReg l) ∧ (∀ l, st.live l ↔ st.attemptLive l) ∧
    (∀ l, st.attemptLive l ↔ st.attemptReg l)
  idleNotLanded : st.phase = .idle → st.landed = false
  validatedJournal : st.phase = .validated → st.journal = none
  journaledJournal : st.phase = .journaled → st.journal = some st.newLang
  committedJournal : st.phase = .committed → st.journal = some st.newLang ∧ st.landed = true
  persistedJournal : st.phase = .persisted →
    st.journal = some st.newLang ∧ st.landed = true ∧ st.reg st.newLang
  pendGate : (st.phase = .validated ∨ st.phase = .journaled) → ∀ c, st.pend c = true →
    st.pendProj c = st.pendBytes c ∧ st.pendVer c ≤ st.symVer c ∧
    (st.symVer c = st.pendVer c → st.bytes c = st.pendBytes c)

theorem inv_init (base : Lang) : Inv (initState (Ctr := Ctr) (Agent := Agent) base) where
  bytesExact := fun _ => rfl
  failClosed := fun h => by simp [initState] at h
  coherentMain := fun _ => Or.inl rfl
  coherentIdle := fun _ => ⟨fun _ => Iff.rfl, rfl⟩
  txUnrelated := fun _ _ h => by simp [initState] at h
  txPromoted := fun _ h => by simp [initState] at h
  adminGated := fun _ _ h => h.elim
  liveReg := fun _ h => h
  symVerLe := fun _ => Nat.le_refl 0
  promLe := fun _ => Nat.le_refl 0
  txBaseLe := fun _ _ h => by simp [initState] at h
  txEditsLe := fun _ _ h => by simp [initState] at h
  txGenLe := fun _ _ h => by simp [initState] at h
  txStale := fun _ _ h => by simp [initState] at h
  txLang := fun _ _ h => by simp [initState] at h
  inFlight := fun h => by simp [initState] at h
  idleNotLanded := fun _ => rfl
  validatedJournal := fun h => by simp [initState] at h
  journaledJournal := fun h => by simp [initState] at h
  committedJournal := fun h => by simp [initState] at h
  persistedJournal := fun h => by simp [initState] at h
  pendGate := fun h => by simp [initState] at h

section Steps

variable {st : State Ctr Agent Lang}

theorem inv_reject (h : Inv st) : Inv { st with failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := h.coherentMain
  coherentIdle := h.coherentIdle
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := h.inFlight
  idleNotLanded := h.idleNotLanded
  validatedJournal := h.validatedJournal
  journaledJournal := h.journaledJournal
  committedJournal := h.committedJournal
  persistedJournal := h.persistedJournal
  pendGate := h.pendGate

theorem inv_requestFail (h : Inv st) (actor : Actor) (kind : Kind) (new : Lang)
    (hAllowed : allowed actor kind) (hIdle : st.phase = .idle) :
    Inv { st with
          failed := true
          newLang := new
          attemptReg := st.reg
          attemptLive := st.live
          attemptLang := st.lang
          accepted := fun a k => st.accepted a k ∨ (a = actor ∧ k = kind) } where
  bytesExact := h.bytesExact
  failClosed := fun _ =>
    ⟨fun _ => Iff.rfl, fun _ => Iff.rfl, (h.coherentIdle hIdle).2, fun _ hc => hc⟩
  coherentMain := h.coherentMain
  coherentIdle := h.coherentIdle
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := fun a k hk => by
    rcases hk with hk | ⟨ha, hk⟩
    · exact h.adminGated a k hk
    · subst ha; subst hk; exact hAllowed
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun hp => by
    rcases hp with hp | hp <;> simp [hIdle] at hp
  idleNotLanded := h.idleNotLanded
  validatedJournal := fun hp => by simp [hIdle] at hp
  journaledJournal := fun hp => by simp [hIdle] at hp
  committedJournal := fun hp => by simp [hIdle] at hp
  persistedJournal := fun hp => by simp [hIdle] at hp
  pendGate := fun hp => by
    rcases hp with hp | hp <;> simp [hIdle] at hp

theorem inv_requestOk (h : Inv st) (actor : Actor) (kind : Kind) (new : Lang)
    (cands : Ctr → Bool) (proj : Ctr → Nat)
    (hAllowed : allowed actor kind) (hIdle : st.phase = .idle) (hNew : ¬ st.reg new)
    (hGate : ∀ c, cands c = true → proj c = st.bytes c) :
    Inv { st with
          phase := .validated
          newLang := new
          pend := cands
          pendVer := st.symVer
          pendBytes := st.bytes
          pendProj := proj
          attemptReg := st.reg
          attemptLive := st.live
          attemptLang := st.lang
          failed := false
          accepted := fun a k => st.accepted a k ∨ (a = actor ∧ k = kind) } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := h.coherentMain
  coherentIdle := fun hp => by simp at hp
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := fun a k hk => by
    rcases hk with hk | ⟨ha, hk⟩
    · exact h.adminGated a k hk
    · subst ha; subst hk; exact hAllowed
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun _ =>
    ⟨h.idleNotLanded hIdle, hNew, fun _ => Iff.rfl, fun _ => Iff.rfl, (h.coherentIdle hIdle).1⟩
  idleNotLanded := fun hp => by simp at hp
  validatedJournal := fun _ => (h.coherentIdle hIdle).2
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun hp => by simp at hp
  pendGate := fun _ c hc => ⟨hGate c hc, Nat.le_refl _, fun _ => rfl⟩

theorem inv_writeJournal (h : Inv st) (hPhase : st.phase = .validated) :
    Inv { st with journal := some st.newLang, landed := false, phase := .journaled,
                  failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => by
    rcases h.coherentMain c with hc | ⟨hj, _⟩
    · exact Or.inl hc
    · rw [h.validatedJournal hPhase] at hj; cases hj
  coherentIdle := fun hp => by simp at hp
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun _ => by
    obtain ⟨_, hNew, hReg, hLive, hAtt⟩ := h.inFlight (Or.inl hPhase)
    exact ⟨rfl, hNew, hReg, hLive, hAtt⟩
  idleNotLanded := fun hp => by simp at hp
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun _ => rfl
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun hp => by simp at hp
  pendGate := fun _ => h.pendGate (Or.inl hPhase)

theorem inv_commitConflict (h : Inv st) (hPhase : st.phase = .journaled) :
    Inv { st with journal := none, landed := false, phase := .idle, pend := fun _ => false,
                  failed := true } where
  bytesExact := h.bytesExact
  failClosed := fun _ => by
    obtain ⟨hLanded, hNew, hReg, hLive, _⟩ := h.inFlight (Or.inr hPhase)
    refine ⟨hReg, hLive, rfl, fun c hc => ?_⟩
    exfalso
    rcases h.coherentMain c with hr | ⟨_, hl⟩
    · exact hNew (hc ▸ hr)
    · rw [hLanded] at hl; cases hl
  coherentMain := fun c => by
    obtain ⟨hLanded, _, _, _, _⟩ := h.inFlight (Or.inr hPhase)
    rcases h.coherentMain c with hr | ⟨_, hl⟩
    · exact Or.inl hr
    · rw [hLanded] at hl; cases hl
  coherentIdle := fun _ => by
    obtain ⟨_, _, hReg, hLive, hAtt⟩ := h.inFlight (Or.inr hPhase)
    exact ⟨fun l => (hLive l).trans ((hAtt l).trans (hReg l).symm), rfl⟩
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun hp => by rcases hp with hp | hp <;> simp at hp
  idleNotLanded := fun _ => rfl
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun hp => by simp at hp
  pendGate := fun hp => by rcases hp with hp | hp <;> simp at hp

theorem inv_persist (h : Inv st) (hPhase : st.phase = .committed) :
    Inv { st with reg := fun l => st.reg l ∨ l = st.newLang, phase := .persisted,
                  failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => by
    rcases h.coherentMain c with hr | hj
    · exact Or.inl (Or.inl hr)
    · exact Or.inr hj
  coherentIdle := fun hp => by simp at hp
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := fun l hl => Or.inl (h.liveReg l hl)
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun hp => by rcases hp with hp | hp <;> simp at hp
  idleNotLanded := fun hp => by simp at hp
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun _ => by
    obtain ⟨hj, hl⟩ := h.committedJournal hPhase
    exact ⟨hj, hl, Or.inr rfl⟩
  pendGate := fun hp => by rcases hp with hp | hp <;> simp at hp

theorem inv_hotSwap (h : Inv st) (hPhase : st.phase = .persisted) :
    Inv { st with live := st.reg, journal := none, landed := false, phase := .idle,
                  pend := fun _ => false, failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => by
    obtain ⟨hj, _, hReg⟩ := h.persistedJournal hPhase
    rcases h.coherentMain c with hr | ⟨hjc, _⟩
    · exact Or.inl hr
    · rw [hj] at hjc
      injection hjc with hEq
      exact Or.inl (hEq ▸ hReg)
  coherentIdle := fun _ => ⟨fun _ => Iff.rfl, rfl⟩
  txUnrelated := h.txUnrelated
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := fun _ hl => hl
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := h.txBaseLe
  txEditsLe := h.txEditsLe
  txGenLe := h.txGenLe
  txStale := h.txStale
  txLang := h.txLang
  inFlight := fun hp => by rcases hp with hp | hp <;> simp at hp
  idleNotLanded := fun _ => rfl
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun hp => by simp at hp
  pendGate := fun hp => by rcases hp with hp | hp <;> simp at hp

theorem inv_crash (h : Inv st) :
    Inv { st with
          reg := fun l => st.reg l ∨ (st.journal = some l ∧ st.landed = true)
          live := fun l => st.reg l ∨ (st.journal = some l ∧ st.landed = true)
          journal := none
          landed := false
          phase := .idle
          pend := fun _ => false
          failed := false
          txs := fun (_ : Agent) => none } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => Or.inl (h.coherentMain c)
  coherentIdle := fun _ => ⟨fun _ => Iff.rfl, rfl⟩
  txUnrelated := fun _ _ ht => by simp at ht
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := fun _ hl => hl
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := fun _ _ ht => by simp at ht
  txEditsLe := fun _ _ ht => by simp at ht
  txGenLe := fun _ _ ht => by simp at ht
  txStale := fun _ _ ht => by simp at ht
  txLang := fun _ _ ht => by simp at ht
  inFlight := fun hp => by rcases hp with hp | hp <;> simp at hp
  idleNotLanded := fun _ => rfl
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun hp => by simp at hp
  persistedJournal := fun hp => by simp at hp
  pendGate := fun hp => by rcases hp with hp | hp <;> simp at hp

end Steps

section DecSteps

variable [DecidableEq Ctr] [DecidableEq Agent] {st : State Ctr Agent Lang}

omit [DecidableEq Ctr] [DecidableEq Agent] in
theorem inv_commitOk (h : Inv st) (hPhase : st.phase = .journaled)
    (hSame : ∀ c, st.pend c = true → st.symVer c = st.pendVer c) :
    Inv { st with
          lang := fun c => if st.pend c then st.newLang else st.lang c
          bytes := fun c => if st.pend c then st.pendProj c else st.bytes c
          symVer := fun c => if st.pend c then st.seq + 1 else st.symVer c
          promotedAt := fun c => if st.pend c then st.gen + 1 else st.promotedAt c
          promotedLang := fun c => if st.pend c then st.newLang else st.promotedLang c
          seq := st.seq + 1
          gen := st.gen + 1
          landed := true
          phase := .committed
          failed := false } where
  bytesExact := fun c => by
    cases hp : st.pend c
    · simp [hp]; exact h.bytesExact c
    · obtain ⟨hProj, _, hBytes⟩ := h.pendGate (Or.inr hPhase) c hp
      simp [hp]
      rw [hProj, ← hBytes (hSame c hp)]
      exact h.bytesExact c
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => by
    obtain ⟨hLanded, _, _, _, _⟩ := h.inFlight (Or.inr hPhase)
    cases hp : st.pend c
    · simp only [hp]
      rcases h.coherentMain c with hr | ⟨_, hl⟩
      · exact Or.inl (by simpa [hp] using hr)
      · rw [hLanded] at hl; cases hl
    · simp only [hp]
      exact Or.inr ⟨by simpa [hp] using h.journaledJournal hPhase, by simp⟩
  coherentIdle := fun hp => by simp at hp
  txUnrelated := fun a t ht hle => by
    have hg := h.txGenLe a t ht
    cases hp : st.pend t.ctr
    · simp only [hp] at hle ⊢
      simpa [hp] using h.txUnrelated a t ht (by simpa [hp] using hle)
    · simp [hp] at hle; omega
  txPromoted := fun c hc => by
    cases hp : st.pend c
    · simp only [hp] at hc ⊢
      simpa [hp] using h.txPromoted c (by simpa [hp] using hc)
    · simp [hp]
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := fun c => by
    have := h.symVerLe c
    cases hp : st.pend c <;> simp [hp] <;> omega
  promLe := fun c => by
    have := h.promLe c
    cases hp : st.pend c <;> simp [hp] <;> omega
  txBaseLe := fun a t ht => by
    have h1 := h.txBaseLe a t ht
    have h2 := h.symVerLe t.ctr
    cases hp : st.pend t.ctr <;> simp [hp] <;> omega
  txEditsLe := h.txEditsLe
  txGenLe := fun a t ht => by have := h.txGenLe a t ht; simp; omega
  txStale := fun a t ht hlt => by
    have h1 := h.txBaseLe a t ht
    have h2 := h.symVerLe t.ctr
    cases hp : st.pend t.ctr
    · simp only [hp] at hlt ⊢
      simpa [hp] using h.txStale a t ht (by simpa [hp] using hlt)
    · simp [hp]; omega
  txLang := fun a t ht h0 hle => by
    have hg := h.txGenLe a t ht
    cases hp : st.pend t.ctr
    · simp only [hp] at h0 hle ⊢
      simpa [hp] using h.txLang a t ht (by simpa [hp] using h0) (by simpa [hp] using hle)
    · simp [hp] at hle; omega
  inFlight := fun hp => by rcases hp with hp | hp <;> simp at hp
  idleNotLanded := fun hp => by simp at hp
  validatedJournal := fun hp => by simp at hp
  journaledJournal := fun hp => by simp at hp
  committedJournal := fun _ => ⟨h.journaledJournal hPhase, rfl⟩
  persistedJournal := fun hp => by simp at hp
  pendGate := fun hp => by rcases hp with hp | hp <;> simp at hp

omit [DecidableEq Ctr] in
theorem inv_beginTx (h : Inv st) (a : Agent) (c : Ctr) :
    Inv { st with
          txs := fun a' => if a' = a then
              some { ctr := c, lang := st.lang c, baseVer := st.symVer c,
                     baseEdits := st.edits c, gen := st.gen }
            else st.txs a'
          failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := h.coherentMain
  coherentIdle := h.coherentIdle
  txUnrelated := fun a' t ht hle => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht; exact Iff.intro (fun _ => rfl) (fun _ => rfl)
    · simp [ha] at ht; exact h.txUnrelated a' t ht hle
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht; exact Nat.le_refl _
    · simp [ha] at ht; exact h.txBaseLe a' t ht
  txEditsLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht; exact Nat.le_refl _
    · simp [ha] at ht; exact h.txEditsLe a' t ht
  txGenLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht; exact Nat.le_refl _
    · simp [ha] at ht; exact h.txGenLe a' t ht
  txStale := fun a' t ht hlt => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht
      have := h.promLe c
      simp at hlt; omega
    · simp [ha] at ht; exact h.txStale a' t ht hlt
  txLang := fun a' t ht h0 hle => by
    by_cases ha : a' = a
    · subst ha; simp at ht; subst ht
      exact h.txPromoted c h0
    · simp [ha] at ht; exact h.txLang a' t ht h0 hle
  inFlight := h.inFlight
  idleNotLanded := h.idleNotLanded
  validatedJournal := h.validatedJournal
  journaledJournal := h.journaledJournal
  committedJournal := h.committedJournal
  persistedJournal := h.persistedJournal
  pendGate := h.pendGate

theorem inv_commitTxOk (h : Inv st) (a : Agent) (t : Tx Ctr Lang)
    (hTx : st.txs a = some t) (hVer : st.symVer t.ctr = t.baseVer) (hLive : st.live t.lang) :
    Inv { st with
          lang := fun c => if c = t.ctr then t.lang else st.lang c
          bytes := fun c => if c = t.ctr then st.bytes c + 1 else st.bytes c
          ghost := fun c => if c = t.ctr then st.ghost c + 1 else st.ghost c
          symVer := fun c => if c = t.ctr then st.seq + 1 else st.symVer c
          edits := fun c => if c = t.ctr then st.edits c + 1 else st.edits c
          seq := st.seq + 1
          txs := fun a' => if a' = a then none else st.txs a'
          failed := false } where
  bytesExact := fun c => by
    by_cases hc : c = t.ctr
    · subst hc; simp [h.bytesExact]
    · simp [hc]; exact h.bytesExact c
  failClosed := fun hf => by simp at hf
  coherentMain := fun c => by
    by_cases hc : c = t.ctr
    · subst hc; simp; exact Or.inl (h.liveReg _ hLive)
    · simp [hc]; exact h.coherentMain c
  coherentIdle := h.coherentIdle
  txUnrelated := fun a' t' ht' hle => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'
      by_cases hc : t'.ctr = t.ctr
      · have h1 := h.txBaseLe a' t' ht'
        have h2 := h.symVerLe t'.ctr
        have h3 := h.txEditsLe a' t' ht'
        simp [hc] at h1 h2 h3 ⊢
        constructor <;> intro hh <;> omega
      · simp [hc]; exact h.txUnrelated a' t' ht' hle
  txPromoted := fun c hc0 => by
    by_cases hc : c = t.ctr
    · subst hc; simp
      by_cases hle : st.promotedAt t.ctr ≤ t.gen
      · exact h.txLang a t hTx hc0 hle
      · have := h.txStale a t hTx (by omega)
        omega
    · simp [hc]; exact h.txPromoted c hc0
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := fun c => by
    have := h.symVerLe c
    by_cases hc : c = t.ctr <;> simp [hc] <;> omega
  promLe := h.promLe
  txBaseLe := fun a' t' ht' => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'
      have h1 := h.txBaseLe a' t' ht'
      have h2 := h.symVerLe t'.ctr
      by_cases hc : t'.ctr = t.ctr <;> simp [hc] at h1 h2 ⊢ <;> omega
  txEditsLe := fun a' t' ht' => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'
      have h1 := h.txEditsLe a' t' ht'
      by_cases hc : t'.ctr = t.ctr <;> simp [hc] at h1 ⊢ <;> omega
  txGenLe := fun a' t' ht' => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'; exact h.txGenLe a' t' ht'
  txStale := fun a' t' ht' hlt => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'
      have h1 := h.txBaseLe a' t' ht'
      have h2 := h.symVerLe t'.ctr
      by_cases hc : t'.ctr = t.ctr
      · simp [hc] at h1 h2 ⊢; omega
      · simp [hc]; exact h.txStale a' t' ht' hlt
  txLang := fun a' t' ht' h0 hle => by
    by_cases ha : a' = a
    · subst ha; simp at ht'
    · simp [ha] at ht'; exact h.txLang a' t' ht' h0 hle
  inFlight := h.inFlight
  idleNotLanded := h.idleNotLanded
  validatedJournal := h.validatedJournal
  journaledJournal := h.journaledJournal
  committedJournal := h.committedJournal
  persistedJournal := h.persistedJournal
  pendGate := fun hp c hc => by
    obtain ⟨hProj, hLe, hEq⟩ := h.pendGate hp c hc
    have h2 := h.symVerLe c
    refine ⟨hProj, ?_, ?_⟩
    · by_cases hct : c = t.ctr <;> simp [hct] at hLe h2 ⊢ <;> omega
    · intro hs
      by_cases hct : c = t.ctr
      · simp [hct] at hs hLe h2; omega
      · simp [hct] at hs ⊢; exact hEq hs

omit [DecidableEq Ctr] in
theorem inv_commitTxRefused (h : Inv st) (a : Agent) :
    Inv { st with txs := fun a' => if a' = a then none else st.txs a', failed := false } where
  bytesExact := h.bytesExact
  failClosed := fun hf => by simp at hf
  coherentMain := h.coherentMain
  coherentIdle := h.coherentIdle
  txUnrelated := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txUnrelated a' t ht
  txPromoted := h.txPromoted
  adminGated := h.adminGated
  liveReg := h.liveReg
  symVerLe := h.symVerLe
  promLe := h.promLe
  txBaseLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txBaseLe a' t ht
  txEditsLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txEditsLe a' t ht
  txGenLe := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txGenLe a' t ht
  txStale := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txStale a' t ht
  txLang := fun a' t ht => by
    by_cases ha : a' = a
    · subst ha; simp at ht
    · simp [ha] at ht; exact h.txLang a' t ht
  inFlight := h.inFlight
  idleNotLanded := h.idleNotLanded
  validatedJournal := h.validatedJournal
  journaledJournal := h.journaledJournal
  committedJournal := h.committedJournal
  persistedJournal := h.persistedJournal
  pendGate := h.pendGate

theorem inv_step {s₁ s₂ : State Ctr Agent Lang} (h : Inv s₁) (hStep : Step s₁ s₂) : Inv s₂ := by
  cases hStep with
  | reject => exact inv_reject h
  | requestFail actor kind new hAllowed hIdle _ => exact inv_requestFail h actor kind new hAllowed hIdle
  | requestOk actor kind new cands proj hAllowed hIdle hNew _ hGate =>
    exact inv_requestOk h actor kind new cands proj hAllowed hIdle hNew hGate
  | writeJournal hPhase => exact inv_writeJournal h hPhase
  | commitConflict _ hPhase _ _ => exact inv_commitConflict h hPhase
  | commitOk hPhase hSame => exact inv_commitOk h hPhase hSame
  | persist hPhase => exact inv_persist h hPhase
  | hotSwap hPhase => exact inv_hotSwap h hPhase
  | crash => exact inv_crash h
  | beginTx a c _ => exact inv_beginTx h a c
  | commitTxOk a t hTx hVer hLive => exact inv_commitTxOk h a t hTx hVer hLive
  | commitTxRefused a _ _ => exact inv_commitTxRefused h a

theorem inv_reachable {base : Lang} {st : State Ctr Agent Lang} (h : Reachable base st) :
    Inv st := by
  induction h with
  | init => exact inv_init base
  | step _ hStep ih => exact inv_step ih hStep

/-- Theorem 1 (byte-exact): promotion never changes the projected bytes of any container; only
    agent edits do. -/
theorem promotion_byteExactPreserved {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) (c : Ctr) : st.bytes c = st.ghost c :=
  (inv_reachable h).bytesExact c

/-- Theorem 2 (fail-closed): right after a failed attempt (`422` / conflict), `registry.json`,
    the live routers and the journal are exactly as before it began, and no container gained the
    attempted language. -/
theorem promotion_failClosed {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) (hFailed : st.failed = true) :
    (∀ l, st.reg l ↔ st.attemptReg l) ∧ (∀ l, st.live l ↔ st.attemptLive l) ∧
    st.journal = none ∧ (∀ c, st.lang c = st.newLang → st.attemptLang c = st.newLang) :=
  (inv_reachable h).failClosed hFailed

/-- Theorem 3 (coherence): every language on `main` is served by `registry.json` or by a landed
    journal (rolled forward on restart), and an idle repo's live routers equal `registry.json`. -/
theorem promotion_registryGraphCoherent {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) :
    (∀ c, st.reg (st.lang c) ∨ (st.journal = some (st.lang c) ∧ st.landed = true)) ∧
    (st.phase = .idle → (∀ l, st.live l ↔ st.reg l) ∧ st.journal = none) :=
  ⟨(inv_reachable h).coherentMain, (inv_reachable h).coherentIdle⟩

/-- After a crash-restart, `registry.json` alone serves every language on `main`. -/
theorem promotion_coherentAfterCrash {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) (hIdle : st.phase = .idle) (c : Ctr) : st.reg (st.lang c) := by
  have hInv := inv_reachable h
  rcases hInv.coherentMain c with hr | ⟨hj, _⟩
  · exact hr
  · rw [(hInv.coherentIdle hIdle).2] at hj; cases hj

/-- Theorem 4 (concurrent txs): an open tx on a container no promotion touched since it began is
    exactly as valid as agent edits alone make it, a tx that began before its container was
    promoted can never pass the Phase 2 check, and a promoted container keeps its language. -/
theorem promotion_concurrentTxSafe {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) :
    (∀ a t, st.txs a = some t → st.promotedAt t.ctr ≤ t.gen →
      (st.symVer t.ctr = t.baseVer ↔ st.edits t.ctr = t.baseEdits)) ∧
    (∀ a t, st.txs a = some t → t.gen < st.promotedAt t.ctr → st.symVer t.ctr ≠ t.baseVer) ∧
    (∀ c, 0 < st.promotedAt c → st.lang c = st.promotedLang c) := by
  have hInv := inv_reachable h
  refine ⟨hInv.txUnrelated, fun a t ht hlt => ?_, hInv.txPromoted⟩
  have := hInv.txStale a t ht hlt
  omega

/-- Theorem 5 (RBAC): every accepted request came from an Admin on `*`, or from a repo-scoped
    Admin adding a builtin adapter. -/
theorem promotion_adminGated {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) (a : Actor) (k : Kind) (hAcc : st.accepted a k) : allowed a k :=
  (inv_reachable h).adminGated a k hAcc

/-- A repo-scoped Admin can never have a stdio command adapter accepted. -/
theorem promotion_repoAdminNoStdio {base : Lang} {st : State Ctr Agent Lang}
    (h : Reachable base st) : ¬ st.accepted .adminRepo .stdio := fun hAcc =>
  promotion_adminGated h _ _ hAcc

end DecSteps

end SACE.AdapterPromotion
