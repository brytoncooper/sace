/-!
# SACE.RustValidator — Unbounded Proofs for the 3-Tier Incremental Rust Validator

Matches `models/rust_validator.qnt` (exhaustive TLC on 2 URIs / 2 crates / tiny budgets) and the
validator in `adapters/rs/`:

* Tier 1 — warm `rust-analyzer` daemon: VFS overlays, per-URI `docVer`, async version-tagged
  diagnostic replies, health and RSS budget. Used ONLY as a fast reject filter.
* Tier 2 — direct `rustc` from a bounded flag cache `crate ↦ cached dep fingerprint`.
* Tier 3 — `cargo check`: refreshes deps and re-captures the crate's flags.

Every theorem holds for ALL file sets, ALL natural-number versions, ALL crate ids, ALL budgets
`maxVfs ≥ 1`, `maxCache ≥ 1`, `maxRss ≥ 1`, and ANY deterministic `rustc` semantics.
Lean 4 core only (no Mathlib), zero `sorry`, standard axioms only.

1. `version_monotone_rejects_stale` — the version gate rejects every `respVer < curVer`; after a
   `didChange` every previously in-flight reply for that URI is strictly stale.
2. `vfs_sync_matches_target` — incremental overlay sync (close removed URIs, upsert changed/added
   ones) makes the overlay equal the target snapshot on EVERY URI (no stale shadowing).
3. `direct_rustc_flag_coherent` — with `cachedFp = curFp` direct `rustc` gives exactly the
   `cargo check` verdict; a stale entry is invalidated and refreshed to `curFp`; the Tier 2/3
   dispatcher always returns the `cargo check` verdict and leaves the cache coherent.
4. `hybrid_commit_sound` — `CertifyAccept` implies `GroundTruthClean`, for ANY RA report.
5. `ra_only_unsound_on_borrowck` — a concrete borrowck-only snapshot on which RA reports `clean`,
   an RA-only certifier accepts, ground truth is not clean, and the hybrid protocol rejects.
6. `fail_closed_fault_preserves_soundness` — on `crashed`/`timedOut`/`indexing` certification is
   exactly the Tier 2/3 escalation, so it never accepts an unsound snapshot.
7. `bounded_resources_inductive` — on every reachable state: VFS overlays `≤ maxVfs` (with unique
   keys), flag cache `≤ maxCache`, `liveDaemons ≤ 1`, `raRss ≤ maxRss`.
-/

namespace SACE.RustValidator

abbrev Uri := Nat
abbrev Content := Nat
abbrev Ver := Nat
abbrev CrateId := Nat
abbrev Fp := Nat

/-! ## Association lists (VFS overlays, rustc scratch overlay, flag cache) -/

section Assoc

variable {β : Type}

/-- First binding of `k` (the front of the list is the most recent write). -/
def look (k : Nat) : List (Nat × β) → Option β
  | [] => none
  | p :: t => if p.1 = k then some p.2 else look k t

def keys (l : List (Nat × β)) : List Nat := l.map Prod.fst

/-- Drop every binding of `k`. -/
def eraseKey (k : Nat) (l : List (Nat × β)) : List (Nat × β) :=
  l.filter (fun q => decide (q.1 ≠ k))

/-- Write `p.1 ↦ p.2`, replacing any older binding. -/
def upsert (l : List (Nat × β)) (p : Nat × β) : List (Nat × β) := p :: eraseKey p.1 l

/-- LRU write into a capacity-`cap` store: drop older bindings of the key, evict the least
    recently used entries down to `cap - 1`, then insert at the front. -/
def insertCapped (cap : Nat) (l : List (Nat × β)) (p : Nat × β) : List (Nat × β) :=
  p :: (eraseKey p.1 l).take (cap - 1)

theorem look_filter (P : Nat → Prop) [DecidablePred P] (k : Nat) :
    ∀ l : List (Nat × β),
      look k (l.filter (fun q => decide (P q.1))) = if P k then look k l else none
  | [] => by simp [look]
  | p :: t => by
    have ih := look_filter P k t
    by_cases hp : P p.1
    · by_cases hpk : p.1 = k
      · subst hpk
        simp [hp, look]
      · simp [hp, look, hpk, ih]
    · by_cases hpk : p.1 = k
      · subst hpk
        simp [hp, ih]
      · simp [hp, look, hpk, ih]

theorem look_eraseKey (k j : Nat) (l : List (Nat × β)) :
    look k (eraseKey j l) = if k = j then none else look k l := by
  unfold eraseKey
  rw [look_filter (fun x => x ≠ j) k l]
  by_cases h : k = j <;> simp [h]

theorem look_upsert (k : Nat) (l : List (Nat × β)) (p : Nat × β) :
    look k (upsert l p) = if p.1 = k then some p.2 else look k l := by
  unfold upsert
  by_cases h : p.1 = k
  · simp [look, h]
  · have h' : k ≠ p.1 := fun e => h e.symm
    simp [look, h, look_eraseKey, h']

theorem look_eq_none_iff (k : Nat) :
    ∀ l : List (Nat × β), look k l = none ↔ k ∉ keys l
  | [] => by simp [look, keys]
  | p :: t => by
    have ih := look_eq_none_iff k t
    by_cases h : p.1 = k
    · simp [look, keys, h]
    · have h' : k ≠ p.1 := fun e => h e.symm
      simp only [keys] at ih
      simp [look, keys, h, h', ih]

theorem mem_keys_of_look {k : Nat} {l : List (Nat × β)} {b : β} (h : look k l = some b) :
    k ∈ keys l := by
  cases hk : decide (k ∈ keys l) with
  | true => exact of_decide_eq_true hk
  | false =>
    have hn : k ∉ keys l := of_decide_eq_false hk
    rw [(look_eq_none_iff k l).2 hn] at h
    cases h

theorem keys_filter_sublist (f : Nat × β → Bool) (l : List (Nat × β)) :
    (keys (l.filter f)).Sublist (keys l) :=
  (List.filter_sublist).map Prod.fst

theorem keys_take_sublist (n : Nat) (l : List (Nat × β)) :
    (keys (l.take n)).Sublist (keys l) :=
  (List.take_sublist n l).map Prod.fst

theorem not_mem_keys_eraseKey (k : Nat) (l : List (Nat × β)) : k ∉ keys (eraseKey k l) := by
  rw [← look_eq_none_iff, look_eraseKey]
  simp

theorem nodup_upsert {l : List (Nat × β)} (p : Nat × β) (h : (keys l).Nodup) :
    (keys (upsert l p)).Nodup := by
  simp only [upsert, keys, List.map_cons]
  rw [List.nodup_cons]
  exact ⟨not_mem_keys_eraseKey p.1 l, h.sublist (keys_filter_sublist _ l)⟩

theorem nodup_insertCapped (cap : Nat) {l : List (Nat × β)} (p : Nat × β)
    (h : (keys l).Nodup) : (keys (insertCapped cap l p)).Nodup := by
  simp only [insertCapped, keys, List.map_cons]
  rw [List.nodup_cons]
  have hsub : (keys ((eraseKey p.1 l).take (cap - 1))).Sublist (keys l) :=
    (keys_take_sublist _ _).trans (keys_filter_sublist _ l)
  refine ⟨fun hm => not_mem_keys_eraseKey p.1 l ((keys_take_sublist _ _).subset hm), ?_⟩
  exact h.sublist hsub

theorem length_insertCapped_le (cap : Nat) (hcap : 1 ≤ cap) (l : List (Nat × β))
    (p : Nat × β) : (insertCapped cap l p).length ≤ cap := by
  simp only [insertCapped, List.length_cons, List.length_take]
  omega

theorem look_insertCapped_self (cap : Nat) (l : List (Nat × β)) (p : Nat × β) :
    look p.1 (insertCapped cap l p) = some p.2 := by
  simp [insertCapped, look]

end Assoc

/-! ## Snapshots, overlays and ground truth -/

/-- An overlay: file URI ↦ content hash. Absent = deleted / reverted to disk. -/
abbrev Overlay := List (Uri × Content)

/-- A validation target: the files of the snapshot. -/
structure Snapshot where
  files : Overlay

/-- Ground-truth error classes. `rustc` detects both error classes; `rust-analyzer` only the
    first. -/
inductive ErrClass where
  | clean
  | typeError
  | borrowckOnly
  deriving DecidableEq, Repr

/-- Deterministic `rustc` semantics: a verdict for every overlay under every dependency
    fingerprint. `rustc` sees files, not list order, so equal lookups give equal verdicts. -/
structure RustcSemantics where
  evalRustc : Overlay → Fp → ErrClass
  ext : ∀ (s t : Overlay) (fp : Fp), (∀ u, look u s = look u t) → evalRustc s fp = evalRustc t fp

/-- The snapshot compiles cleanly (no type error, no borrowck error) under the current deps. -/
def GroundTruthClean (R : RustcSemantics) (snap : Snapshot) (fp : Fp) : Prop :=
  R.evalRustc snap.files fp = .clean

theorem groundTruthClean_iff (R : RustcSemantics) (snap : Snapshot) (fp : Fp) :
    GroundTruthClean R snap fp ↔
      R.evalRustc snap.files fp ≠ .typeError ∧ R.evalRustc snap.files fp ≠ .borrowckOnly := by
  unfold GroundTruthClean
  cases R.evalRustc snap.files fp <;> simp

/-! ## Validator state -/

/-- Warm RA VFS: overlays plus the per-URI document version (never reset, even on close). -/
structure VfsState where
  overlays : Overlay
  docVer : Uri → Ver

/-- Crate ↦ dependency fingerprint its captured `rustc` flags were built for. -/
abbrev FlagCache := List (CrateId × Fp)

inductive Health where
  | healthy
  | indexing
  | crashed
  | timedOut
  deriving DecidableEq, Repr

structure RaDaemon where
  health : Health
  liveDaemons : Nat
  raRss : Nat

structure ValidatorState where
  vfs : VfsState
  scratch : Overlay
  flagCache : FlagCache
  ra : RaDaemon
  depFp : Fp

/-! ## 1. Version gate -/

/-- An asynchronous diagnostic reply. -/
structure Reply where
  uri : Uri
  respVer : Ver
  verdict : ErrClass

/-- Accept a reply only for the exact current document version. -/
def versionGate (curVer respVer : Ver) : Bool := decide (respVer = curVer)

def bumpVer (docVer : Uri → Ver) (u : Uri) : Uri → Ver :=
  fun x => if x = u then docVer x + 1 else docVer x

/-- `textDocument/didChange`: overwrite the overlay and bump the document version. -/
def didChange (v : VfsState) (u : Uri) (c : Content) : VfsState :=
  { overlays := upsert v.overlays (u, c), docVer := bumpVer v.docVer u }

/-- **Theorem 1 (Version-monotone stale rejection).**
    (a) the gate rejects every reply older than the current version and accepts the current one;
    (b) `didChange` never lowers any version;
    (c) after `didChange u`, every reply for `u` that was in flight (so tagged with a version
        `≤ docVer u`) is strictly stale and rejected by the gate. -/
theorem version_monotone_rejects_stale :
    (∀ cur resp : Ver, resp < cur → versionGate cur resp = false) ∧
    (∀ cur : Ver, versionGate cur cur = true) ∧
    (∀ (v : VfsState) (u : Uri) (c : Content) (x : Uri),
      v.docVer x ≤ (didChange v u c).docVer x) ∧
    (∀ (v : VfsState) (u : Uri) (c : Content) (inflight : List Reply),
      (∀ r ∈ inflight, r.uri = u → r.respVer ≤ v.docVer u) →
      ∀ r ∈ inflight, r.uri = u →
        r.respVer < (didChange v u c).docVer u ∧
        versionGate ((didChange v u c).docVer u) r.respVer = false) := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro cur resp h
    simp [versionGate, Nat.ne_of_lt h]
  · intro cur
    simp [versionGate]
  · intro v u c x
    simp only [didChange, bumpVer]
    split
    · exact Nat.le_succ _
    · exact Nat.le_refl _
  · intro v u c inflight hle r hr hu
    have h1 := hle r hr hu
    have hlt : r.respVer < (didChange v u c).docVer u := by
      simpa [didChange, bumpVer] using Nat.lt_succ_of_le h1
    refine ⟨hlt, ?_⟩
    simp [versionGate, Nat.ne_of_lt hlt]

/-! ## 2. Overlay synchronization -/

/-- `didClose` every overlay whose URI is not in the target. -/
def closeRemoved (target o : Overlay) : Overlay :=
  o.filter (fun q => decide (q.1 ∈ keys target))

/-- Incremental sync: close removed URIs, then upsert every target file. -/
def syncOverlay (target o : Overlay) : Overlay :=
  target.foldr (fun p acc => upsert acc p) (closeRemoved target o)

/-- VFS sync: overlays as `syncOverlay`, and every target URI gets a fresh document version. -/
def syncVfs (snap : Snapshot) (v : VfsState) : VfsState :=
  { overlays := syncOverlay snap.files v.overlays
    docVer := fun x => if x ∈ keys snap.files then v.docVer x + 1 else v.docVer x }

theorem look_foldr_upsert (k : Nat) (b : Overlay) :
    ∀ l : Overlay, look k (l.foldr (fun p acc => upsert acc p) b) = (look k l).or (look k b)
  | [] => by simp [look]
  | p :: t => by
    rw [List.foldr_cons, look_upsert, look_foldr_upsert k b t]
    by_cases h : p.1 = k <;> simp [look, h]

theorem look_closeRemoved (k : Nat) (target o : Overlay) :
    look k (closeRemoved target o) = if k ∈ keys target then look k o else none :=
  look_filter (fun x => x ∈ keys target) k o

/-- **Theorem 2 (Sync matches target, zero stale shadowing).** After `syncOverlay`, EVERY URI
    looks up exactly as in the target snapshot, whatever the previous overlay held. In
    particular a URI removed or reverted since the last transaction is absent, and the VFS-level
    sync gives every target URI a strictly newer document version. -/
theorem vfs_sync_matches_target (snap : Snapshot) (v : VfsState) :
    (∀ u, look u (syncVfs snap v).overlays = look u snap.files) ∧
    (∀ u, u ∉ keys snap.files → look u (syncVfs snap v).overlays = none) ∧
    (∀ u, u ∈ keys snap.files → v.docVer u < (syncVfs snap v).docVer u) := by
  have hmain : ∀ u, look u (syncVfs snap v).overlays = look u snap.files := by
    intro u
    simp only [syncVfs, syncOverlay]
    rw [look_foldr_upsert, look_closeRemoved]
    cases h : look u snap.files with
    | some c => simp
    | none =>
      have hn : u ∉ keys snap.files := (look_eq_none_iff u snap.files).1 h
      simp [hn]
  refine ⟨hmain, ?_, ?_⟩
  · intro u hu
    rw [hmain]
    exact (look_eq_none_iff u snap.files).2 hu
  · intro u hu
    simp [syncVfs, hu]

theorem syncOverlay_look (target o : Overlay) (u : Uri) :
    look u (syncOverlay target o) = look u target :=
  (vfs_sync_matches_target ⟨target⟩ ⟨o, fun _ => 0⟩).1 u

theorem nodup_foldr_upsert (b : Overlay) (hb : (keys b).Nodup) :
    ∀ l : Overlay, (keys (l.foldr (fun p acc => upsert acc p) b)).Nodup
  | [] => hb
  | p :: t => by
    rw [List.foldr_cons]
    exact nodup_upsert p (nodup_foldr_upsert b hb t)

theorem nodup_syncOverlay (target o : Overlay) (h : (keys o).Nodup) :
    (keys (syncOverlay target o)).Nodup :=
  nodup_foldr_upsert _ (h.sublist (keys_filter_sublist _ o)) target

/-- Synced overlays never hold more entries than the target has files. -/
theorem length_syncOverlay_le (target o : Overlay) (h : (keys o).Nodup) :
    (syncOverlay target o).length ≤ target.length := by
  have hsub : keys (syncOverlay target o) ⊆ keys target := by
    intro x hx
    cases hl : look x (syncOverlay target o) with
    | none => exact absurd hx ((look_eq_none_iff x _).1 hl)
    | some c =>
      rw [syncOverlay_look] at hl
      exact mem_keys_of_look hl
  have hle := (nodup_syncOverlay target o h).length_le_of_subset hsub
  simpa [keys] using hle

/-! ## 3. Flag cache, direct `rustc` and `cargo check` -/

/-- Invalidate the crate's entry and record the freshly captured flags (LRU-capped). -/
def cacheInsert (cap : Nat) (cache : FlagCache) (k : CrateId) (fp : Fp) : FlagCache :=
  insertCapped cap cache (k, fp)

/-- Tier 2: invoke `rustc` directly with the flags captured for `cachedFp`. -/
def directRustc (R : RustcSemantics) (o : Overlay) (cachedFp : Fp) : ErrClass :=
  R.evalRustc o cachedFp

/-- Tier 3: `cargo check` builds against the current dependency fingerprint. -/
def cargoCheck (R : RustcSemantics) (o : Overlay) (curFp : Fp) : ErrClass :=
  R.evalRustc o curFp

inductive Tier where
  | directRustc
  | cargo
  deriving DecidableEq, Repr

/-- Tier 2/3 dispatch: direct `rustc` on a fresh hit, otherwise `cargo check` + refresh. -/
def runTier2 (R : RustcSemantics) (cap : Nat) (cache : FlagCache) (k : CrateId) (o : Overlay)
    (curFp : Fp) : ErrClass × Tier × FlagCache :=
  match look k cache with
  | some fp =>
    if fp = curFp then (directRustc R o fp, .directRustc, cache)
    else (cargoCheck R o curFp, .cargo, cacheInsert cap cache k curFp)
  | none => (cargoCheck R o curFp, .cargo, cacheInsert cap cache k curFp)

/-- **Theorem 3 (Direct `rustc` flag coherence).**
    (a) with `cachedFp = curFp`, direct `rustc` returns exactly the `cargo check` verdict;
    (b) a stale entry (`cachedFp ≠ curFp`) is invalidated and refreshed to `curFp`;
    (c) the Tier 2/3 dispatcher ALWAYS returns the `cargo check` verdict, and
    (d) afterwards the crate's entry is exactly `curFp`;
    (e) direct `rustc` only runs when the cached fingerprint equals `curFp`. -/
theorem direct_rustc_flag_coherent (R : RustcSemantics) (cap : Nat) (cache : FlagCache)
    (k : CrateId) (o : Overlay) (curFp : Fp) :
    (∀ cachedFp, cachedFp = curFp → directRustc R o cachedFp = cargoCheck R o curFp) ∧
    (∀ cachedFp, look k cache = some cachedFp → cachedFp ≠ curFp →
      look k (cacheInsert cap cache k curFp) = some curFp) ∧
    (runTier2 R cap cache k o curFp).1 = cargoCheck R o curFp ∧
    look k (runTier2 R cap cache k o curFp).2.2 = some curFp ∧
    ((runTier2 R cap cache k o curFp).2.1 = .directRustc → look k cache = some curFp) := by
  have hins : look k (cacheInsert cap cache k curFp) = some curFp :=
    look_insertCapped_self cap cache (k, curFp)
  refine ⟨?_, fun _ _ _ => hins, ?_, ?_, ?_⟩
  · intro cachedFp h
    subst h
    rfl
  · unfold runTier2
    split
    · split
      · rename_i fp _ hfp
        subst hfp
        rfl
      · rfl
    · rfl
  · unfold runTier2
    split
    · split
      · rename_i fp hl hfp
        subst hfp
        exact hl
      · exact hins
    · exact hins
  · unfold runTier2
    split
    · split
      · rename_i fp hl hfp
        intro _
        subst hfp
        exact hl
      · intro h
        cases h
    · intro h
      cases h

/-! ## 4–6. Hybrid commit certification -/

/-- What the warm daemon says about the current transaction. -/
structure RaReport where
  health : Health
  respVer : Ver
  verdict : ErrClass

inductive Decision where
  | accepted
  | rejected
  deriving DecidableEq, Repr

/-- RA fast reject: a HEALTHY daemon reports a type error at EXACTLY the current version. -/
def raFastReject (ra : RaReport) (curVer : Ver) : Bool :=
  decide (ra.health = .healthy) && versionGate curVer ra.respVer && decide (ra.verdict = .typeError)

/-- Escalation: sync the rustc scratch overlay to the target, then Tier 2/3. -/
def escalate (R : RustcSemantics) (cap : Nat) (st : ValidatorState) (k : CrateId)
    (snap : Snapshot) : Decision × FlagCache :=
  let r := runTier2 R cap st.flagCache k (syncOverlay snap.files st.scratch) st.depFp
  (if r.1 = .clean then .accepted else .rejected, r.2.2)

/-- Hybrid certification: RA can only reject; everything else escalates to Tier 2/3. -/
def certify (R : RustcSemantics) (cap : Nat) (st : ValidatorState) (ra : RaReport) (curVer : Ver)
    (k : CrateId) (snap : Snapshot) : Decision × FlagCache :=
  if raFastReject ra curVer then (.rejected, st.flagCache) else escalate R cap st k snap

def CertifyAccept (R : RustcSemantics) (cap : Nat) (st : ValidatorState) (ra : RaReport)
    (curVer : Ver) (k : CrateId) (snap : Snapshot) : Prop :=
  (certify R cap st ra curVer k snap).1 = .accepted

theorem escalate_accept_sound (R : RustcSemantics) (cap : Nat) (st : ValidatorState)
    (k : CrateId) (snap : Snapshot) (h : (escalate R cap st k snap).1 = .accepted) :
    GroundTruthClean R snap st.depFp := by
  unfold escalate at h
  simp only at h
  split at h
  · rename_i hc
    -- Tier 2/3 returns the cargo verdict (Thm 3) on an overlay equal to the target (Thm 2).
    have h3 := (direct_rustc_flag_coherent R cap st.flagCache k
      (syncOverlay snap.files st.scratch) st.depFp).2.2.1
    rw [h3] at hc
    unfold cargoCheck at hc
    unfold GroundTruthClean
    rw [← R.ext _ _ st.depFp (syncOverlay_look snap.files st.scratch)]
    exact hc
  · cases h

/-- **Theorem 4 (Hybrid commit soundness).** For ANY RA report (any health, any reply version,
    any verdict: RA may say `clean` on a borrowck error), hybrid certification accepts only
    snapshots that are clean under `rustc`: neither `typeError` nor `borrowckOnly` lands. -/
theorem hybrid_commit_sound (R : RustcSemantics) (cap : Nat) (st : ValidatorState)
    (ra : RaReport) (curVer : Ver) (k : CrateId) (snap : Snapshot)
    (h : CertifyAccept R cap st ra curVer k snap) : GroundTruthClean R snap st.depFp := by
  unfold CertifyAccept certify at h
  split at h
  · cases h
  · exact escalate_accept_sound R cap st k snap h

/-! ### Concrete semantics for the counter-witness -/

/-- Some file holds content `c`. Content `0` = clean, `1` = type error, `2` = borrowck-only. -/
def hasContent (c : Content) (o : Overlay) : Bool := (keys o).any (fun u => look u o == some c)

theorem hasContent_iff (c : Content) (o : Overlay) :
    hasContent c o = true ↔ ∃ u, look u o = some c := by
  unfold hasContent
  rw [List.any_eq_true]
  constructor
  · rintro ⟨u, _, hu⟩
    exact ⟨u, by simpa using hu⟩
  · rintro ⟨u, hu⟩
    exact ⟨u, mem_keys_of_look hu, by simpa using hu⟩

theorem hasContent_ext (c : Content) (s t : Overlay) (h : ∀ u, look u s = look u t) :
    hasContent c s = hasContent c t := by
  apply Bool.eq_iff_iff.2
  rw [hasContent_iff, hasContent_iff]
  constructor
  · rintro ⟨u, hu⟩
    exact ⟨u, (h u) ▸ hu⟩
  · rintro ⟨u, hu⟩
    exact ⟨u, (h u).symm ▸ hu⟩

def concreteEval (o : Overlay) (_fp : Fp) : ErrClass :=
  if hasContent 1 o then .typeError else if hasContent 2 o then .borrowckOnly else .clean

/-- `rustc`: detects type errors AND borrowck-only errors. -/
def concreteRustc : RustcSemantics where
  evalRustc := concreteEval
  ext := by
    intro s t fp h
    simp only [concreteEval, hasContent_ext 1 s t h, hasContent_ext 2 s t h]

/-- `rust-analyzer`: type/name/syntax errors only (no borrowck in its in-memory pipeline). -/
def raDiag (o : Overlay) : ErrClass := if hasContent 1 o then .typeError else .clean

/-- An RA-only certifier: accept unless RA reports a type error. -/
def raOnlyCertify (ra : RaReport) : Decision :=
  if ra.verdict = .typeError then .rejected else .accepted

/-- **Theorem 5 (RA alone is unsound on borrowck).** The one-file snapshot `0 ↦ 2` has a
    borrowck-only error: RA reports `clean`, an RA-only certifier fed a healthy, version-exact
    RA report accepts it, and yet it is NOT ground-truth clean. The hybrid protocol rejects it,
    for every state, budget, RA report, version and crate. -/
theorem ra_only_unsound_on_borrowck :
    ∃ snap : Snapshot,
      raDiag snap.files = .clean ∧
      concreteRustc.evalRustc snap.files 0 = .borrowckOnly ∧
      ¬ GroundTruthClean concreteRustc snap 0 ∧
      (∀ v : Ver, raOnlyCertify ⟨.healthy, v, raDiag snap.files⟩ = .accepted) ∧
      (∀ (cap : Nat) (st : ValidatorState) (ra : RaReport) (curVer : Ver) (k : CrateId),
        st.depFp = 0 → (certify concreteRustc cap st ra curVer k snap).1 = .rejected) := by
  refine ⟨⟨[(0, 2)]⟩, by decide, by decide, ?_, ?_, ?_⟩
  · intro h
    have : concreteRustc.evalRustc [(0, 2)] 0 = .clean := h
    revert this
    decide
  · intro v
    have h : raDiag [(0, 2)] = .clean := by decide
    simp [raOnlyCertify, h]
  · intro cap st ra curVer k hfp
    cases hd : (certify concreteRustc cap st ra curVer k ⟨[(0, 2)]⟩).1 with
    | rejected => rfl
    | accepted =>
      have hs := hybrid_commit_sound concreteRustc cap st ra curVer k ⟨[(0, 2)]⟩ hd
      rw [hfp] at hs
      have : concreteRustc.evalRustc [(0, 2)] 0 = .clean := hs
      revert this
      decide

/-- **Theorem 6 (Fail-closed on daemon faults).** When RA is `crashed`, `timedOut` or `indexing`
    certification is EXACTLY the Tier 2/3 escalation (RA's verdict is ignored), so it accepts only
    ground-truth-clean snapshots and rejects every unsound one. -/
theorem fail_closed_fault_preserves_soundness (R : RustcSemantics) (cap : Nat)
    (st : ValidatorState) (ra : RaReport) (curVer : Ver) (k : CrateId) (snap : Snapshot)
    (hfault : ra.health = .crashed ∨ ra.health = .timedOut ∨ ra.health = .indexing) :
    certify R cap st ra curVer k snap = escalate R cap st k snap ∧
    ((certify R cap st ra curVer k snap).1 = .accepted → GroundTruthClean R snap st.depFp) ∧
    (¬ GroundTruthClean R snap st.depFp → (certify R cap st ra curVer k snap).1 = .rejected) := by
  have hnh : ra.health ≠ .healthy := by
    rcases hfault with h | h | h <;> rw [h] <;> decide
  have hesc : certify R cap st ra curVer k snap = escalate R cap st k snap := by
    have : raFastReject ra curVer = false := by simp [raFastReject, hnh]
    simp [certify, this]
  refine ⟨hesc, ?_, ?_⟩
  · intro h
    rw [hesc] at h
    exact escalate_accept_sound R cap st k snap h
  · intro hbad
    cases hd : (certify R cap st ra curVer k snap).1 with
    | rejected => rfl
    | accepted => exact absurd (hybrid_commit_sound R cap st ra curVer k snap hd) hbad

/-! ## 7. Bounded resources -/

structure Budget where
  maxVfs : Nat
  maxCache : Nat
  maxRss : Nat

/-- Clean shutdown of the current daemon followed by a fresh spawn. -/
def recycled : RaDaemon := { health := .indexing, liveDaemons := 1, raRss := 0 }

/-- `didOpen`/`didChange` one file (LRU-capped VFS). If the edit would exceed the RSS budget,
    the daemon is recycled first and the file is re-opened in the fresh daemon. -/
def openChange (B : Budget) (st : ValidatorState) (u : Uri) (c : Content) : ValidatorState :=
  if st.ra.raRss + 1 ≤ B.maxRss then
    { st with
      vfs := { overlays := insertCapped B.maxVfs st.vfs.overlays (u, c)
               docVer := bumpVer st.vfs.docVer u }
      ra := { st.ra with raRss := st.ra.raRss + 1 } }
  else
    { st with
      vfs := { overlays := [(u, c)], docVer := bumpVer st.vfs.docVer u }
      ra := { recycled with raRss := 1 } }

/-- Sync a whole target snapshot (VFS and rustc scratch); recycle first if over RSS budget. -/
def syncStep (B : Budget) (st : ValidatorState) (snap : Snapshot) : ValidatorState :=
  if st.ra.raRss + snap.files.length ≤ B.maxRss then
    { st with
      vfs := syncVfs snap st.vfs
      scratch := syncOverlay snap.files st.scratch
      ra := { st.ra with raRss := st.ra.raRss + snap.files.length } }
  else
    { st with
      vfs := syncVfs snap { st.vfs with overlays := [] }
      scratch := syncOverlay snap.files st.scratch
      ra := { recycled with raRss := snap.files.length } }

/-- Every transition of the validator. -/
inductive Step (B : Budget) : ValidatorState → ValidatorState → Prop where
  | openChange (st : ValidatorState) (u : Uri) (c : Content) :
      Step B st (openChange B st u c)
  | close (st : ValidatorState) (u : Uri) :
      Step B st { st with vfs := { st.vfs with overlays := eraseKey u st.vfs.overlays } }
  | evict (st : ValidatorState) :
      Step B st { st with
        vfs := { st.vfs with overlays := st.vfs.overlays.take (st.vfs.overlays.length - 1) } }
  | sync (st : ValidatorState) (snap : Snapshot) :
      snap.files.length ≤ B.maxVfs → snap.files.length ≤ B.maxRss →
      Step B st (syncStep B st snap)
  | certify (st : ValidatorState) (R : RustcSemantics) (ra : RaReport) (curVer : Ver)
      (k : CrateId) (snap : Snapshot) :
      Step B st { st with flagCache := (SACE.RustValidator.certify R B.maxCache st ra curVer k snap).2 }
  | cacheMiss (st : ValidatorState) (k : CrateId) :
      Step B st { st with flagCache := cacheInsert B.maxCache st.flagCache k st.depFp }
  | cacheEvict (st : ValidatorState) :
      Step B st { st with flagCache := st.flagCache.take (st.flagCache.length - 1) }
  | manifestEdit (st : ValidatorState) :
      Step B st { st with depFp := st.depFp + 1 }
  | daemonStart (st : ValidatorState) :
      st.ra.liveDaemons = 0 →
      Step B st { st with ra := recycled, vfs := { st.vfs with overlays := [] } }
  | daemonCrash (st : ValidatorState) :
      Step B st { st with
        ra := { health := .crashed, liveDaemons := 0, raRss := 0 }
        vfs := { st.vfs with overlays := [] } }
  | daemonHang (st : ValidatorState) :
      Step B st { st with ra := { st.ra with health := .timedOut } }
  | daemonRestart (st : ValidatorState) :
      st.ra.health = .crashed ∨ st.ra.health = .timedOut →
      Step B st { st with ra := recycled, vfs := { st.vfs with overlays := [] } }
  | daemonRecycle (st : ValidatorState) :
      Step B st { st with ra := recycled, vfs := { st.vfs with overlays := [] } }
  | daemonStop (st : ValidatorState) :
      Step B st { st with
        ra := { st.ra with liveDaemons := 0, raRss := 0 }
        vfs := { st.vfs with overlays := [] } }
  | indexDone (st : ValidatorState) :
      st.ra.health = .indexing →
      Step B st { st with ra := { st.ra with health := .healthy } }

def initState : ValidatorState where
  vfs := { overlays := [], docVer := fun _ => 0 }
  scratch := []
  flagCache := []
  ra := { health := .crashed, liveDaemons := 0, raRss := 0 }
  depFp := 0

inductive Reachable (B : Budget) : ValidatorState → Prop where
  | init : Reachable B initState
  | step {s t : ValidatorState} : Reachable B s → Step B s t → Reachable B t

/-- The resource invariant. -/
def Bounded (B : Budget) (st : ValidatorState) : Prop :=
  st.vfs.overlays.length ≤ B.maxVfs ∧
  (keys st.vfs.overlays).Nodup ∧
  st.flagCache.length ≤ B.maxCache ∧
  st.ra.liveDaemons ≤ 1 ∧
  st.ra.raRss ≤ B.maxRss

theorem certify_cache_le (R : RustcSemantics) (B : Budget) (hC : 1 ≤ B.maxCache)
    (st : ValidatorState) (ra : RaReport) (curVer : Ver) (k : CrateId) (snap : Snapshot)
    (h : st.flagCache.length ≤ B.maxCache) :
    (certify R B.maxCache st ra curVer k snap).2.length ≤ B.maxCache := by
  unfold certify escalate runTier2
  split
  · exact h
  · simp only
    split
    · split
      · exact h
      · exact length_insertCapped_le _ hC _ _
    · exact length_insertCapped_le _ hC _ _

theorem step_preserves_bounded (B : Budget) (hV : 1 ≤ B.maxVfs) (hC : 1 ≤ B.maxCache)
    (hR : 1 ≤ B.maxRss) {s t : ValidatorState} (hs : Bounded B s) (hst : Step B s t) :
    Bounded B t := by
  obtain ⟨hv, hnd, hc, hl, hr⟩ := hs
  cases hst with
  | openChange u c =>
    unfold openChange
    split
    · exact ⟨length_insertCapped_le _ hV _ _, nodup_insertCapped _ _ hnd, hc, hl, by assumption⟩
    · refine ⟨by simpa using hV, by simp [keys], hc, by simp [recycled], hR⟩
  | close u =>
    exact ⟨Nat.le_trans (List.length_filter_le _ _) hv,
      hnd.sublist (keys_filter_sublist _ _), hc, hl, hr⟩
  | evict =>
    refine ⟨?_, hnd.sublist (keys_take_sublist _ _), hc, hl, hr⟩
    simp only [List.length_take]
    omega
  | sync snap hlenV hlenR =>
    unfold syncStep
    split
    · exact ⟨Nat.le_trans (length_syncOverlay_le _ _ hnd) hlenV,
        nodup_syncOverlay _ _ hnd, hc, hl, by assumption⟩
    · exact ⟨Nat.le_trans (length_syncOverlay_le _ _ List.nodup_nil) hlenV,
        nodup_syncOverlay _ _ List.nodup_nil, hc, by simp [recycled], hlenR⟩
  | certify R ra curVer k snap =>
    exact ⟨hv, hnd, certify_cache_le R B hC s ra curVer k snap hc, hl, hr⟩
  | cacheMiss k =>
    exact ⟨hv, hnd, length_insertCapped_le _ hC _ _, hl, hr⟩
  | cacheEvict =>
    refine ⟨hv, hnd, ?_, hl, hr⟩
    simp only [List.length_take]
    omega
  | manifestEdit => exact ⟨hv, hnd, hc, hl, hr⟩
  | daemonStart _ =>
    exact ⟨by simp, by simp [keys], hc, by simp [recycled], by simp [recycled]⟩
  | daemonCrash =>
    exact ⟨by simp, by simp [keys], hc, by simp, by simp⟩
  | daemonHang => exact ⟨hv, hnd, hc, hl, hr⟩
  | daemonRestart _ =>
    exact ⟨by simp, by simp [keys], hc, by simp [recycled], by simp [recycled]⟩
  | daemonRecycle =>
    exact ⟨by simp, by simp [keys], hc, by simp [recycled], by simp [recycled]⟩
  | daemonStop =>
    exact ⟨by simp, by simp [keys], hc, by simp, by simp⟩
  | indexDone _ => exact ⟨hv, hnd, hc, hl, hr⟩

/-- **Theorem 7 (Bounded resources, inductively).** For ALL budgets `maxVfs ≥ 1`,
    `maxCache ≥ 1`, `maxRss ≥ 1`, every state reachable through ANY sequence of
    open/change/close/evict, sync, cache hit/miss/evict, manifest edit and daemon
    start/crash/hang/restart/recycle/stop/index steps keeps at most `maxVfs` VFS overlays (with
    unique URIs), at most `maxCache` flag-cache entries, at most one live daemon, and
    `raRss ≤ maxRss`. -/
theorem bounded_resources_inductive (B : Budget) (hV : 1 ≤ B.maxVfs) (hC : 1 ≤ B.maxCache)
    (hR : 1 ≤ B.maxRss) {st : ValidatorState} (h : Reachable B st) :
    st.vfs.overlays.length ≤ B.maxVfs ∧
    st.flagCache.length ≤ B.maxCache ∧
    st.ra.liveDaemons ≤ 1 ∧
    st.ra.raRss ≤ B.maxRss := by
  have hb : Bounded B st := by
    induction h with
    | init => exact ⟨by simp [initState], by simp [initState, keys], by simp [initState],
        by simp [initState], by simp [initState]⟩
    | step _ hst ih => exact step_preserves_bounded B hV hC hR ih hst
  exact ⟨hb.1, hb.2.2.1, hb.2.2.2.1, hb.2.2.2.2⟩

end SACE.RustValidator
