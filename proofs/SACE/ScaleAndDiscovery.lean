/-!
# SACE.ScaleAndDiscovery — Unbounded Proofs for Barrel / Alias Resolution, Atomic `rename_symbol`,
# Sparse Overlay `run_tests`, the Incremental O(k) Search Index and Grouped Surgical Export

Matches `models/scale_and_discovery.qnt` (exhaustive TLC on 2 agents / 3 symbol slots / 2 barrel
modules + 1 workspace alias / 3 paths / 2 txs). The theorems here hold for ALL module, symbol,
name, path, doc, token, container, file-content and query types, ALL re-export graphs (cycles
included), ALL module tables, ALL snapshots, ALL staged write lists, ALL repo directories and
inode tables, ALL path lists and ALL commit sequences. Lean 4 core only (no Mathlib), zero
`sorry`, standard axioms only.

1. `barrel_resolve_terminates_and_sound` — the fuel-bounded (`fuel = |modules|`), visited-set
   transitive re-export resolver is total (structural recursion: it terminates on EVERY re-export
   graph, including `M1 -> M2 -> M1` cycles) and returns `resolved s` EXACTLY when the alias /
   `export *` chain reaches the canonical symbol `s`, and `unresolved` EXACTLY when no chain
   reaches any symbol — so `callers_complete_or_flagged` never reports a reachable importer
   missing with `coverage_complete = true`.
2. `atomic_rename_preserves_caller_coherence` — Phase 1 caller validation on the tx's base + the
   Phase 2 guards preserve `AllCallersMatchDisplayName`; the atomic rename writes (definition +
   every live caller) pass validation and land coherently; and Phase 2 rejects a concurrent tx
   whose caller still uses the old name (which, committed unguarded, would break coherence);
   `commit_sequence_preserves_callers`: along every sequence of accepted commits.
3. `counter_witness_metadata_rename_breaks_callers` — a metadata-only rename passes the
   metadata-only validator and the Phase 2 guards, yet leaves a live caller mismatched.
4. `sparse_overlay_preserves_repo_and_matches_full` — materializing a sparse overlay (untouched
   dirs symlinked / files hardlinked to `repo_root`'s inodes, changed / created files unlinked and
   written as FRESH inodes, deleted files omitted) leaves every `repo_root` read unchanged and
   reads, on EVERY path, exactly what the full materialization reads (= the projection).
5. `counter_witness_inplace_write_corrupts_repo` — writing a changed file through the shared
   (hardlinked) inode changes `repo_root`.
6. `search_fts_delta_preserves_exact_query` — the O(k) `head_search_fts` delta (`DELETE` each
   written id, re-`INSERT` it if live; renames, moves, creates, deletes) keeps
   `query_fts(q) = query_scan(head', q)` for EVERY token query `q`, with at most
   `2 * writes.length` FTS mutations, all on written ids.
7. `surgical_grouped_equiv_naive` — grouping live members by container ONCE (one pass over the
   symbols) yields exactly the naive per-container scan's member lists, hence exactly the same
   `text_changed_containers`.
-/

namespace SACE.ScaleAndDiscovery

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-! ## 1. Transitive barrel re-export & workspace alias resolution -/

section Barrel

variable {M S : Type}

/-- Where an alias mapping or a barrel's `export * from …` points: a canonical symbol, another
    barrel module, or nothing (unmapped alias / missing file). -/
inductive Target (M S : Type) where
  | sym : S → Target M S
  | mod : M → Target M S
  | none : Target M S

/-- The stored resolution of an import edge: never a third, silent outcome. -/
inductive Resolution (S : Type) where
  | resolved : S → Resolution S
  | unresolved : Resolution S
  deriving DecidableEq

/-- `Chain next t ms s`: following the re-export graph `next` from `t` visits the barrel modules
    `ms` (in order) and lands on the canonical symbol `s`. -/
inductive Chain (next : M → Target M S) : Target M S → List M → S → Prop where
  | sym (s : S) : Chain next (.sym s) [] s
  | mod {m : M} {ms : List M} {s : S} : Chain next (next m) ms s → Chain next (.mod m) (m :: ms) s

/-- The resolver: `fuel` module hops, `seen` = modules already visited on this walk. Structural
    recursion on `fuel`, so it terminates on every graph. -/
def resolveAux [DecidableEq M] (next : M → Target M S) : Nat → List M → Target M S → Resolution S
  | _, _, .sym s => .resolved s
  | _, _, .none => .unresolved
  | 0, _, .mod _ => .unresolved
  | n + 1, seen, .mod m =>
      if m ∈ seen then .unresolved else resolveAux next n (m :: seen) (next m)

/-- `resolve_import`: fuel = the number of barrel modules in the workspace module table `univ`. -/
def resolve [DecidableEq M] (univ : List M) (next : M → Target M S) (start : Target M S) : Resolution S :=
  resolveAux next univ.length [] start

theorem resolveAux_sound [DecidableEq M] (next : M → Target M S) :
    ∀ (n : Nat) (seen : List M) (t : Target M S) (s : S),
      resolveAux next n seen t = .resolved s → ∃ ms, Chain next t ms s := by
  intro n
  induction n with
  | zero =>
      intro seen t s h
      cases t with
      | sym s' => simp [resolveAux] at h; subst h; exact ⟨[], .sym _⟩
      | mod m => simp [resolveAux] at h
      | none => simp [resolveAux] at h
  | succ n ih =>
      intro seen t s h
      cases t with
      | sym s' => simp [resolveAux] at h; subst h; exact ⟨[], .sym _⟩
      | none => simp [resolveAux] at h
      | mod m =>
          simp only [resolveAux] at h
          by_cases hm : m ∈ seen
          · simp [hm] at h
          · simp only [hm, ↓reduceIte] at h
            obtain ⟨ms, hc⟩ := ih _ _ _ h
            exact ⟨m :: ms, .mod hc⟩

theorem resolveAux_complete [DecidableEq M] (next : M → Target M S) {t : Target M S}
    {ms : List M} {s : S} (hc : Chain next t ms s) :
    ∀ (n : Nat) (seen : List M), ms.Nodup → (∀ m ∈ ms, m ∉ seen) → ms.length ≤ n →
      resolveAux next n seen t = .resolved s := by
  induction hc with
  | sym s' =>
      intro n seen _ _ _
      cases n <;> rfl
  | @mod m ms s _ ih =>
      intro n seen hnd hfresh hlen
      cases n with
      | zero => simp at hlen
      | succ n =>
          have hm : m ∉ seen := hfresh m (List.mem_cons_self ..)
          have hnd' := List.nodup_cons.mp hnd
          simp only [resolveAux, hm, ↓reduceIte]
          apply ih n (m :: seen) hnd'.2
          · intro m' hm' hin
            rcases List.mem_cons.mp hin with h | h
            · exact hnd'.1 (h ▸ hm')
            · exact hfresh m' (List.mem_cons_of_mem _ hm') h
          · simp at hlen; omega

/-- Chains are unique: the re-export graph is a function. -/
theorem chain_unique {next : M → Target M S} {t : Target M S} {ms ms' : List M} {s s' : S}
    (h : Chain next t ms s) (h' : Chain next t ms' s') : ms = ms' ∧ s = s' := by
  induction h generalizing ms' with
  | sym _ => cases h'; exact ⟨rfl, rfl⟩
  | mod _ ih =>
      cases h' with
      | mod h'' =>
          obtain ⟨e1, e2⟩ := ih h''
          exact ⟨e1 ▸ rfl, e2⟩

/-- A module on a chain starts a (no longer) suffix chain to the same symbol. -/
theorem chain_suffix {next : M → Target M S} {t : Target M S} {ms : List M} {s : S}
    (h : Chain next t ms s) : ∀ m ∈ ms, ∃ ms', Chain next (.mod m) ms' s ∧ ms'.length ≤ ms.length := by
  induction h with
  | sym _ => intro m hm; cases hm
  | @mod m0 ms0 s0 hc ih =>
      intro m hm
      rcases List.mem_cons.mp hm with e | hm
      · subst e; exact ⟨m :: ms0, .mod hc, Nat.le_refl _⟩
      · obtain ⟨ms', h1, h2⟩ := ih m hm
        exact ⟨ms', h1, by simp; omega⟩

/-- Every chain that reaches a symbol is acyclic (a revisited module would loop forever). -/
theorem chain_nodup {next : M → Target M S} {t : Target M S} {ms : List M} {s : S}
    (h : Chain next t ms s) : ms.Nodup := by
  induction h with
  | sym _ => exact List.nodup_nil
  | @mod m ms0 s0 hc ih =>
      refine List.nodup_cons.mpr ⟨?_, ih⟩
      intro hm
      obtain ⟨ms', h1, h2⟩ := chain_suffix hc m hm
      have := (chain_unique h1 (.mod hc)).1
      subst this
      simp at h2
      omega

/-- Pigeonhole: a duplicate-free list of table entries is no longer than the table. -/
theorem nodup_length_le [DecidableEq M] :
    ∀ (l univ : List M), l.Nodup → (∀ m ∈ l, m ∈ univ) → l.length ≤ univ.length := by
  intro l
  induction l with
  | nil => intro _ _ _; simp
  | cons a l ih =>
      intro univ hnd hsub
      have hnd' := List.nodup_cons.mp hnd
      have ha : a ∈ univ := hsub a (List.mem_cons_self ..)
      have hl := ih (univ.erase a) hnd'.2 (fun m hm => by
        have hne : m ≠ a := fun e => hnd'.1 (e ▸ hm)
        exact (List.mem_erase_of_ne hne).mpr (hsub m (List.mem_cons_of_mem _ hm)))
      rw [List.length_erase_of_mem ha] at hl
      have : 0 < univ.length := List.length_pos_of_mem ha
      simp; omega

/-- **Theorem 1 (Barrel Resolution Terminates and Is Sound):** for EVERY re-export graph `next`
    (cycles included) whose barrel modules are listed in the module table `univ`, the resolver
    (a total function: it terminates by construction) returns `resolved s` iff the alias /
    `export *` chain from `start` reaches the canonical symbol `s`, and `unresolved` iff no chain
    reaches any symbol. In particular a valid resolution on an (automatically acyclic) chain is
    NEVER dropped, and the `callers_complete_or_flagged` report — importers whose edge resolves to
    `s`, `coverage_complete` iff no edge is `unresolved` — lists every importer that reaches `s`,
    and reports zero callers with complete coverage only when NO importer reaches `s`. -/
theorem barrel_resolve_terminates_and_sound [DecidableEq M] [DecidableEq S]
    (univ : List M) (next : M → Target M S) (hUniv : ∀ m : M, m ∈ univ) :
    (∀ start s, resolve univ next start = .resolved s ↔ ∃ ms, Chain next start ms s) ∧
    (∀ start, resolve univ next start = .unresolved ↔ ¬ ∃ ms s, Chain next start ms s) ∧
    (∀ {I : Type} (imports : List (I × Target M S)) (s : S),
      let callers := imports.filter (fun e => decide (resolve univ next e.2 = .resolved s))
      let complete := imports.all (fun e => decide (resolve univ next e.2 ≠ .unresolved))
      (∀ e ∈ imports, (∃ ms, Chain next e.2 ms s) → e ∈ callers) ∧
      (callers = [] → complete = true → ∀ e ∈ imports, ¬ ∃ ms, Chain next e.2 ms s)) := by
  have hres : ∀ start s, resolve univ next start = .resolved s ↔ ∃ ms, Chain next start ms s := by
    intro start s
    constructor
    · exact resolveAux_sound next _ _ _ _
    · intro ⟨ms, hc⟩
      exact resolveAux_complete next hc _ [] (chain_nodup hc) (fun _ _ h => by cases h)
        (nodup_length_le ms univ (chain_nodup hc) (fun m _ => hUniv m))
  refine ⟨hres, ?_, ?_⟩
  · intro start
    constructor
    · intro h ⟨ms, s, hc⟩
      rw [(hres start s).mpr ⟨ms, hc⟩] at h
      cases h
    · intro h
      cases hr : resolve univ next start with
      | unresolved => rfl
      | resolved s => exact absurd ⟨_, s, ((hres start s).mp hr).choose_spec⟩ h
  · intro I imports s
    simp only
    constructor
    · intro e he hc
      exact List.mem_filter.mpr ⟨he, by simp [(hres e.2 s).mpr hc]⟩
    · intro hnil _ e he hc
      have : e ∈ imports.filter (fun e => decide (resolve univ next e.2 = .resolved s)) :=
        List.mem_filter.mpr ⟨he, by simp [(hres e.2 s).mpr hc]⟩
      rw [hnil] at this
      cases this

/-- Concrete sanity checks: a 2-hop barrel chain resolves, a cycle and an unmapped alias are
    flagged `unresolved`. -/
inductive DMod where
  | m1
  | m2
  deriving DecidableEq

def twoHop : DMod → Target DMod Unit
  | .m1 => .mod .m2
  | .m2 => .sym ()

def cyclic : DMod → Target DMod Unit
  | .m1 => .mod .m2
  | .m2 => .mod .m1

example : resolve [DMod.m1, .m2] twoHop (.mod .m1) = .resolved () := by decide
example : resolve [DMod.m1, .m2] cyclic (.mod .m1) = .unresolved := by decide
example : resolve [DMod.m1, .m2] cyclic (.none) = .unresolved := by decide

end Barrel

/-! ## 2. Atomic `rename_symbol` -/

section Rename

variable {S N : Type}

/-- A symbol record: liveness, its `display_name`, the definition it calls (`none` for a pure
    definition) and the name its body uses for that call. -/
structure SymRec (S N : Type) where
  live : Bool
  name : N
  callee : Option S
  refName : N

abbrev Snap (S N : Type) := S → SymRec S N

abbrev Writes (S N : Type) := List (S × SymRec S N)

def lookup [DecidableEq S] : Writes S N → S → Option (SymRec S N)
  | [], _ => none
  | (y, r) :: rest, x => if y = x then some r else lookup rest x

def written (ws : Writes S N) : List S := ws.map Prod.fst

def overlay [DecidableEq S] (s : Snap S N) (ws : Writes S N) : Snap S N :=
  fun x => (lookup ws x).getD (s x)

theorem lookup_none_iff [DecidableEq S] (ws : Writes S N) (x : S) :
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

theorem lookup_some_of_mem [DecidableEq S] {ws : Writes S N} {x : S} (h : x ∈ written ws) :
    ∃ r, lookup ws x = some r := by
  cases hl : lookup ws x with
  | none => exact absurd h ((lookup_none_iff ws x).mp hl)
  | some r => exact ⟨r, rfl⟩

theorem overlay_some [DecidableEq S] (s : Snap S N) {ws : Writes S N} {x : S} {r : SymRec S N}
    (h : lookup ws x = some r) : overlay s ws x = r := by
  simp [overlay, h]

theorem overlay_none [DecidableEq S] (s : Snap S N) {ws : Writes S N} {x : S}
    (h : x ∉ written ws) : overlay s ws x = s x := by
  simp [overlay, (lookup_none_iff ws x).mpr h]

/-- Caller `c` (if live and calling `d`) calls a live `d` by `d`'s current `display_name`. -/
def CallerOk (s : Snap S N) (c : S) : Prop :=
  (s c).live = true → ∀ d, (s c).callee = some d → (s d).live = true ∧ (s c).refName = (s d).name

def AllCallersMatchDisplayName (s : Snap S N) : Prop := ∀ c, CallerOk s c

def callerOkB [DecidableEq N] (s : Snap S N) (c : S) : Bool :=
  !(s c).live ||
    match (s c).callee with
    | none => true
    | some d => (s d).live && decide ((s c).refName = (s d).name)

theorem callerOk_of_B [DecidableEq N] {s : Snap S N} {c : S} (h : callerOkB s c = true) :
    CallerOk s c := by
  intro hl d hd
  simp only [callerOkB, hl, Bool.not_true, Bool.false_or, hd, Bool.and_eq_true, decide_eq_true_eq] at h
  exact h

theorem callerOkB_of [DecidableEq N] {s : Snap S N} {c : S} (h : CallerOk s c) :
    callerOkB s c = true := by
  unfold callerOkB
  cases hl : (s c).live with
  | false => rfl
  | true =>
      cases hd : (s c).callee with
      | none => rfl
      | some d =>
          obtain ⟨h1, h2⟩ := h hl d hd
          simp [h1, h2]

/-- Live callers (enumerated from the HEAD symbol table `univ`) of a written definition. -/
def dependents [DecidableEq S] (univ : List S) (s : Snap S N) (w : List S) : List S :=
  univ.filter (fun c => (s c).live &&
    match (s c).callee with
    | none => false
    | some d => decide (d ∈ w))

def impacted [DecidableEq S] (univ : List S) (s : Snap S N) (ws : Writes S N) : List S :=
  written ws ++ dependents univ s (written ws)

/-- Phase 1: every impacted caller calls its definition by its current name in the overlay. -/
def validate [DecidableEq S] [DecidableEq N] (univ : List S) (s : Snap S N) (ws : Writes S N) : Bool :=
  (impacted univ s ws).all (callerOkB s)

theorem validate_at [DecidableEq S] [DecidableEq N] {univ : List S} {s : Snap S N}
    {ws : Writes S N} {x : S} (h : validate univ s ws = true) (hx : x ∈ impacted univ s ws) :
    CallerOk s x :=
  callerOk_of_B ((List.all_eq_true.mp h) x hx)

theorem mem_impacted_of_written [DecidableEq S] {univ : List S} {s : Snap S N}
    {ws : Writes S N} {x : S} (h : x ∈ written ws) : x ∈ impacted univ s ws :=
  List.mem_append_left _ h

theorem mem_impacted_of_dep [DecidableEq S] {univ : List S} {s : Snap S N} {ws : Writes S N}
    {c d : S} (hu : c ∈ univ) (hl : (s c).live = true) (hd : (s c).callee = some d)
    (hw : d ∈ written ws) : c ∈ impacted univ s ws := by
  apply List.mem_append_right
  simp [dependents, List.mem_filter, hu, hl, hd, hw]

/-- HEAD: symbol records plus their commit-stamped versions. -/
structure Head (S N : Type) where
  syms : Snap S N
  ver : S → Nat

def VerCoherent (main base : Head S N) : Prop :=
  ∀ x, main.ver x = base.ver x → main.syms x = base.syms x

def NoConflict (main base : Head S N) (ws : Writes S N) : Prop :=
  ∀ x ∈ written ws, main.ver x = base.ver x

/-- (out) A written live caller's (unwritten) definition is unchanged on HEAD since the base. -/
def OutGuard [DecidableEq S] (main base : Head S N) (ws : Writes S N) : Prop :=
  ∀ c r d, lookup ws c = some r → r.live = true → r.callee = some d → d ∉ written ws →
    main.ver d = base.ver d

/-- (in) Every HEAD caller of a written definition is unchanged on HEAD since the base
    (including a caller created on HEAD after the base). -/
def InGuard (main base : Head S N) (ws : Writes S N) : Prop :=
  ∀ d ∈ written ws, ∀ c, c ∉ written ws → (main.syms c).callee = some d → main.ver c = base.ver c

def Phase2Guards [DecidableEq S] (main base : Head S N) (ws : Writes S N) : Prop :=
  NoConflict main base ws ∧ OutGuard main base ws ∧ InGuard main base ws

def commitHead [DecidableEq S] (main : Head S N) (ws : Writes S N) (stamp : Nat) : Head S N where
  syms := overlay main.syms ws
  ver x := if x ∈ written ws then stamp else main.ver x

/-- Preservation core: Phase 1 on the base + Phase 2 guards against HEAD. -/
theorem phase2_preserves_callers [DecidableEq S] [DecidableEq N]
    (univ : List S) (main base : Head S N) (ws : Writes S N) (stamp : Nat)
    (hCoh : AllCallersMatchDisplayName main.syms)
    (hUniv : ∀ x, (overlay base.syms ws x).live = true → x ∈ univ)
    (hValid : validate univ (overlay base.syms ws) ws = true)
    (hVer : VerCoherent main base) (hG : Phase2Guards main base ws) :
    AllCallersMatchDisplayName (commitHead main ws stamp).syms := by
  show ∀ c, CallerOk (overlay main.syms ws) c
  intro c hlive d hd
  by_cases hcw : c ∈ written ws
  · obtain ⟨r, hr⟩ := lookup_some_of_mem hcw
    have hv := validate_at hValid (mem_impacted_of_written (univ := univ) hcw)
    have hC : overlay main.syms ws c = overlay base.syms ws c := by
      rw [overlay_some _ hr, overlay_some _ hr]
    rw [hC] at hlive hd ⊢
    have hD : overlay main.syms ws d = overlay base.syms ws d := by
      by_cases hdw : d ∈ written ws
      · obtain ⟨rd, hrd⟩ := lookup_some_of_mem hdw
        rw [overlay_some _ hrd, overlay_some _ hrd]
      · have hrl : r.live = true := by rw [overlay_some _ hr] at hlive; exact hlive
        have hrc : r.callee = some d := by rw [overlay_some _ hr] at hd; exact hd
        rw [overlay_none _ hdw, overlay_none _ hdw, hVer _ (hG.2.1 c r d hr hrl hrc hdw)]
    rw [hD]
    exact hv hlive d hd
  · have hMc : overlay main.syms ws c = main.syms c := overlay_none _ hcw
    by_cases hdw : d ∈ written ws
    · have hcd : (main.syms c).callee = some d := by rw [← hMc]; exact hd
      have hg := hG.2.2 d hdw c hcw hcd
      have hAc : overlay base.syms ws c = main.syms c := by
        rw [overlay_none _ hcw, hVer c hg]
      have hAlive : (overlay base.syms ws c).live = true := by rw [hAc, ← hMc]; exact hlive
      have hAd : (overlay base.syms ws c).callee = some d := by rw [hAc]; exact hcd
      have hmem := mem_impacted_of_dep (hUniv c hAlive) hAlive hAd hdw
      have hok := validate_at hValid hmem hAlive d hAd
      obtain ⟨rd, hrd⟩ := lookup_some_of_mem hdw
      have hD : overlay main.syms ws d = overlay base.syms ws d := by
        rw [overlay_some _ hrd, overlay_some _ hrd]
      rw [hD, hMc, ← hAc]
      exact hok
    · have hD : overlay main.syms ws d = main.syms d := overlay_none _ hdw
      rw [hMc] at hlive hd ⊢
      rw [hD]
      exact hCoh c hlive d hd

/-- One accepted commit: Phase 1 on the tx's base, Phase 2 guards against HEAD. -/
inductive Accepted [DecidableEq S] [DecidableEq N] : Head S N → Head S N → Prop where
  | commit (main base : Head S N) (ws : Writes S N) (univ : List S) (stamp : Nat) :
      (∀ x, (overlay base.syms ws x).live = true → x ∈ univ) →
      validate univ (overlay base.syms ws) ws = true →
      VerCoherent main base →
      Phase2Guards main base ws →
      Accepted main (commitHead main ws stamp)

/-- Reflexive-transitive closure. -/
inductive Steps {α : Type} (R : α → α → Prop) : α → α → Prop where
  | refl (a : α) : Steps R a a
  | tail {a b c : α} : Steps R a b → R b c → Steps R a c

/-- Caller coherence along ANY sequence of accepted commits (renames included). -/
theorem commit_sequence_preserves_callers [DecidableEq S] [DecidableEq N] {h0 h : Head S N}
    (h0Coh : AllCallersMatchDisplayName h0.syms) (hSteps : Steps Accepted h0 h) :
    AllCallersMatchDisplayName h.syms := by
  induction hSteps with
  | refl => exact h0Coh
  | tail _ hStep ih =>
      cases hStep with
      | commit base ws univ stamp hUniv hValid hVer hG =>
          exact phase2_preserves_callers univ _ base ws stamp ih hUniv hValid hVer hG

/-- The atomic rename writes: `d` with its new `display_name`, then every live caller of `d` in
    the HEAD symbol table `univ` with its call rewritten to the new name. -/
def renameWrites [DecidableEq S] (univ : List S) (s : Snap S N) (d : S) (nw : N) : Writes S N :=
  (d, { s d with name := nw }) ::
    ((univ.filter (fun c => (s c).live && decide ((s c).callee = some d) && decide (c ≠ d))).map
      (fun c => (c, { s c with refName := nw })))

theorem lookup_rename [DecidableEq S] (univ : List S) (s : Snap S N) (d : S) (nw : N) (x : S) :
    lookup (renameWrites univ s d nw) x =
      if x = d then some { s d with name := nw }
      else if x ∈ univ ∧ (s x).live = true ∧ (s x).callee = some d then some { s x with refName := nw }
      else none := by
  unfold renameWrites
  simp only [lookup]
  by_cases hxd : x = d
  · subst hxd; simp
  · have hdx : ¬ d = x := fun e => hxd e.symm
    simp only [hdx, ↓reduceIte, hxd]
    suffices h : ∀ l : List S, lookup ((l.filter (fun c => (s c).live && decide ((s c).callee = some d)
        && decide (c ≠ d))).map (fun c => (c, { s c with refName := nw }))) x =
        if x ∈ l ∧ (s x).live = true ∧ (s x).callee = some d then some { s x with refName := nw } else none from h univ
    intro l
    induction l with
    | nil => simp [lookup]
    | cons y l ih =>
        by_cases hp : ((s y).live && decide ((s y).callee = some d) && decide (y ≠ d)) = true
        · simp only [List.filter_cons, hp, ↓reduceIte, List.map_cons, lookup]
          by_cases hyx : y = x
          · subst hyx
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hp
            simp [hp.1.1, hp.1.2]
          · rw [ite_eq_right hyx, ih]
            have hxy : x ≠ y := fun e => hyx e.symm
            simp [hxy]
        · simp only [List.filter_cons, hp, Bool.false_eq_true, ↓reduceIte]
          rw [ih]
          by_cases hyx : y = x
          · subst hyx
            simp only [Bool.and_eq_true, decide_eq_true_eq, not_and] at hp
            have : ¬ ((s y).live = true ∧ (s y).callee = some d) := fun ⟨h1, h2⟩ => hp ⟨h1, h2⟩ hxd
            simp [this]
          · have hxy : x ≠ y := fun e => hyx e.symm
            simp [hxy]

/-- **Theorem 2 (Atomic Rename Preserves Caller Coherence):**
    (a) Phase 1 caller validation on the tx's base + the Phase 2 guards preserve
        `AllCallersMatchDisplayName` (for every tx);
    (b) the atomic rename of a live, non-self-calling definition `d` (definition + every live
        caller in the HEAD symbol table) passes Phase 1 and lands with every caller coherent;
    (c) a concurrent tx (based on `base`) that adds a live caller of `d` using the OLD name, after
        the rename landed on HEAD (`d`'s version changed), is rejected at Phase 2 — and committed
        without the guard it would leave that caller mismatched. -/
theorem atomic_rename_preserves_caller_coherence [DecidableEq S] [DecidableEq N] :
    (∀ (univ : List S) (main base : Head S N) (ws : Writes S N) (stamp : Nat),
      AllCallersMatchDisplayName main.syms →
      (∀ x, (overlay base.syms ws x).live = true → x ∈ univ) →
      validate univ (overlay base.syms ws) ws = true →
      VerCoherent main base → Phase2Guards main base ws →
      AllCallersMatchDisplayName (commitHead main ws stamp).syms) ∧
    (∀ (univ : List S) (main : Head S N) (d : S) (nw : N) (stamp : Nat),
      AllCallersMatchDisplayName main.syms →
      (∀ x, (main.syms x).live = true → x ∈ univ) →
      (main.syms d).live = true → (main.syms d).callee ≠ some d →
      validate univ (overlay main.syms (renameWrites univ main.syms d nw))
        (renameWrites univ main.syms d nw) = true ∧
      AllCallersMatchDisplayName (commitHead main (renameWrites univ main.syms d nw) stamp).syms ∧
      ((commitHead main (renameWrites univ main.syms d nw) stamp).syms d).name = nw) ∧
    (∀ (main base : Head S N) (wsB : Writes S N) (c d : S) (r : SymRec S N) (stamp : Nat),
      lookup wsB c = some r → r.live = true → r.callee = some d → d ∉ written wsB →
      main.ver d ≠ base.ver d → r.refName = (base.syms d).name →
      (main.syms d).name ≠ (base.syms d).name →
      ¬ Phase2Guards main base wsB ∧
      ¬ AllCallersMatchDisplayName (commitHead main wsB stamp).syms) := by
  refine ⟨fun univ main base ws stamp hC hU hV hVer hG =>
    phase2_preserves_callers univ main base ws stamp hC hU hV hVer hG, ?_, ?_⟩
  · intro univ main d nw stamp hCoh hUniv hdl hself
    -- the overlay after the rename is coherent
    have hOv : ∀ x, overlay main.syms (renameWrites univ main.syms d nw) x =
        if x = d then { main.syms d with name := nw }
        else if x ∈ univ ∧ (main.syms x).live = true ∧ (main.syms x).callee = some d then
          { main.syms x with refName := nw }
        else main.syms x := by
      intro x
      unfold overlay
      rw [lookup_rename]
      by_cases h1 : x = d
      · simp [h1]
      · by_cases h2 : x ∈ univ ∧ (main.syms x).live = true ∧ (main.syms x).callee = some d
        · simp only [h1, h2, ↓reduceIte, Option.getD_some, and_self]
        · simp only [h1, h2, ↓reduceIte, Option.getD_none]
    have hName : ∀ x, (overlay main.syms (renameWrites univ main.syms d nw) x).name =
        if x = d then nw else (main.syms x).name := by
      intro x; rw [hOv x]
      by_cases h1 : x = d
      · simp [h1]
      · simp only [h1, ↓reduceIte]; split <;> rfl
    have hLive : ∀ x, (overlay main.syms (renameWrites univ main.syms d nw) x).live = (main.syms x).live := by
      intro x; rw [hOv x]; split
      · next h => subst h; rfl
      · split <;> rfl
    have hCallee : ∀ x, (overlay main.syms (renameWrites univ main.syms d nw) x).callee = (main.syms x).callee := by
      intro x; rw [hOv x]; split
      · next h => subst h; rfl
      · split <;> rfl
    have hCohOv : AllCallersMatchDisplayName (overlay main.syms (renameWrites univ main.syms d nw)) := by
      intro c hl e he
      rw [hLive] at hl
      rw [hCallee] at he
      obtain ⟨hel, href⟩ := hCoh c hl e he
      refine ⟨by rw [hLive]; exact hel, ?_⟩
      rw [hName e]
      by_cases hed : e = d
      · subst hed
        have hcd : c ≠ e := fun h => hself (h ▸ he)
        rw [hOv c, ite_eq_right hcd, ite_eq_left ⟨hUniv c hl, hl, he⟩]
        simp
      · rw [ite_eq_right hed, hOv c]
        by_cases hcd : c = d
        · subst hcd; simp; exact href
        · rw [ite_eq_right hcd]
          have : ¬ (c ∈ univ ∧ (main.syms c).live = true ∧ (main.syms c).callee = some d) :=
            fun ⟨_, _, h⟩ => hed (Option.some.inj (he.symm.trans h))
          rw [ite_eq_right this]
          exact href
    refine ⟨?_, hCohOv, ?_⟩
    · unfold validate
      exact List.all_eq_true.mpr (fun x _ => callerOkB_of (hCohOv x))
    · show (overlay main.syms (renameWrites univ main.syms d nw) d).name = nw
      rw [hName]; simp
  · intro main base wsB c d r stamp hr hrl hrc hdw hchg hold hnew
    refine ⟨fun hG => hchg (hG.2.1 c r d hr hrl hrc hdw), ?_⟩
    intro hCoh
    have hc : (commitHead main wsB stamp).syms c = r := overlay_some _ hr
    have hd : (commitHead main wsB stamp).syms d = main.syms d := overlay_none _ hdw
    have := (hCoh c (by rw [hc]; exact hrl) d (by rw [hc]; exact hrc)).2
    rw [hc, hd, hold] at this
    exact hnew this.symm

end Rename

/-! ## 3. Counter-witness: metadata-only rename -/

section RenameWitness

inductive DSym where
  | d
  | k
  deriving DecidableEq

inductive DName where
  | getUser
  | fetchUser
  deriving DecidableEq

def rmain : Head DSym DName where
  syms
    | .d => { live := true, name := .getUser, callee := none, refName := .getUser }
    | .k => { live := true, name := .getUser, callee := some .d, refName := .getUser }
  ver _ := 0

/-- `rename_symbol` as "metadata only": the definition's record alone. -/
def metaWrites : Writes DSym DName := [(.d, { rmain.syms .d with name := .fetchUser })]

/-- The metadata-only validator: no dependents (`impacted = written`). -/
def validateMeta (s : Snap DSym DName) (ws : Writes DSym DName) : Bool := (written ws).all (callerOkB s)

/-- **Theorem 3 (Metadata-Only Rename Breaks Callers):** the metadata-only rename passes the
    metadata-only validator and every Phase 2 guard, yet the landed HEAD has a live caller using
    the old name; the real validator (with dependents) rejects it. -/
theorem counter_witness_metadata_rename_breaks_callers :
    AllCallersMatchDisplayName rmain.syms ∧
    validateMeta (overlay rmain.syms metaWrites) metaWrites = true ∧
    Phase2Guards rmain rmain metaWrites ∧
    ¬ AllCallersMatchDisplayName (commitHead rmain metaWrites 1).syms ∧
    validate [.d, .k] (overlay rmain.syms metaWrites) metaWrites = false := by
  refine ⟨?_, by decide, ⟨fun _ _ => rfl, fun _ _ _ _ _ _ _ => rfl, fun _ _ _ _ _ => rfl⟩, ?_, by decide⟩
  · intro c; cases c <;> (apply callerOk_of_B; decide)
  · intro h
    have := (h .k rfl .d rfl).2
    revert this
    decide

end RenameWitness

/-! ## 4. Sparse overlay `run_tests` -/

section Sparse

variable {P V : Type}

/-- The inode table: inode contents and the next fresh inode number. -/
structure Disk (V : Type) where
  data : Nat → Option V
  next : Nat

/-- A directory: path → inode. `repo_root` is one; the sandbox is another. A symlinked untouched
    directory and a hardlinked untouched file are both entries that SHARE `repo_root`'s inode. -/
abbrev Dir (P : Type) := P → Option Nat

def readP (dk : Disk V) (dir : Dir P) (p : P) : Option V :=
  match dir p with
  | none => none
  | some i => dk.data i

/-- Unlink `p` from the sandbox and write `v` into a FRESH inode. -/
def freshWrite [DecidableEq P] (dk : Disk V) (sb : Dir P) (p : P) (v : V) : Disk V × Dir P :=
  ({ data := upd dk.data dk.next (some v), next := dk.next + 1 }, upd sb p (some dk.next))

/-- Materialize one path. `sparse = true`: an untouched path (same contents as `repo_root`) is
    linked to `repo_root`'s inode; otherwise (and always when `sparse = false`, i.e. the full
    materialization) a deleted path is omitted and a changed / created one gets a fresh inode. -/
def matStep [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P) (view : P → Option V)
    (st : Disk V × Dir P) (p : P) : Disk V × Dir P :=
  if sparse && decide (view p = readP st.1 repo p) then (st.1, upd st.2 p (repo p))
  else match view p with
    | none => (st.1, upd st.2 p none)
    | some v => freshWrite st.1 st.2 p v

def materialize [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P)
    (view : P → Option V) (paths : List P) (dk : Disk V) : Disk V × Dir P :=
  paths.foldl (matStep sparse repo view) (dk, fun _ => none)

/-- The fold invariant: repo inodes and inodes below `dk0.next` untouched, every sandbox entry
    allocated, every processed path reads its projection. -/
def MatInv (repo : Dir P) (view : P → Option V) (dk0 : Disk V) (done : P → Prop)
    (st : Disk V × Dir P) : Prop :=
  dk0.next ≤ st.1.next ∧ (∀ i, i < dk0.next → st.1.data i = dk0.data i) ∧
  (∀ p i, st.2 p = some i → i < st.1.next) ∧ (∀ p, done p → readP st.1 st.2 p = view p) ∧
  (∀ p i, repo p = some i → i < dk0.next)

theorem readP_repo_eq {repo : Dir P} {dk0 dk : Disk V}
    (hlt : ∀ p i, repo p = some i → i < dk0.next) (hdat : ∀ i, i < dk0.next → dk.data i = dk0.data i)
    (p : P) : readP dk repo p = readP dk0 repo p := by
  unfold readP
  cases h : repo p with
  | none => rfl
  | some i => exact hdat i (hlt p i h)

theorem matStep_link [DecidableEq P] [DecidableEq V] {sparse : Bool} {repo : Dir P}
    {view : P → Option V} {dk : Disk V} {sb : Dir P} {q : P}
    (h : (sparse && decide (view q = readP dk repo q)) = true) :
    matStep sparse repo view (dk, sb) q = (dk, upd sb q (repo q)) := by
  unfold matStep; rw [ite_eq_left h]

theorem matStep_omit [DecidableEq P] [DecidableEq V] {sparse : Bool} {repo : Dir P}
    {view : P → Option V} {dk : Disk V} {sb : Dir P} {q : P}
    (h : ¬ (sparse && decide (view q = readP dk repo q)) = true) (hv : view q = none) :
    matStep sparse repo view (dk, sb) q = (dk, upd sb q none) := by
  unfold matStep; rw [ite_eq_right h, hv]

theorem matStep_fresh [DecidableEq P] [DecidableEq V] {sparse : Bool} {repo : Dir P}
    {view : P → Option V} {dk : Disk V} {sb : Dir P} {q : P} {v : V}
    (h : ¬ (sparse && decide (view q = readP dk repo q)) = true) (hv : view q = some v) :
    matStep sparse repo view (dk, sb) q = freshWrite dk sb q v := by
  unfold matStep; rw [ite_eq_right h, hv]

theorem matStep_inv [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P)
    (view : P → Option V) (dk0 : Disk V) (done : P → Prop) (st : Disk V × Dir P) (q : P)
    (hI : MatInv repo view dk0 done st) :
    MatInv repo view dk0 (fun p => done p ∨ p = q) (matStep sparse repo view st q) := by
  obtain ⟨dk, sb⟩ := st
  obtain ⟨hnext, hdat, hsb, hdone, hrepo⟩ := hI
  dsimp only at hnext hdat hsb hdone
  by_cases hc : (sparse && decide (view q = readP dk repo q)) = true
  · rw [matStep_link hc]
    have hcv : view q = readP dk repo q := by
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hc; exact hc.2
    refine ⟨hnext, hdat, ?_, ?_, hrepo⟩
    · intro p i h
      dsimp only at h ⊢
      by_cases hpq : p = q
      · subst hpq; rw [upd_same] at h; exact Nat.lt_of_lt_of_le (hrepo p i h) hnext
      · rw [upd_other _ _ hpq] at h; exact hsb p i h
    · intro p hp
      dsimp only
      by_cases hpq : p = q
      · subst hpq
        unfold readP; rw [upd_same, hcv]; rfl
      · rcases hp with hp | hp
        · have h0 := hdone p hp
          unfold readP at h0 ⊢; rw [upd_other _ _ hpq]; exact h0
        · exact absurd hp hpq
  · cases hv : view q with
    | none =>
        rw [matStep_omit hc hv]
        refine ⟨hnext, hdat, ?_, ?_, hrepo⟩
        · intro p i h
          dsimp only at h ⊢
          by_cases hpq : p = q
          · subst hpq; rw [upd_same] at h; cases h
          · rw [upd_other _ _ hpq] at h; exact hsb p i h
        · intro p hp
          dsimp only
          by_cases hpq : p = q
          · subst hpq
            unfold readP; rw [upd_same, hv]
          · rcases hp with hp | hp
            · have h0 := hdone p hp
              unfold readP at h0 ⊢; rw [upd_other _ _ hpq]; exact h0
            · exact absurd hp hpq
    | some v =>
        rw [matStep_fresh hc hv]
        unfold freshWrite
        refine ⟨Nat.le_succ_of_le hnext, ?_, ?_, ?_, hrepo⟩
        · intro i hi
          dsimp only
          rw [upd_other _ _ (by omega)]; exact hdat i hi
        · intro p i h
          dsimp only at h ⊢
          by_cases hpq : p = q
          · subst hpq
            rw [upd_same] at h; cases h; omega
          · rw [upd_other _ _ hpq] at h; have := hsb p i h; omega
        · intro p hp
          dsimp only
          by_cases hpq : p = q
          · subst hpq
            unfold readP; rw [upd_same, hv]; simp [upd]
          · rcases hp with hp | hp
            · have h0 := hdone p hp
              unfold readP at h0 ⊢
              rw [upd_other _ _ hpq]
              cases hsp : sb p with
              | none => rw [hsp] at h0; exact h0
              | some i =>
                  rw [hsp] at h0
                  have hi := hsb p i hsp
                  dsimp only
                  rw [upd_other _ _ (by omega)]; exact h0
            · exact absurd hp hpq

theorem materialize_inv [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P)
    (view : P → Option V) (dk0 : Disk V) :
    ∀ (paths : List P) (done : P → Prop) (st : Disk V × Dir P), MatInv repo view dk0 done st →
      MatInv repo view dk0 (fun p => done p ∨ p ∈ paths) (paths.foldl (matStep sparse repo view) st) := by
  intro paths
  induction paths with
  | nil =>
      intro done st h
      simpa using h
  | cons q rest ih =>
      intro done st h
      have h1 := matStep_inv sparse repo view dk0 done st q h
      have h2 := ih _ _ h1
      simp only [List.foldl_cons]
      refine ⟨h2.1, h2.2.1, h2.2.2.1, ?_, h2.2.2.2.2⟩
      intro p hp
      apply h2.2.2.2.1
      rcases hp with hp | hp
      · exact Or.inl (Or.inl hp)
      · rcases List.mem_cons.mp hp with e | hp
        · exact Or.inl (Or.inr e)
        · exact Or.inr hp

theorem matStep_entry_other [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P)
    (view : P → Option V) (st : Disk V × Dir P) {p q : P} (hpq : p ≠ q) :
    (matStep sparse repo view st q).2 p = st.2 p := by
  obtain ⟨dk, sb⟩ := st
  by_cases hc : (sparse && decide (view q = readP dk repo q)) = true
  · rw [matStep_link hc]; exact upd_other _ _ hpq
  · cases hv : view q with
    | none => rw [matStep_omit hc hv]; exact upd_other _ _ hpq
    | some v => rw [matStep_fresh hc hv]; exact upd_other _ _ hpq

theorem fold_entry_unlisted [DecidableEq P] [DecidableEq V] (sparse : Bool) (repo : Dir P)
    (view : P → Option V) {p : P} :
    ∀ (paths : List P) (st : Disk V × Dir P), p ∉ paths →
      (paths.foldl (matStep sparse repo view) st).2 p = st.2 p := by
  intro paths
  induction paths with
  | nil => intro st _; rfl
  | cons q rest ih =>
      intro st hp
      have hpq : p ≠ q := fun e => hp (e ▸ List.mem_cons_self ..)
      simp only [List.foldl_cons]
      rw [ih _ (fun h => hp (List.mem_cons_of_mem _ h))]
      exact matStep_entry_other sparse repo view st hpq

/-- **Theorem 4 (Sparse Overlay Preserves `repo_root` and Matches Full Materialization):** for
    every `repo_root` directory whose inodes are allocated (`< dk.next`), every projection `view`
    of the tx and every path list, the sparse materialization (links for untouched dirs / files,
    unlink + fresh inode for changed / created files, omission for deleted ones):
    (a) leaves every inode of the original table — hence every `repo_root` read — unchanged
        (`repo_disk' = repo_disk`);
    (b) reads exactly `view p` on every listed path, and on EVERY path exactly what the full
        (copy-everything) materialization reads (an unlisted path is absent from both); the full
        materialization also leaves `repo_root` unchanged. -/
theorem sparse_overlay_preserves_repo_and_matches_full [DecidableEq P] [DecidableEq V]
    (repo : Dir P) (view : P → Option V) (paths : List P) (dk : Disk V)
    (hRepo : ∀ p i, repo p = some i → i < dk.next) :
    (∀ i, i < dk.next → (materialize true repo view paths dk).1.data i = dk.data i) ∧
    (∀ p, readP (materialize true repo view paths dk).1 repo p = readP dk repo p) ∧
    (∀ p ∈ paths, readP (materialize true repo view paths dk).1 (materialize true repo view paths dk).2 p = view p) ∧
    (∀ p, readP (materialize true repo view paths dk).1 (materialize true repo view paths dk).2 p =
      readP (materialize false repo view paths dk).1 (materialize false repo view paths dk).2 p) ∧
    (∀ p, readP (materialize false repo view paths dk).1 repo p = readP dk repo p) := by
  have h0 : ∀ _sparse : Bool, MatInv repo view dk (fun _ => False) (dk, fun _ => none) := by
    intro _
    refine ⟨Nat.le_refl _, fun _ _ => rfl, ?_, ?_, hRepo⟩
    · intro _ _ h; cases h
    · intro _ h; exact h.elim
  have hS := materialize_inv true repo view dk paths _ _ (h0 true)
  have hF := materialize_inv false repo view dk paths _ _ (h0 false)
  unfold materialize
  refine ⟨hS.2.1, readP_repo_eq hRepo hS.2.1, fun p hp => hS.2.2.2.1 p (Or.inr hp), ?_,
    readP_repo_eq hRepo hF.2.1⟩
  intro p
  by_cases hp : p ∈ paths
  · rw [hS.2.2.2.1 p (Or.inr hp), hF.2.2.2.1 p (Or.inr hp)]
  · unfold readP
    rw [fold_entry_unlisted true repo view paths _ hp, fold_entry_unlisted false repo view paths _ hp]

end Sparse

/-! ## 5. Counter-witness: writing through the hardlink -/

section InPlace

variable {P V : Type}

/-- The buggy step: link every repo file, then open a changed one for writing THROUGH the link
    (truncate + write the shared inode) instead of unlinking it first. -/
def inPlaceStep [DecidableEq P] (repo : Dir P) (view : P → Option V) (st : Disk V × Dir P) (p : P) :
    Disk V × Dir P :=
  match repo p, view p with
  | some i, some v => ({ st.1 with data := upd st.1.data i (some v) }, upd st.2 p (some i))
  | some _, none => (st.1, upd st.2 p none)
  | none, some v => freshWrite st.1 st.2 p v
  | none, none => st

def wrepo : Dir Unit := fun _ => some 0
def wdisk : Disk Nat := { data := fun i => if i = 0 then some 1 else none, next := 1 }
def wview : Unit → Option Nat := fun _ => some 2

/-- **Theorem 5 (In-Place Write Through a Hardlink Corrupts `repo_root`):** `repo_root/f` holds
    `1` in inode 0; the tx changes `f` to `2`. Writing through the hardlink makes `repo_root/f`
    read `2`; the real sparse materialization leaves it `1` and the sandbox reads `2`. -/
theorem counter_witness_inplace_write_corrupts_repo :
    readP wdisk wrepo () = some 1 ∧
    readP (inPlaceStep wrepo wview (wdisk, fun _ => none) ()).1 wrepo () = some 2 ∧
    readP (materialize true wrepo wview [()] wdisk).1 wrepo () = some 1 ∧
    readP (materialize true wrepo wview [()] wdisk).1 (materialize true wrepo wview [()] wdisk).2 () = some 2 := by
  refine ⟨rfl, rfl, rfl, rfl⟩

end InPlace

/-! ## 6. Incremental O(k) search index (`head_search_fts`) -/

section Fts

variable {S Doc T : Type}

/-- Live HEAD search documents (`none` = absent / deleted). A document carries the symbol's
    camelCase-split name tokens, path tokens and doc tokens. -/
abbrev DocHead (S Doc : Type) := S → Option Doc

/-- The FTS5 rows `(symbol_id, document)` of `head_search_fts` — one row per symbol, as a row SET
    (a missed `DELETE` leaves a stale row even if the id is re-inserted). -/
abbrev FtsRows (S Doc : Type) := S → Doc → Prop

inductive FtsOp (S Doc : Type) where
  | del : S → FtsOp S Doc
  | ins : S → Doc → FtsOp S Doc

def FtsOp.id : FtsOp S Doc → S
  | .del x => x
  | .ins x _ => x

def applyOp [DecidableEq S] (idx : FtsRows S Doc) : FtsOp S Doc → FtsRows S Doc
  | .del x => fun y d => y ≠ x ∧ idx y d
  | .ins x d => fun y d' => (y = x ∧ d' = d) ∨ idx y d'

def applyOps [DecidableEq S] (idx : FtsRows S Doc) (ops : List (FtsOp S Doc)) : FtsRows S Doc :=
  ops.foldl applyOp idx

/-- A delta commit's writes `(symbol_id, new document or none = delete)`, in order. A rename
    writes the new name's tokens, a move the new path's, a create a fresh document. -/
abbrev DocWrites (S Doc : Type) := List (S × Option Doc)

def applyDelta [DecidableEq S] (head : DocHead S Doc) (ws : DocWrites S Doc) : DocHead S Doc :=
  ws.foldl (fun h w => upd h w.1 w.2) head

def writeOps (x : S) : Option Doc → List (FtsOp S Doc)
  | some d => [.del x, .ins x d]
  | none => [.del x]

def deltaOps : DocWrites S Doc → List (FtsOp S Doc)
  | [] => []
  | (x, od) :: rest => writeOps x od ++ deltaOps rest

def Coherent (idx : FtsRows S Doc) (head : DocHead S Doc) : Prop := ∀ x d, idx x d ↔ head x = some d

/-- `search_fts(q)`: symbols whose indexed row contains token `q`. -/
def QueryFts (hasTok : Doc → T → Bool) (idx : FtsRows S Doc) (q : T) (x : S) : Prop :=
  ∃ d, idx x d ∧ hasTok d q = true

/-- The full scan over live `main` symbols. -/
def QueryScan (hasTok : Doc → T → Bool) (head : DocHead S Doc) (q : T) (x : S) : Prop :=
  ∃ d, head x = some d ∧ hasTok d q = true

theorem applyOps_append [DecidableEq S] (idx : FtsRows S Doc) (l1 l2 : List (FtsOp S Doc)) :
    applyOps idx (l1 ++ l2) = applyOps (applyOps idx l1) l2 := by
  simp [applyOps, List.foldl_append]

theorem coherent_writeOps [DecidableEq S] {idx : FtsRows S Doc} {head : DocHead S Doc}
    (hC : Coherent idx head) (x : S) (od : Option Doc) :
    Coherent (applyOps idx (writeOps x od)) (upd head x od) := by
  intro y d
  cases od with
  | none =>
      simp only [writeOps, applyOps, List.foldl, applyOp, upd]
      by_cases hy : y = x
      · simp [hy]
      · simp [hy, hC y d]
  | some d0 =>
      simp only [writeOps, applyOps, List.foldl, applyOp, upd]
      by_cases hy : y = x
      · simp [hy, eq_comm]
      · simp [hy, hC y d]

theorem writeOps_length (x : S) (od : Option Doc) : (writeOps x od).length ≤ 2 := by
  cases od <;> simp [writeOps]

theorem applyOp_other [DecidableEq S] (idx : FtsRows S Doc) (op : FtsOp S Doc) (y : S)
    (hy : y ≠ op.id) (d : Doc) : applyOp idx op y d ↔ idx y d := by
  cases op with
  | del x => simp [applyOp, FtsOp.id] at hy ⊢; exact fun _ => hy
  | ins x d0 => simp [applyOp, FtsOp.id] at hy ⊢; simp [hy]

theorem applyOps_other [DecidableEq S] (idx : FtsRows S Doc) (ops : List (FtsOp S Doc)) (y : S)
    (hy : ∀ op ∈ ops, y ≠ op.id) (d : Doc) : applyOps idx ops y d ↔ idx y d := by
  induction ops generalizing idx with
  | nil => exact Iff.rfl
  | cons op rest ih =>
      show applyOps (applyOp idx op) rest y d ↔ idx y d
      rw [ih (applyOp idx op) (fun o ho => hy o (List.mem_cons_of_mem _ ho))]
      exact applyOp_other idx op y (hy op (List.mem_cons_self ..)) d

theorem deltaOps_length (ws : DocWrites S Doc) : (deltaOps ws).length ≤ 2 * ws.length := by
  induction ws with
  | nil => simp [deltaOps]
  | cons w rest ih =>
      obtain ⟨x, od⟩ := w
      simp only [deltaOps, List.length_append, List.length_cons]
      have := writeOps_length x od
      omega

theorem deltaOps_ids (ws : DocWrites S Doc) : ∀ op ∈ deltaOps ws, op.id ∈ ws.map Prod.fst := by
  induction ws with
  | nil => intro op h; cases h
  | cons w rest ih =>
      obtain ⟨x, od⟩ := w
      intro op h
      simp only [deltaOps, List.mem_append] at h
      simp only [List.map_cons, List.mem_cons]
      rcases h with h | h
      · left
        cases od <;> simp [writeOps] at h <;> rcases h with rfl | rfl <;> rfl
      · exact Or.inr (ih op h)

/-- **Theorem 6 (O(k) Search-Index Delta Preserves Exact Queries):** applying the delta ops of
    `ws` (renames, moves, creates, deletes) to a `head_search_fts` coherent with `head` yields an
    index coherent with `apply_delta(head, ws)`, so `query_fts(q) = query_scan(head', q)` for EVERY
    token query `q` (zero missed hits, zero ghost hits); the delta issues at most
    `2 * ws.length` FTS mutations, all on written ids, and leaves every other row as it was —
    independent of the number of indexed symbols `N`. -/
theorem search_fts_delta_preserves_exact_query [DecidableEq S] (hasTok : Doc → T → Bool)
    (idx : FtsRows S Doc) (head : DocHead S Doc) (ws : DocWrites S Doc)
    (hC : Coherent idx head) :
    Coherent (applyOps idx (deltaOps ws)) (applyDelta head ws) ∧
    (∀ q x, QueryFts hasTok (applyOps idx (deltaOps ws)) q x ↔ QueryScan hasTok (applyDelta head ws) q x) ∧
    (deltaOps ws).length ≤ 2 * ws.length ∧
    (∀ op ∈ deltaOps ws, op.id ∈ ws.map Prod.fst) ∧
    (∀ y, y ∉ ws.map Prod.fst → ∀ d, applyOps idx (deltaOps ws) y d ↔ idx y d) := by
  have hCoh : Coherent (applyOps idx (deltaOps ws)) (applyDelta head ws) := by
    induction ws generalizing idx head with
    | nil => exact hC
    | cons w rest ih =>
        obtain ⟨x, od⟩ := w
        show Coherent (applyOps idx (writeOps x od ++ deltaOps rest)) (applyDelta (upd head x od) rest)
        rw [applyOps_append]
        exact ih _ _ (coherent_writeOps hC x od)
  refine ⟨hCoh, ?_, ?_, deltaOps_ids ws, ?_⟩
  · intro q x
    constructor
    · intro ⟨d, hd, hm⟩; exact ⟨d, (hCoh x d).mp hd, hm⟩
    · intro ⟨d, hd, hm⟩; exact ⟨d, (hCoh x d).mpr hd, hm⟩
  · exact deltaOps_length ws
  · intro y hy d
    apply applyOps_other
    intro op hop he
    exact hy (he ▸ deltaOps_ids ws op hop)

end Fts

/-! ## 7. Grouped surgical export -/

section Surgical

variable {S C M K : Type}

/-- The export-relevant view of a snapshot: the symbol table (in table order), each symbol's
    liveness / container / member key (`(symbol_id, order_rank, body)`), and each container's
    metadata (path, imports, dep order). -/
structure ExportSnap (S C M K : Type) where
  syms : List S
  live : S → Bool
  ctr : S → C
  key : S → K
  cmeta : C → M

/-- Naive `live_members(snap, c)`: scan the whole symbol table for container `c` (O(S) per
    container, O(C × S) overall). -/
def membersNaive [DecidableEq C] (e : ExportSnap S C M K) (c : C) : List S :=
  e.syms.filter (fun x => e.live x && decide (e.ctr x = c))

/-- Group live members by container in ONE pass over the symbol table. -/
def groupMembers [DecidableEq C] (live : S → Bool) (ctr : S → C) : List S → C → List S
  | [] => fun _ => []
  | x :: rest =>
      let g := groupMembers live ctr rest
      if live x then upd g (ctr x) (x :: g (ctr x)) else g

def projKeyNaive [DecidableEq C] (e : ExportSnap S C M K) (c : C) : M × List K :=
  (e.cmeta c, (membersNaive e c).map e.key)

def projKeyGrouped (e : ExportSnap S C M K) (g : C → List S) (c : C) : M × List K :=
  (e.cmeta c, (g c).map e.key)

/-- Naive `text_changed_containers`. -/
def textChangedNaive [DecidableEq C] [DecidableEq M] [DecidableEq K]
    (base target : ExportSnap S C M K) (ctrs : List C) : List C :=
  ctrs.filter (fun c => decide (projKeyNaive base c ≠ projKeyNaive target c))

/-- Grouped `text_changed_containers`: group each snapshot once, then compare per container. -/
def textChangedGrouped [DecidableEq C] [DecidableEq M] [DecidableEq K]
    (base target : ExportSnap S C M K) (ctrs : List C) : List C :=
  let gb := groupMembers base.live base.ctr base.syms
  let gt := groupMembers target.live target.ctr target.syms
  ctrs.filter (fun c => decide (projKeyGrouped base gb c ≠ projKeyGrouped target gt c))

theorem groupMembers_eq [DecidableEq C] (live : S → Bool) (ctr : S → C) :
    ∀ (l : List S) (c : C), groupMembers live ctr l c = l.filter (fun x => live x && decide (ctr x = c)) := by
  intro l
  induction l with
  | nil => intro c; rfl
  | cons x rest ih =>
      intro c
      simp only [groupMembers, List.filter_cons]
      by_cases hl : live x = true
      · by_cases hc : ctr x = c
        · subst hc; simp [hl, upd_same, ih]
        · have hc' : c ≠ ctr x := fun e => hc e.symm
          simp [hl, hc, upd_other _ _ hc', ih]
      · simp [hl, ih]

/-- **Theorem 7 (Grouped Surgical Export ≡ Naive Scan):** grouping each snapshot's live members by
    container once (a single pass over the symbol table) yields, for EVERY container, exactly the
    naive per-container member list (same symbols, same order), hence exactly the same
    `text_changed_containers` — the 1000x export optimization is semantics-preserving. -/
theorem surgical_grouped_equiv_naive [DecidableEq C] [DecidableEq M] [DecidableEq K]
    (base target : ExportSnap S C M K) (ctrs : List C) :
    (∀ c, groupMembers base.live base.ctr base.syms c = membersNaive base c) ∧
    (∀ c, groupMembers target.live target.ctr target.syms c = membersNaive target c) ∧
    textChangedGrouped base target ctrs = textChangedNaive base target ctrs := by
  have hb := groupMembers_eq base.live base.ctr base.syms
  have ht := groupMembers_eq target.live target.ctr target.syms
  refine ⟨hb, ht, ?_⟩
  unfold textChangedGrouped textChangedNaive projKeyGrouped projKeyNaive membersNaive
  simp only [hb, ht]

end Surgical

end SACE.ScaleAndDiscovery
