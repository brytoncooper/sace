/-!
# SACE Core Types & Abstract `LanguageAdapter` Axioms

Language-agnostic core data model and formal `LanguageAdapter` axiom boundary
(SACE v3 §2–§3). Every subsequent proof (`Commit`, `Merge`) is parameterized
over an arbitrary `LanguageAdapter` and arbitrary symbol/container/agent types —
no finite size bounds anywhere.
-/

namespace SACE

/-- Public face of a symbol that callers and structural dependents may rely on (§5.1). -/
structure Face (ContainerId Namespace Name Contract : Type) where
  alive    : Bool
  name     : Name
  ns       : Namespace
  ctr      : ContainerId
  parent   : Option Nat
  contract : Contract
  deriving DecidableEq

/-- Scope uniqueness key within a container + structural parent + adapter-defined namespace
    (§3.3, §7). The parent keeps same-named members of distinct parents apart (issue #278). -/
structure ScopeKey (ContainerId Namespace Name : Type) where
  ctr    : ContainerId
  parent : Option Nat
  ns     : Namespace
  name   : Name
  deriving DecidableEq

/-- A single versioned symbol record in a snapshot (§2.1).
    Body content (`body`) is strictly separated from metadata (`name`, `ns`, `ctr`, `doc`). -/
structure Entry (SymId ContainerId Namespace Name Contract Body : Type) where
  alive     : Bool
  name      : Name
  ns        : Namespace
  ctr       : ContainerId
  ver       : Nat
  body      : Body
  contract  : Contract
  parent    : Option Nat
  orderRank : Nat
  deriving DecidableEq

/-- Extract the public face of an entry. -/
def Entry.face {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body) :
    Face ContainerId Namespace Name Contract :=
  { alive    := e.alive
    name     := e.name
    ns       := e.ns
    ctr      := e.ctr
    parent   := e.parent
    contract := e.contract }

/-- Extract the namespace-aware scope key of an entry. -/
def Entry.scopeKey {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body) :
    ScopeKey ContainerId Namespace Name :=
  { ctr := e.ctr, parent := e.parent, ns := e.ns, name := e.name }

/-- Issue #278: same-named members of DISTINCT structural parents never share a scope key, so
    `scopeUnique` never rejects them (e.g. `new` in two `impl` blocks of one file). -/
theorem scopeKey_ne_of_parent_ne {SymId ContainerId Namespace Name Contract Body : Type}
    (a b : Entry SymId ContainerId Namespace Name Contract Body)
    (h : a.parent ≠ b.parent) : a.scopeKey ≠ b.scopeKey := by
  intro hk
  exact h (congrArg ScopeKey.parent hk)

/-- Issue #278: same-named members of ONE structural parent (in one container and namespace)
    still share a scope key, so `scopeUnique` still rejects the duplicate. -/
theorem scopeKey_eq_of_same_scope {SymId ContainerId Namespace Name Contract Body : Type}
    (a b : Entry SymId ContainerId Namespace Name Contract Body)
    (hCtr : a.ctr = b.ctr) (hParent : a.parent = b.parent)
    (hNs : a.ns = b.ns) (hName : a.name = b.name) : a.scopeKey = b.scopeKey := by
  simp [Entry.scopeKey, hCtr, hParent, hNs, hName]

/-- Per-container ordering metadata (§2.2). -/
structure ContainerState where
  orderVer          : Nat
  orderingSensitive : Bool
  deriving DecidableEq

/-- An immutable MVCC snapshot of the symbol graph (§2.6). -/
structure Snapshot (SymId ContainerId Namespace Name Contract Body : Type) where
  syms : SymId → Entry SymId ContainerId Namespace Name Contract Body
  ctrs : ContainerId → ContainerState

/-- Rename a symbol without modifying its body or contract. -/
def Entry.rename {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body)
    (newName : Name) (newVer : Nat) :
    Entry SymId ContainerId Namespace Name Contract Body :=
  { e with name := newName, ver := newVer }

/-- Move a symbol to another container without modifying its body or contract. -/
def Entry.move {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body)
    (newCtr : ContainerId) (newVer : Nat) :
    Entry SymId ContainerId Namespace Name Contract Body :=
  { e with ctr := newCtr, ver := newVer }

/-- Identity Stability (§2.1): renaming a symbol never alters its canonical body
    (hence never alters `body_hash`), while advancing its revision (`ver`). -/
theorem rename_preserves_body {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body)
    (newName : Name) (newVer : Nat) :
    (e.rename newName newVer).body = e.body ∧ (e.rename newName newVer).ver = newVer :=
  ⟨rfl, rfl⟩

/-- Identity Stability (§2.1): moving a symbol between containers never alters its canonical body,
    while advancing its revision (`ver`). -/
theorem move_preserves_body {SymId ContainerId Namespace Name Contract Body : Type}
    (e : Entry SymId ContainerId Namespace Name Contract Body)
    (newCtr : ContainerId) (newVer : Nat) :
    (e.move newCtr newVer).body = e.body ∧ (e.move newCtr newVer).ver = newVer :=
  ⟨rfl, rfl⟩

/-- Scope/namespace uniqueness for a live symbol `x` in snapshot `s` (§3.2). -/
def scopeUnique {SymId ContainerId Namespace Name Contract Body : Type}
    (s : Snapshot SymId ContainerId Namespace Name Contract Body) (x : SymId) : Prop :=
  ∀ y : SymId, y ≠ x → (s.syms y).alive = true →
    (s.syms y).scopeKey ≠ (s.syms x).scopeKey

/--
Abstract `LanguageAdapter` interface (§3.1–§3.2).
Any language (TypeScript, JavaScript, Go, Python, Java, Rust, or cross-language schema nodes)
plugs into the SACE core by instantiating these operations and axioms.
-/
structure LanguageAdapter (SymId ContainerId Namespace Name Contract Body : Type) where
  /-- Resolved outgoing dependency relation: symbol `x` (given its entry) depends on symbol `d`. -/
  deps : Entry SymId ContainerId Namespace Name Contract Body → SymId → Prop

  /-- Adapter-defined static/structural validity of symbol `x` in snapshot `s`.
      Covers type checking, shadowing, structural parent/child constraints, derived contracts,
      and container evaluation order. -/
  validSym : Snapshot SymId ContainerId Namespace Name Contract Body → SymId → Prop

  /-- Reverse impact query: `impacted s target dep` holds when changing `target`'s face
      in snapshot `s` can affect `dep`'s validity (callers, structural parents/children,
      implicit interface/trait impls, derived contract consumers, cross-lang consumers). -/
  impacted : Snapshot SymId ContainerId Namespace Name Contract Body → SymId → SymId → Prop

  /-- Axiom 1 (Core soundness): valid symbols have live resolved refs and unique scope keys. -/
  valid_implies_refsAlive :
    ∀ s x, (s.syms x).alive = true → validSym s x →
      ∀ d, deps (s.syms x) d → (s.syms d).alive = true

  valid_implies_scopeUnique :
    ∀ s x, (s.syms x).alive = true → validSym s x → scopeUnique s x

  /-- Axiom 2 (Locality for written symbols):
      If `x` was validated in snapshot `s₁` and has the EXACT same entry in `s₂`,
      and every outgoing dependency `d` of `x` has the same public face and order rank in `s₁` and `s₂`,
      and `x`'s container order version did not change (when ordering-sensitive),
      and `x` still has a unique scope key in `s₂`,
      then `x` remains valid in `s₂`. -/
  locality :
    ∀ s₁ s₂ x,
      (s₁.syms x).alive = true →
      s₂.syms x = s₁.syms x →
      validSym s₁ x →
      (∀ d, deps (s₁.syms x) d →
        (s₂.syms d).face = (s₁.syms d).face ∧
        (s₂.syms d).orderRank = (s₁.syms d).orderRank) →
      ((s₁.ctrs (s₁.syms x).ctr).orderingSensitive = true →
        s₂.ctrs (s₁.syms x).ctr = s₁.ctrs (s₁.syms x).ctr) →
      scopeUnique s₂ x →
      validSym s₂ x

  /-- Axiom 3 (Exact Reverse Impact for untouched symbols):
      If an untouched live symbol `x` (`s₂.syms x = s₁.syms x`) was valid in `s₁`,
      and:
        (a) every symbol `y` whose face changed (`(s₂.syms y).face ≠ (s₁.syms y).face`)
            either does NOT impact `x` in `s₂`, OR `x` was explicitly re-validated in `s₂`;
        (b) `x`'s container order version did not change (when ordering-sensitive);
        (c) `x` still has a unique scope key in `s₂`;
      then `x` remains valid in `s₂` without needing to re-check `x`! -/
  untouched_preserved :
    ∀ s₁ s₂ x,
      (s₁.syms x).alive = true →
      s₂.syms x = s₁.syms x →
      validSym s₁ x →
      (∀ y, (s₂.syms y).face ≠ (s₁.syms y).face → ¬ impacted s₂ y x) →
      ((s₁.ctrs (s₁.syms x).ctr).orderingSensitive = true →
        s₂.ctrs (s₁.syms x).ctr = s₁.ctrs (s₁.syms x).ctr) →
      scopeUnique s₂ x →
      validSym s₂ x

/-- Resolved referential integrity for a single symbol. -/
def refsAlive {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body) (x : SymId) : Prop :=
  ∀ d, A.deps (s.syms x) d → (s.syms d).alive = true

/-- Unconditional core validity: holds for EVERY adapter (static sound OR dynamic/partial). -/
def coreValid {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body) : Prop :=
  ∀ x, (s.syms x).alive = true → refsAlive A s x ∧ scopeUnique s x

/-- Whole-repository adapter soundness (property only — the protocol NEVER checks the whole repo). -/
def fullValid {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body) : Prop :=
  ∀ x, (s.syms x).alive = true → A.validSym s x

/-- Any `fullValid` snapshot automatically satisfies `coreValid`. -/
theorem fullValid_implies_coreValid {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (h : fullValid A s) : coreValid A s := by
  intro x halive
  exact ⟨A.valid_implies_refsAlive s x halive (h x halive),
         A.valid_implies_scopeUnique s x halive (h x halive)⟩

end SACE
