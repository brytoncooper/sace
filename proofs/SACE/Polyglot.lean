/-!
# SACE.Polyglot — Unbounded Proofs for the Polyglot Router, Cross-Language Contracts and the
# Incremental O(k) Body FTS5 Index

Matches `models/polyglot.qnt` (exhaustive TLC on 2 agents / 4 symbol slots / 3 schemas / 2 body
tokens / 2 txs). The theorems here hold for ALL symbol, language, contract-name, schema, body and
query types, ALL adapter registries, ALL compatibility relations, ALL snapshots, ALL staged write
lists, ALL commit sequences and ALL FTS match semantics. Lean 4 core only (no Mathlib), zero
`sorry`, standard axioms only.

Router (`RouterAdapter`): every symbol of `impacted(W)` — the written symbols plus their live
`CrossLangContract` dependents (consumers whose contract's producer is written) — is dispatched to
the adapter registered for its language (`adapters.get? lang`); an unregistered language fails
closed. Each adapter runs its local compiler; the cross-language checker requires every impacted
live consumer `C` to have a live producer `P` with `compat (schema P) (expected C)`.

Phase 2 (under the lock, against HEAD) adds to the write-write version check the two
`CrossLangContract` guards: (out) a written live consumer's producer is unchanged on HEAD since the
tx's base; (in) every consumer of a written producer is unchanged on HEAD since the base (a
consumer created on HEAD after the base has a new version). As in `SACE.Commit`, versions are
stamped by the committing seq, so equal versions mean equal records (`VerCoherent`).

1. `router_fail_closed_unknown_lang` — `adapters.get? lang = none` for the language of a routed
   symbol makes `routerValidate` return `false`.
2. `router_preserves_cross_lang_soundness` — Phase 1 `routerValidate` on the tx's base + the
   Phase 2 guards preserve `LocalSound ∧ CrossLangSound ∧ NoDanglingContract ∧ RouterFailClosed`
   (`commit_sequence_preserves_sound`: along every sequence of accepted commits).
3. `atomic_polyglot_upgrade_preserves_sound` — updating producer `P` and all its consumers to a
   compatible new schema in ONE tx passes validation and both states `main` gets are sound
   (`producer_only_upgrade_breaks`: the producer-only half alone is not).
4. `counter_witness_local_compilers_miss_cross_lang_break` — a Rust-only field rename that EVERY
   pair of slice-local compilers (`rustc` sees only Rust, `tsgo` only TypeScript) accepting the two
   sound programs also accepts, yet `CrossLangSound` is `False`; the router rejects it.
5. `counter_witness_missing_cross_lang_impact_race` — without the `CrossLangContract` guards a
   consumer created against the stale producer schema lands after a concurrent producer upgrade
   and breaks `CrossLangSound`; the real Phase 2 guard rejects exactly that commit.
6. `body_fts_delta_preserves_coherence` — the O(k) delta (`DELETE` each written id, re-`INSERT`
   it if live) keeps `head_bodies_fts` coherent with `apply_delta(head, writes)`, so
   `grep_fts(q) = grep_scan(head', q)` for EVERY query `q`.
7. `body_fts_delta_touch_bound` — that delta issues at most `2 * writes.length` FTS mutations, all
   on written ids, and leaves every other row untouched (independent of the repo size `N`).
-/

namespace SACE.Polyglot

/-! ## Static environment, records, adapters -/

inductive Role where
  | producer
  | consumer
  | plain
  deriving DecidableEq

/-- A symbol record: liveness, structural schema (`schema(P)` for a producer, `expected(C)` for a
    consumer) and body. -/
structure Rec (F B : Type) where
  live : Bool
  schema : F
  body : B

/-- A language adapter: its local compiler's verdict on a symbol of that language. -/
structure Adapter (F B : Type) where
  compile : Rec F B → Bool

/-- The router's adapter registry. -/
structure Registry (L F B : Type) where
  get? : L → Option (Adapter F B)

/-- Owning language, role, contract name (`@sace-contract <Name>`), the canonical producer slot of
    each contract name, and the structural compatibility relation `compat schema expected`. -/
structure Env (S L K F : Type) where
  lang : S → L
  role : S → Role
  contract : S → K
  producer : K → S
  compat : F → F → Bool

section Router

variable {S L K F B : Type}

/-- The producer a consumer binds to: the target of its `CrossLangContract` edge. -/
def Env.prodOf (env : Env S L K F) (c : S) : S := env.producer (env.contract c)

abbrev Snap (S F B : Type) := S → Rec F B

/-- Staged writes `(symbol_id, record)`; lookup is first-wins. -/
abbrev Writes (S F B : Type) := List (S × Rec F B)

def lookup [DecidableEq S] : Writes S F B → S → Option (Rec F B)
  | [], _ => none
  | (y, r) :: rest, x => if y = x then some r else lookup rest x

def written (ws : Writes S F B) : List S := ws.map Prod.fst

def overlay [DecidableEq S] (s : Snap S F B) (ws : Writes S F B) : Snap S F B :=
  fun x => (lookup ws x).getD (s x)

theorem lookup_none_iff [DecidableEq S] (ws : Writes S F B) (x : S) :
    lookup ws x = none ↔ x ∉ written ws := by
  induction ws with
  | nil => simp [lookup, written]
  | cons hd rest ih =>
      obtain ⟨y, r⟩ := hd
      by_cases h : y = x
      · subst h; simp [lookup, written]
      · have h' : x ≠ y := fun e => h e.symm
        simp only [lookup, h, ↓reduceIte]
        simp only [written, List.map_cons, List.mem_cons, h', false_or] at ih ⊢
        exact ih

theorem lookup_some_of_mem [DecidableEq S] {ws : Writes S F B} {x : S} (h : x ∈ written ws) :
    ∃ r, lookup ws x = some r := by
  cases hl : lookup ws x with
  | none => exact absurd h ((lookup_none_iff ws x).mp hl)
  | some r => exact ⟨r, rfl⟩

theorem mem_of_lookup_some [DecidableEq S] {ws : Writes S F B} {x : S} {r : Rec F B}
    (h : lookup ws x = some r) : x ∈ written ws := by
  apply Classical.byContradiction
  intro hn
  rw [(lookup_none_iff ws x).mpr hn] at h
  cases h

theorem overlay_some [DecidableEq S] (s : Snap S F B) {ws : Writes S F B} {x : S} {r : Rec F B}
    (h : lookup ws x = some r) : overlay s ws x = r := by
  simp [overlay, h]

theorem overlay_none [DecidableEq S] (s : Snap S F B) {ws : Writes S F B} {x : S}
    (h : x ∉ written ws) : overlay s ws x = s x := by
  simp [overlay, (lookup_none_iff ws x).mpr h]

/-- `CrossLangContract` dependents of the written set: live consumers (enumerated from the HEAD
    symbol table `univ`) whose producer is written. -/
def dependents [DecidableEq S] (env : Env S L K F) (univ : List S) (s : Snap S F B)
    (w : List S) : List S :=
  univ.filter (fun c => decide (env.role c = .consumer) && (s c).live && decide (env.prodOf c ∈ w))

/-- `impacted(W)` = written ∪ cross-language contract dependents. -/
def impacted [DecidableEq S] (env : Env S L K F) (univ : List S) (s : Snap S F B)
    (ws : Writes S F B) : List S :=
  written ws ++ dependents env univ s (written ws)

/-- Dispatch one symbol to its language's adapter; no adapter → reject (fail closed). -/
def routeOne (reg : Registry L F B) (env : Env S L K F) (s : Snap S F B) (x : S) : Bool :=
  match reg.get? (env.lang x) with
  | none => false
  | some ad => !(s x).live || ad.compile (s x)

/-- The cross-language structural contract check of one symbol. -/
def contractOne (env : Env S L K F) (s : Snap S F B) (c : S) : Bool :=
  !(decide (env.role c = .consumer) && (s c).live) ||
    ((s (env.prodOf c)).live && env.compat (s (env.prodOf c)).schema (s c).schema)

/-- The router's Phase 1 verdict on the overlay `s` of the writes `ws`. -/
def routerValidate [DecidableEq S] (reg : Registry L F B) (env : Env S L K F) (univ : List S)
    (s : Snap S F B) (ws : Writes S F B) : Bool :=
  (impacted env univ s ws).all (fun x => routeOne reg env s x && contractOne env s x)

/-! ## Soundness properties of a snapshot -/

def RouterFailClosed (reg : Registry L F B) (env : Env S L K F) (s : Snap S F B) : Prop :=
  ∀ x, (s x).live = true → (reg.get? (env.lang x)).isSome = true

def LocalSound (reg : Registry L F B) (env : Env S L K F) (s : Snap S F B) : Prop :=
  ∀ x, (s x).live = true → ∃ ad, reg.get? (env.lang x) = some ad ∧ ad.compile (s x) = true

def CrossLangSound (env : Env S L K F) (s : Snap S F B) : Prop :=
  ∀ c, env.role c = .consumer → (s c).live = true →
    (s (env.prodOf c)).live = true ∧ env.compat (s (env.prodOf c)).schema (s c).schema = true

def NoDanglingContract (env : Env S L K F) (s : Snap S F B) : Prop :=
  ∀ c, env.role c = .consumer → (s c).live = true → (s (env.prodOf c)).live = true

def Sound (reg : Registry L F B) (env : Env S L K F) (s : Snap S F B) : Prop :=
  LocalSound reg env s ∧ CrossLangSound env s ∧ NoDanglingContract env s ∧ RouterFailClosed reg env s

theorem sound_of_local_cross {reg : Registry L F B} {env : Env S L K F} {s : Snap S F B}
    (hL : LocalSound reg env s) (hC : CrossLangSound env s) : Sound reg env s := by
  refine ⟨hL, hC, fun c hc hl => (hC c hc hl).1, fun x hx => ?_⟩
  obtain ⟨ad, h, _⟩ := hL x hx
  rw [h]; rfl

/-! ## Router lemmas -/

theorem mem_impacted_of_written [DecidableEq S] {env : Env S L K F} {univ : List S}
    {s : Snap S F B} {ws : Writes S F B} {x : S} (h : x ∈ written ws) :
    x ∈ impacted env univ s ws :=
  List.mem_append_left _ h

theorem mem_impacted_of_dep [DecidableEq S] {env : Env S L K F} {univ : List S}
    {s : Snap S F B} {ws : Writes S F B} {c : S}
    (hu : c ∈ univ) (hc : env.role c = .consumer) (hl : (s c).live = true)
    (hp : env.prodOf c ∈ written ws) : c ∈ impacted env univ s ws := by
  apply List.mem_append_right
  simp [dependents, List.mem_filter, hu, hc, hl, hp]

theorem validate_at [DecidableEq S] {reg : Registry L F B} {env : Env S L K F} {univ : List S}
    {s : Snap S F B} {ws : Writes S F B} {x : S}
    (h : routerValidate reg env univ s ws = true) (hx : x ∈ impacted env univ s ws) :
    routeOne reg env s x = true ∧ contractOne env s x = true := by
  unfold routerValidate at h
  have := (List.all_eq_true.mp h) x hx
  simpa [Bool.and_eq_true] using this

theorem routeOne_true {reg : Registry L F B} {env : Env S L K F} {s : Snap S F B} {x : S}
    (h : routeOne reg env s x = true) (hl : (s x).live = true) :
    ∃ ad, reg.get? (env.lang x) = some ad ∧ ad.compile (s x) = true := by
  unfold routeOne at h
  cases hr : reg.get? (env.lang x) with
  | none => rw [hr] at h; cases h
  | some ad =>
      rw [hr] at h
      refine ⟨ad, rfl, ?_⟩
      simpa [hl] using h

theorem contractOne_true {env : Env S L K F} {s : Snap S F B} {c : S}
    (h : contractOne env s c = true) (hc : env.role c = .consumer) (hl : (s c).live = true) :
    (s (env.prodOf c)).live = true ∧ env.compat (s (env.prodOf c)).schema (s c).schema = true := by
  simpa [contractOne, hc, hl, Bool.and_eq_true] using h

/-- **Theorem 1 (Fail-Closed Router):** a routed symbol whose language has no registered adapter
    makes the router reject — whatever the symbol, snapshot, write list or other adapters. -/
theorem router_fail_closed_unknown_lang [DecidableEq S]
    (adapters : Registry L F B) (env : Env S L K F) (univ : List S) (s : Snap S F B)
    (ws : Writes S F B) (x : S) (lang : L)
    (hx : x ∈ impacted env univ s ws) (hLang : env.lang x = lang)
    (hNone : adapters.get? lang = none) :
    routerValidate adapters env univ s ws = false := by
  cases hv : routerValidate adapters env univ s ws with
  | false => rfl
  | true =>
      have h := (validate_at hv hx).1
      unfold routeOne at h
      rw [hLang, hNone] at h
      cases h

/-- Theorem 1 for a written symbol (every written symbol is routed). -/
theorem router_fail_closed_unknown_lang_written [DecidableEq S]
    (adapters : Registry L F B) (env : Env S L K F) (univ : List S) (s : Snap S F B)
    (ws : Writes S F B) (x : S) (lang : L)
    (hx : x ∈ written ws) (hLang : env.lang x = lang) (hNone : adapters.get? lang = none) :
    routerValidate adapters env univ s ws = false :=
  router_fail_closed_unknown_lang adapters env univ s ws x lang (mem_impacted_of_written hx) hLang hNone

/-! ## Two-phase commit with `CrossLangContract` guards -/

/-- HEAD: symbol records plus their commit-stamped versions. -/
structure Head (S F B : Type) where
  syms : Snap S F B
  ver : S → Nat

/-- Equal versions mean equal records (versions are stamped by the committing seq, never reset). -/
def VerCoherent (main base : Head S F B) : Prop :=
  ∀ x, main.ver x = base.ver x → main.syms x = base.syms x

/-- Write-write check: no written symbol changed on HEAD since the base. -/
def NoConflict (main base : Head S F B) (ws : Writes S F B) : Prop :=
  ∀ x ∈ written ws, main.ver x = base.ver x

/-- (out) A written live consumer's producer is unchanged on HEAD since the base. -/
def OutGuard [DecidableEq S] (env : Env S L K F) (main base : Head S F B) (ws : Writes S F B) : Prop :=
  ∀ c r, lookup ws c = some r → env.role c = .consumer → r.live = true →
    env.prodOf c ∉ written ws → main.ver (env.prodOf c) = base.ver (env.prodOf c)

/-- (in) Every consumer of a written producer is unchanged on HEAD since the base (including a
    consumer slot created on HEAD after the base). -/
def InGuard (env : Env S L K F) (main base : Head S F B) (ws : Writes S F B) : Prop :=
  ∀ p ∈ written ws, ∀ c, env.role c = .consumer → env.prodOf c = p → c ∉ written ws →
    main.ver c = base.ver c

/-- The real Phase 2 guards. -/
def Phase2Guards [DecidableEq S] (env : Env S L K F) (main base : Head S F B)
    (ws : Writes S F B) : Prop :=
  NoConflict main base ws ∧ OutGuard env main base ws ∧ InGuard env main base ws

/-- Phase 2 commit: overlay on HEAD, written symbols stamped with `stamp`. -/
def commitHead [DecidableEq S] (main : Head S F B) (ws : Writes S F B) (stamp : Nat) : Head S F B where
  syms := overlay main.syms ws
  ver x := if x ∈ written ws then stamp else main.ver x

/-- **Theorem 2 (Router + `CrossLangContract` Phase 2 Guards Preserve Soundness):** if `main` is
    sound, Phase 1 `routerValidate` accepted the tx's overlay on its base `base`, the HEAD symbol
    table `univ` lists every live symbol of that overlay, and the Phase 2 guards pass against
    HEAD, then the committed HEAD is `LocalSound`, `CrossLangSound`, `NoDanglingContract` and
    `RouterFailClosed` — although the local compilers never see across languages. -/
theorem router_preserves_cross_lang_soundness [DecidableEq S]
    (reg : Registry L F B) (env : Env S L K F) (univ : List S)
    (main base : Head S F B) (ws : Writes S F B) (stamp : Nat)
    (hSound : Sound reg env main.syms)
    (hUniv : ∀ x, (overlay base.syms ws x).live = true → x ∈ univ)
    (hValid : routerValidate reg env univ (overlay base.syms ws) ws = true)
    (hVer : VerCoherent main base)
    (hG : Phase2Guards env main base ws) :
    Sound reg env (commitHead main ws stamp).syms := by
  obtain ⟨hLocal, hCross, _, _⟩ := hSound
  show Sound reg env (overlay main.syms ws)
  apply sound_of_local_cross
  · intro x hx
    by_cases hxw : x ∈ written ws
    · obtain ⟨r, hr⟩ := lookup_some_of_mem hxw
      have hv := (validate_at hValid (mem_impacted_of_written hxw)).1
      rw [overlay_some _ hr] at hx ⊢
      obtain ⟨ad, h1, h2⟩ := routeOne_true hv (by rw [overlay_some _ hr]; exact hx)
      rw [overlay_some _ hr] at h2
      exact ⟨ad, h1, h2⟩
    · rw [overlay_none _ hxw] at hx ⊢
      exact hLocal x hx
  · intro c hc hlive
    by_cases hcw : c ∈ written ws
    · obtain ⟨r, hr⟩ := lookup_some_of_mem hcw
      have hv := (validate_at hValid (mem_impacted_of_written hcw)).2
      have hAlive : (overlay base.syms ws c).live = true := by
        rw [overlay_some _ hr]; rw [overlay_some _ hr] at hlive; exact hlive
      obtain ⟨hpl, hpc⟩ := contractOne_true hv hc hAlive
      have hP : overlay main.syms ws (env.prodOf c) = overlay base.syms ws (env.prodOf c) := by
        by_cases hpw : env.prodOf c ∈ written ws
        · obtain ⟨rp, hrp⟩ := lookup_some_of_mem hpw
          rw [overlay_some _ hrp, overlay_some _ hrp]
        · have hrl : r.live = true := by rw [overlay_some _ hr] at hlive; exact hlive
          have hg := hG.2.1 c r hr hc hrl hpw
          rw [overlay_none _ hpw, overlay_none _ hpw, hVer _ hg]
      have hC : overlay main.syms ws c = overlay base.syms ws c := by
        rw [overlay_some _ hr, overlay_some _ hr]
      rw [hP, hC]
      exact ⟨hpl, hpc⟩
    · have hMc : overlay main.syms ws c = main.syms c := overlay_none _ hcw
      by_cases hpw : env.prodOf c ∈ written ws
      · have hg := hG.2.2 (env.prodOf c) hpw c hc rfl hcw
        have hAc : overlay base.syms ws c = main.syms c := by
          rw [overlay_none _ hcw, hVer c hg]
        have hAlive : (overlay base.syms ws c).live = true := by
          rw [hAc, ← hMc]; exact hlive
        have hmem := mem_impacted_of_dep (hUniv c hAlive) hc hAlive hpw
        obtain ⟨hpl, hpc⟩ := contractOne_true (validate_at hValid hmem).2 hc hAlive
        obtain ⟨rp, hrp⟩ := lookup_some_of_mem hpw
        have hP : overlay main.syms ws (env.prodOf c) = overlay base.syms ws (env.prodOf c) := by
          rw [overlay_some _ hrp, overlay_some _ hrp]
        rw [hP, hMc, ← hAc]
        exact ⟨hpl, hpc⟩
      · have hP : overlay main.syms ws (env.prodOf c) = main.syms (env.prodOf c) := overlay_none _ hpw
        rw [hMc] at hlive
        rw [hP, hMc]
        exact hCross c hc hlive

/-- One accepted commit: Phase 1 on the tx's base, Phase 2 guards against HEAD. -/
inductive Accepted [DecidableEq S] (reg : Registry L F B) (env : Env S L K F) :
    Head S F B → Head S F B → Prop where
  | commit (main base : Head S F B) (ws : Writes S F B) (univ : List S) (stamp : Nat) :
      (∀ x, (overlay base.syms ws x).live = true → x ∈ univ) →
      routerValidate reg env univ (overlay base.syms ws) ws = true →
      VerCoherent main base →
      Phase2Guards env main base ws →
      Accepted reg env main (commitHead main ws stamp)

/-- Reflexive-transitive closure. -/
inductive Steps {α : Type} (R : α → α → Prop) : α → α → Prop where
  | refl (a : α) : Steps R a a
  | tail {a b c : α} : Steps R a b → R b c → Steps R a c

/-- Theorem 2 along ANY sequence of accepted commits. -/
theorem commit_sequence_preserves_sound [DecidableEq S]
    (reg : Registry L F B) (env : Env S L K F) {h0 h : Head S F B}
    (h0Sound : Sound reg env h0.syms) (hSteps : Steps (Accepted reg env) h0 h) :
    Sound reg env h.syms := by
  induction hSteps with
  | refl => exact h0Sound
  | tail _ hStep ih =>
      cases hStep with
      | commit base ws univ stamp hUniv hValid hVer hG =>
          exact router_preserves_cross_lang_soundness reg env univ _ base ws stamp ih hUniv hValid hVer hG

/-! ## Atomic polyglot upgrade -/

/-- Every contract name's producer slot has the producer role. -/
def ProducersWellFormed (env : Env S L K F) : Prop := ∀ k, env.role (env.producer k) = .producer

/-- **Theorem 3 (Atomic Polyglot Upgrade):** a single tx that writes producer `p` (Lang A) with a
    live record `rp` and rewrites EVERY live consumer of `p` (Lang B) to an expected schema
    compatible with `rp`, all with registered adapters whose local compilers accept the new
    records, passes `routerValidate` and lands; `main` only ever holds the two sound states before
    and after it (zero intermediate broken states). -/
theorem atomic_polyglot_upgrade_preserves_sound [DecidableEq S]
    (reg : Registry L F B) (env : Env S L K F) (univ : List S) (main : Head S F B)
    (ws : Writes S F B) (stamp : Nat) (p : S) (rp : Rec F B)
    (hWF : ProducersWellFormed env)
    (hSound : Sound reg env main.syms)
    (hUniv : ∀ x, (overlay main.syms ws x).live = true → x ∈ univ)
    (hPRole : env.role p = .producer) (hP : lookup ws p = some rp) (hPLive : rp.live = true)
    (hOnly : ∀ x r, lookup ws x = some r → x = p ∨ (env.role x = .consumer ∧ env.prodOf x = p))
    (hAllConsumers : ∀ c, env.role c = .consumer → env.prodOf c = p → (main.syms c).live = true →
      c ∈ written ws)
    (hAdapters : ∀ x r, lookup ws x = some r →
      ∃ ad, reg.get? (env.lang x) = some ad ∧ (r.live = true → ad.compile r = true))
    (hCompat : ∀ c r, lookup ws c = some r → env.role c = .consumer → r.live = true →
      env.compat rp.schema r.schema = true) :
    routerValidate reg env univ (overlay main.syms ws) ws = true ∧
    ∀ h ∈ [main, commitHead main ws stamp], Sound reg env h.syms := by
  have hValid : routerValidate reg env univ (overlay main.syms ws) ws = true := by
    unfold routerValidate
    apply List.all_eq_true.mpr
    intro x hx
    -- every impacted symbol is written: an unwritten dependent would be a live consumer of `p`
    have hxw : x ∈ written ws := by
      rcases List.mem_append.mp hx with hw | hd
      · exact hw
      · simp only [dependents, List.mem_filter, Bool.and_eq_true, decide_eq_true_eq] at hd
        obtain ⟨_, ⟨hc, hl⟩, hpw⟩ := hd
        apply Classical.byContradiction
        intro hn
        obtain ⟨rq, hrq⟩ := lookup_some_of_mem hpw
        have hprod : env.prodOf x = p := by
          rcases hOnly _ rq hrq with he | ⟨hrole, _⟩
          · exact he
          · have := hWF (env.contract x)
            unfold Env.prodOf at hrole
            rw [this] at hrole
            cases hrole
        rw [overlay_none _ hn] at hl
        exact hn (hAllConsumers x hc hprod hl)
    obtain ⟨r, hr⟩ := lookup_some_of_mem hxw
    obtain ⟨ad, had, hcomp⟩ := hAdapters x r hr
    have hroute : routeOne reg env (overlay main.syms ws) x = true := by
      unfold routeOne
      rw [had, overlay_some _ hr]
      cases hl : r.live with
      | false => rfl
      | true => simp [hcomp hl]
    have hcontract : contractOne env (overlay main.syms ws) x = true := by
      unfold contractOne
      rw [overlay_some _ hr]
      by_cases hc : env.role x = .consumer
      · cases hl : r.live with
        | false => simp
        | true =>
            have hprod : env.prodOf x = p := by
              rcases hOnly x r hr with he | ⟨_, hp⟩
              · rw [he, hPRole] at hc
                cases hc
              · exact hp
            rw [hprod, overlay_some _ hP]
            simp [hPLive, hCompat x r hr hc hl]
      · simp [hc]
    simp [hroute, hcontract]
  refine ⟨hValid, ?_⟩
  intro h hh
  simp only [List.mem_cons, List.not_mem_nil, or_false] at hh
  rcases hh with rfl | rfl
  · exact hSound
  · exact router_preserves_cross_lang_soundness reg env univ main main ws stamp hSound hUniv hValid
      (fun _ _ => rfl) ⟨fun _ _ => rfl, fun _ _ _ _ _ _ => rfl, fun _ _ _ _ _ _ => rfl⟩

/-- The producer-only half of a breaking upgrade leaves a live consumer incompatible: the
    consumer has to move in the SAME transaction. -/
theorem producer_only_upgrade_breaks [DecidableEq S]
    (env : Env S L K F) (s : Snap S F B) (c : S) (rp : Rec F B)
    (hc : env.role c = .consumer) (hl : (s c).live = true) (hne : env.prodOf c ≠ c)
    (hBreak : env.compat rp.schema (s c).schema = false) :
    ¬ CrossLangSound env (overlay s [(env.prodOf c, rp)]) := by
  intro h
  have hcl : (overlay s [(env.prodOf c, rp)] c).live = true := by
    simp [overlay, lookup, hne, hl]
  have := (h c hc hcl).2
  simp [overlay, lookup, hne] at this
  rw [hBreak] at this
  cases this

end Router

/-! ## Constructive counter-witnesses (concrete Rust producer / TypeScript consumers) -/

namespace Demo

inductive DSym where
  | P   -- Rust `struct User`         (`@sace-contract User producer`)
  | C   -- TypeScript `interface User` (`@sace-contract User consumer`)
  | C2  -- a second TypeScript consumer slot
  deriving DecidableEq

inductive DLang where
  | rust
  | ts
  deriving DecidableEq

inductive Field where
  | email
  | mail
  deriving DecidableEq

abbrev Schema := List Field

/-- Structural subtyping: every expected field is present in the producer's schema. -/
def subsetCompat (sch expected : Schema) : Bool := expected.all (fun f => sch.contains f)

def env : Env DSym DLang Unit Schema where
  lang := fun | .P => .rust | .C => .ts | .C2 => .ts
  role := fun | .P => .producer | .C => .consumer | .C2 => .consumer
  contract := fun _ => ()
  producer := fun _ => .P
  compat := subsetCompat

/-- `rustc` and `tsgo` registered, both accepting every record (the program is locally valid). -/
def reg : Registry DLang Schema Unit where
  get? := fun _ => some ⟨fun _ => true⟩

def univ : List DSym := [.P, .C, .C2]

def rec (live : Bool) (sch : Schema) : Rec Schema Unit := ⟨live, sch, ()⟩

/-- `struct User { email }` / `interface User { email }`. -/
def s1 : Snap DSym Schema Unit := fun | .P => rec true [.email] | .C => rec true [.email] | .C2 => rec false []
/-- `struct User { mail }` / `interface User { mail }`. -/
def s3 : Snap DSym Schema Unit := fun | .P => rec true [.mail] | .C => rec true [.mail] | .C2 => rec false []

/-- The Rust-only rename `email -> mail`. -/
def renameRust : Writes DSym Schema Unit := [(.P, rec true [.mail])]
def s2 : Snap DSym Schema Unit := overlay s1 renameRust

/-- A local compiler for language `l` only sees `l`'s slice of the program. -/
def SliceLocal (l : DLang) (comp : Snap DSym Schema Unit → Bool) : Prop :=
  ∀ s s', (∀ x, env.lang x = l → s x = s' x) → comp s = comp s'

theorem s1_sound : CrossLangSound env s1 := by
  intro c; cases c <;> decide

theorem s3_sound : CrossLangSound env s3 := by
  intro c; cases c <;> decide

theorem s2_unsound : ¬ CrossLangSound env s2 := by
  intro h
  have := (h .C rfl rfl).2
  revert this
  decide

/-- Agent A's tx: rename the Rust producer field AND the existing TS consumer. -/
def wsA : Writes DSym Schema Unit := [(.P, rec true [.mail]), (.C, rec true [.mail])]
/-- Agent B's tx (opened on the old HEAD): create TS consumer `C2` expecting `email`. -/
def wsB : Writes DSym Schema Unit := [(.C2, rec true [.email])]

def main0 : Head DSym Schema Unit := ⟨s1, fun _ => 0⟩
def main1 : Head DSym Schema Unit := commitHead main0 wsA 1

end Demo

section DemoWitness

open Demo

/-- **Theorem 4 (Local Compilers Miss the Cross-Language Break):** for EVERY slice-local `rustc`
    and `tsgo` that accept the two sound programs `s3` (Rust side) and `s1` (TypeScript side), the
    Rust-only rename `s2 = s1 ⊕ {P ↦ User { mail }}` passes `rustc` AND `tsgo`, yet
    `CrossLangSound s2` is `False`; the router with the `CrossLangContract` check rejects it. -/
theorem counter_witness_local_compilers_miss_cross_lang_break
    (rustc tsgo : Snap DSym Schema Unit → Bool)
    (hRust : SliceLocal .rust rustc) (hTs : SliceLocal .ts tsgo)
    (hRust3 : rustc s3 = true) (hTs1 : tsgo s1 = true) :
    written renameRust = [.P] ∧ env.lang .P = .rust ∧
    CrossLangSound env s1 ∧ CrossLangSound env s3 ∧
    rustc s2 = true ∧ tsgo s2 = true ∧ ¬ CrossLangSound env s2 ∧
    routerValidate reg env univ s2 renameRust = false := by
  refine ⟨rfl, rfl, s1_sound, s3_sound, ?_, ?_, s2_unsound, by decide⟩
  · rw [hRust s2 s3 (fun x hx => by cases x <;> first | rfl | cases hx)]
    exact hRust3
  · rw [hTs s2 s1 (fun x hx => by cases x <;> first | rfl | cases hx)]
    exact hTs1

/-- Theorem 4 is not vacuous: the always-accepting compilers are slice-local. -/
theorem counter_witness_local_compilers_concrete :
    ∃ rustc tsgo : Snap DSym Schema Unit → Bool,
      SliceLocal .rust rustc ∧ SliceLocal .ts tsgo ∧ rustc s2 = true ∧ tsgo s2 = true ∧
      ¬ CrossLangSound env s2 :=
  ⟨fun _ => true, fun _ => true, fun _ _ _ => rfl, fun _ _ _ => rfl, rfl, rfl, s2_unsound⟩

/-- **Theorem 5 (Omitting `CrossLangContract` From the Phase 2 Guards Admits a Race):** A's
    atomic upgrade passes Phase 1 and lands soundly; B's consumer, validated on the old base,
    passes Phase 1 and the write-write check against the new HEAD — so a Phase 2 without the
    `CrossLangContract` guards lands it, breaking `CrossLangSound`. The real guards reject it. -/
theorem counter_witness_missing_cross_lang_impact_race :
    routerValidate reg env univ (overlay main0.syms wsA) wsA = true ∧
    Phase2Guards env main0 main0 wsA ∧
    CrossLangSound env main1.syms ∧
    routerValidate reg env univ (overlay main0.syms wsB) wsB = true ∧
    NoConflict main1 main0 wsB ∧
    ¬ CrossLangSound env (commitHead main1 wsB 2).syms ∧
    ¬ Phase2Guards env main1 main0 wsB := by
  refine ⟨by decide, ⟨fun _ _ => rfl, fun _ _ _ _ _ _ => rfl, fun _ _ _ _ _ _ => rfl⟩,
    ?_, by decide, ?_, ?_, ?_⟩
  · intro c; cases c <;> decide
  · intro x hx
    simp only [wsB, written, List.map_cons, List.map_nil, List.mem_cons, List.not_mem_nil,
      or_false] at hx
    subst hx
    decide
  · intro h
    have := (h .C2 rfl rfl).2
    revert this
    decide
  · intro ⟨_, hOut, _⟩
    have := hOut .C2 (rec true [.email]) rfl rfl rfl (by decide)
    revert this
    decide


end DemoWitness

/-! ## Incremental O(k) body FTS5 index (`head_bodies_fts`) -/

section Fts

variable {S B Q : Type}

/-- Point update of a function. -/
def upd [DecidableEq S] {β : Type} (f : S → β) (a : S) (b : β) : S → β := fun x => if x = a then b else f x

/-- Live HEAD bodies (`none` = absent / deleted). -/
abbrev BodyHead (S B : Type) := S → Option B

/-- The FTS5 rows `(symbol_id, body)` of `head_bodies_fts` (a row SET: a missed `DELETE` leaves a
    stale row even if the id is re-inserted). -/
abbrev FtsRows (S B : Type) := S → B → Prop

inductive FtsOp (S B : Type) where
  | del : S → FtsOp S B
  | ins : S → B → FtsOp S B

def FtsOp.id : FtsOp S B → S
  | .del x => x
  | .ins x _ => x

def applyOp (idx : FtsRows S B) : FtsOp S B → FtsRows S B
  | .del x => fun y b => y ≠ x ∧ idx y b
  | .ins x b => fun y b' => (y = x ∧ b' = b) ∨ idx y b'

def applyOps (idx : FtsRows S B) (ops : List (FtsOp S B)) : FtsRows S B := ops.foldl applyOp idx

/-- A delta commit's writes `(symbol_id, new body or none = delete)`, applied in order. -/
abbrev BodyWrites (S B : Type) := List (S × Option B)

def applyDelta [DecidableEq S] (head : BodyHead S B) (ws : BodyWrites S B) : BodyHead S B :=
  ws.foldl (fun h w => upd h w.1 w.2) head

/-- The FTS ops of one write: `DELETE` the id, then re-`INSERT` it if it is live. -/
def writeOps (x : S) : Option B → List (FtsOp S B)
  | some b => [.del x, .ins x b]
  | none => [.del x]

/-- The O(k) delta: the ops of the written ids only. -/
def deltaOps : BodyWrites S B → List (FtsOp S B)
  | [] => []
  | (x, ob) :: rest => writeOps x ob ++ deltaOps rest

def Coherent (idx : FtsRows S B) (head : BodyHead S B) : Prop := ∀ x b, idx x b ↔ head x = some b

def GrepFts (matchQ : Q → B → Bool) (idx : FtsRows S B) (q : Q) (x : S) : Prop :=
  ∃ b, idx x b ∧ matchQ q b = true

def GrepScan (matchQ : Q → B → Bool) (head : BodyHead S B) (q : Q) (x : S) : Prop :=
  ∃ b, head x = some b ∧ matchQ q b = true

theorem applyOps_append (idx : FtsRows S B) (l1 l2 : List (FtsOp S B)) :
    applyOps idx (l1 ++ l2) = applyOps (applyOps idx l1) l2 := by
  simp [applyOps, List.foldl_append]

theorem coherent_writeOps [DecidableEq S] {idx : FtsRows S B} {head : BodyHead S B}
    (hC : Coherent idx head) (x : S) (ob : Option B) :
    Coherent (applyOps idx (writeOps x ob)) (upd head x ob) := by
  intro y b
  cases ob with
  | none =>
      simp only [writeOps, applyOps, List.foldl, applyOp, upd]
      by_cases hy : y = x
      · simp [hy]
      · simp [hy, hC y b]
  | some b0 =>
      simp only [writeOps, applyOps, List.foldl, applyOp, upd]
      by_cases hy : y = x
      · simp [hy, eq_comm]
      · simp [hy, hC y b]

theorem grep_of_coherent (matchQ : Q → B → Bool) {idx : FtsRows S B} {head : BodyHead S B}
    (hC : Coherent idx head) (q : Q) (x : S) :
    GrepFts matchQ idx q x ↔ GrepScan matchQ head q x := by
  constructor
  · intro ⟨b, hb, hm⟩; exact ⟨b, (hC x b).mp hb, hm⟩
  · intro ⟨b, hb, hm⟩; exact ⟨b, (hC x b).mpr hb, hm⟩

/-- **Theorem 6 (O(k) Body-FTS Delta Preserves Coherence):** applying the delta ops of `ws` to a
    `head_bodies_fts` coherent with `head` yields an index coherent with `apply_delta(head, ws)`;
    hence `grep_fts = grep_scan` on the new HEAD for EVERY query (zero missed hits, zero ghosts). -/
theorem body_fts_delta_preserves_coherence [DecidableEq S] (matchQ : Q → B → Bool)
    (idx : FtsRows S B) (head : BodyHead S B) (ws : BodyWrites S B)
    (hC : Coherent idx head) :
    Coherent (applyOps idx (deltaOps ws)) (applyDelta head ws) ∧
    ∀ q x, GrepFts matchQ (applyOps idx (deltaOps ws)) q x ↔ GrepScan matchQ (applyDelta head ws) q x := by
  have hCoh : Coherent (applyOps idx (deltaOps ws)) (applyDelta head ws) := by
    induction ws generalizing idx head with
    | nil => exact hC
    | cons w rest ih =>
        obtain ⟨x, ob⟩ := w
        show Coherent (applyOps idx (writeOps x ob ++ deltaOps rest)) (applyDelta (upd head x ob) rest)
        rw [applyOps_append]
        exact ih _ _ (coherent_writeOps hC x ob)
  exact ⟨hCoh, fun q x => grep_of_coherent matchQ hCoh q x⟩

theorem writeOps_length (x : S) (ob : Option B) : (writeOps x ob).length ≤ 2 := by
  cases ob <;> simp [writeOps]

theorem applyOp_other (idx : FtsRows S B) (op : FtsOp S B) (y : S) (hy : y ≠ op.id) (b : B) :
    applyOp idx op y b ↔ idx y b := by
  cases op with
  | del x => simp [applyOp, FtsOp.id] at hy ⊢; exact fun _ => hy
  | ins x b0 => simp [applyOp, FtsOp.id] at hy ⊢; simp [hy]

theorem applyOps_other (idx : FtsRows S B) (ops : List (FtsOp S B)) (y : S)
    (hy : ∀ op ∈ ops, y ≠ op.id) (b : B) : applyOps idx ops y b ↔ idx y b := by
  induction ops generalizing idx with
  | nil => exact Iff.rfl
  | cons op rest ih =>
      show applyOps (applyOp idx op) rest y b ↔ idx y b
      rw [ih (applyOp idx op) (fun o ho => hy o (List.mem_cons_of_mem _ ho))]
      exact applyOp_other idx op y (hy op (List.mem_cons_self ..)) b

theorem deltaOps_ids (ws : BodyWrites S B) : ∀ op ∈ deltaOps ws, op.id ∈ ws.map Prod.fst := by
  induction ws with
  | nil => intro op h; cases h
  | cons w rest ih =>
      obtain ⟨x, ob⟩ := w
      intro op h
      simp only [deltaOps, List.mem_append] at h
      simp only [List.map_cons, List.mem_cons]
      rcases h with h | h
      · left
        cases ob <;> simp [writeOps] at h <;> rcases h with rfl | rfl <;> rfl
      · exact Or.inr (ih op h)

/-- **Theorem 7 (O(k) Touch Bound):** a delta commit of `k = ws.length` writes issues at most
    `2k` FTS mutations, every one on a written id, and every other row of `head_bodies_fts` is left
    exactly as it was — independent of the total number of indexed symbols `N`. -/
theorem body_fts_delta_touch_bound (idx : FtsRows S B) (ws : BodyWrites S B) :
    (deltaOps ws).length ≤ 2 * ws.length ∧
    (∀ op ∈ deltaOps ws, op.id ∈ ws.map Prod.fst) ∧
    (∀ y, y ∉ ws.map Prod.fst → ∀ b, applyOps idx (deltaOps ws) y b ↔ idx y b) := by
  refine ⟨?_, deltaOps_ids ws, ?_⟩
  · induction ws with
    | nil => simp [deltaOps]
    | cons w rest ih =>
        obtain ⟨x, ob⟩ := w
        simp only [deltaOps, List.length_append, List.length_cons]
        have := writeOps_length x ob
        omega
  · intro y hy b
    apply applyOps_other
    intro op hop he
    exact hy (he ▸ deltaOps_ids ws op hop)

end Fts

end SACE.Polyglot
