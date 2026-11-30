/**
 * Quint reference extraction and reverse-impact analysis (issue #9, §1 "extract").
 *
 * Resolves every name a declaration uses — lexically scoped locals excluded — against:
 *   1. its own module's top-level declarations (including sum-type constructors),
 *   2. names brought in by `import M.*`, `import M.x`, `import M(c = e).*` (instances),
 *   3. qualified names `N::x` from `import M`, `import M as N`, `import M(c = e) as N`,
 *   4. transitively re-exported names (`export M.*`, `export M as N`),
 * with `import ... from "./other.qnt"` selecting the module by file. Edges point at the defining
 * symbol AND at every import/export statement the name flowed through, so
 * `computeImpacted(import)` is exactly the set of declarations that would lose that name.
 *
 * The snapshot types are structural subsets of the protocol `Snapshot` (`adapters/ts/src/protocol.ts`).
 */

import {
  type QuintDecl,
  type QuintToken,
  parseQuintDeclTokens,
  quintBrackets,
  splitTopLevel,
  tokenizeQuint,
} from "./contracts.js";

export type QuintEdgeKind =
  | "Calls"
  | "References"
  | "TypeRef"
  | "Instantiates"
  | "ChildOf"
  | "Implements"
  | "Extends"
  | "TraitImpl"
  | "DerivesContract"
  | "CrossLangContract"
  | "Unresolved";

export interface QuintEdge {
  to: string;
  kind: QuintEdgeKind;
}

export interface QuintSymbolLike {
  symbol_id: string;
  alive: boolean;
  kind: string;
  display_name: string;
  container_id: string;
  parent_id: string | null;
  body: string;
  refs?: QuintEdge[];
}

export interface QuintContainerLike {
  container_id: string;
  path_meta: string;
}

export interface QuintSnapshotLike {
  symbols: Record<string, QuintSymbolLike>;
  containers: Record<string, QuintContainerLike>;
}

/** Prefix of `Unresolved` edge targets: `quint:<Module>` or `quint:<Module>#<name>`. */
export const UNRESOLVED_PREFIX = "quint:";

// ── Index ────────────────────────────────────────────────────────────────────

type TargetKind = "callable" | "value" | "type" | "constructor" | "module" | "stmt";

interface Target {
  id: string;
  kind: TargetKind;
}

export interface QuintImport {
  /** Symbol that carries the statement (an import/export symbol, or the module symbol). */
  providerId: string;
  isExport: boolean;
  moduleName: string;
  fromPath: string | null;
  /** `import M.*` */
  wildcard: boolean;
  /** `import M.x` / `import M.{x, y}` */
  names: string[];
  /** Qualifier for `N::x` access (`import M` -> `M`, `import M as N` -> `N`); null if unqualified. */
  alias: string | null;
  /** Constant names overridden by an instance `M(c = e)`. */
  instanceConsts: string[];
}

export interface QuintModule {
  name: string;
  /** Module symbol id, or `null` for declarations outside any `module` block. */
  moduleId: string | null;
  containerId: string;
  members: Map<string, Target[]>;
  imports: QuintImport[];
}

export interface QuintIndex {
  snapshot: QuintSnapshotLike;
  modules: QuintModule[];
  /** Module (or container-level group) owning each alive declaration. */
  moduleOf: Map<string, QuintModule>;
  decls: Map<string, QuintDecl>;
}

const IMPORT_KINDS = new Set(["import", "export", "instance"]);

function declKindOf(sym: QuintSymbolLike, decl: QuintDecl | null): string {
  if (decl !== null) return decl.kind;
  return sym.kind;
}

function targetKind(kind: string): TargetKind {
  switch (kind) {
    case "def":
    case "pure_def":
    case "action":
    case "temporal":
    case "run":
      return "callable";
    case "type":
      return "type";
    case "module":
      return "module";
    case "import":
    case "export":
    case "instance":
      return "stmt";
    default:
      return "value";
  }
}

/** Constructor names of a sum type (`type T = A | B(int)` -> `A`, `B`). */
export function sumTypeConstructors(decl: QuintDecl): string[] {
  if (decl.kind !== "type" || decl.bodyStart === -1) return [];
  const toks = decl.tokens;
  const alts = splitTopLevel(toks, decl.bodyStart, toks.length, "|");
  const isSum = alts.length > 1 || toks[decl.bodyStart]?.text === "|";
  if (!isSum) return [];
  const out: string[] = [];
  for (const [s] of alts) {
    const t = toks[s];
    if (t?.kind === "ident") out.push(t.text);
  }
  return out;
}

/** Parse an `import`/`export` statement's tokens. Returns null when malformed. */
export function parseImportTokens(tokens: readonly QuintToken[], providerId: string): QuintImport | null {
  const kw = tokens[0]?.text;
  if (kw !== "import" && kw !== "export") return null;
  const mod = tokens[1];
  if (mod === undefined || mod.kind !== "ident") return null;
  const imp: QuintImport = {
    providerId,
    isExport: kw === "export",
    moduleName: mod.text,
    fromPath: null,
    wildcard: false,
    names: [],
    alias: null,
    instanceConsts: [],
  };
  let i = 2;
  if (tokens[i]?.text === "(") {
    const { closeOf } = quintBrackets(tokens);
    const close = closeOf.get(i) ?? tokens.length;
    for (const [s] of splitTopLevel(tokens, i + 1, close)) {
      const t = tokens[s];
      if (t?.kind === "ident" && tokens[s + 1]?.text === "=") imp.instanceConsts.push(t.text);
    }
    i = close + 1;
  }
  let qualified = true;
  if (tokens[i]?.text === ".") {
    const nx = tokens[i + 1];
    if (nx?.text === "*") {
      imp.wildcard = true;
      qualified = false;
      i += 2;
    } else if (nx?.text === "{") {
      let j = i + 2;
      while (j < tokens.length && tokens[j]?.text !== "}") {
        const t = tokens[j];
        if (t?.kind === "ident") imp.names.push(t.text);
        j++;
      }
      qualified = false;
      i = j + 1;
    } else if (nx?.text === "as" && tokens[i + 2]?.text === "(") {
      // Tolerated `.as(N)` spelling.
      imp.alias = tokens[i + 3]?.text ?? null;
      i += 5;
    } else if (nx?.kind === "ident") {
      imp.names.push(nx.text);
      qualified = false;
      i += 2;
    }
  }
  if (tokens[i]?.text === "as" && tokens[i + 1]?.kind === "ident") {
    imp.alias = tokens[i + 1]?.text ?? null;
    i += 2;
  }
  if (qualified && imp.alias === null) imp.alias = imp.moduleName;
  const fromIdx = tokens.findIndex((t, k) => k >= i && t.text === "from");
  if (fromIdx !== -1) {
    const s = tokens[fromIdx + 1];
    if (s?.kind === "string") imp.fromPath = s.text.slice(1, -1);
  }
  return imp;
}

/** Split a module symbol body into its depth-1 `import`/`export` statements (fallback path). */
function embeddedImports(body: string, providerId: string): QuintImport[] {
  const toks = tokenizeQuint(body);
  const { encl } = quintBrackets(toks);
  const brace = toks.findIndex((t) => t.text === "{");
  if (brace === -1) return [];
  const out: QuintImport[] = [];
  for (let i = brace + 1; i < toks.length; i++) {
    const t = toks[i];
    if (encl[i] !== brace || (t?.text !== "import" && t?.text !== "export")) continue;
    let j = i + 1;
    // A statement ends at the next depth-1 declaration keyword or the closing brace.
    while (j < toks.length && encl[j] !== -1 && !(encl[j] === brace && STMT_START.has(toks[j]?.text ?? ""))) j++;
    const imp = parseImportTokens(toks.slice(i, j), providerId);
    if (imp !== null) out.push(imp);
    i = j - 1;
  }
  return out;
}

const STMT_START = new Set([
  "import",
  "export",
  "pure",
  "def",
  "val",
  "var",
  "const",
  "type",
  "action",
  "temporal",
  "run",
  "assume",
  "}",
]);

function addMember(m: QuintModule, name: string, t: Target): void {
  const list = m.members.get(name);
  if (list === undefined) m.members.set(name, [t]);
  else if (!list.some((x) => x.id === t.id && x.kind === t.kind)) list.push(t);
}

/** Build the module/name index of a snapshot (alive symbols only). Deterministic. */
export function buildQuintIndex(snapshot: QuintSnapshotLike): QuintIndex {
  const alive = Object.values(snapshot.symbols)
    .filter((s) => s.alive)
    .sort((a, b) => (a.symbol_id < b.symbol_id ? -1 : a.symbol_id > b.symbol_id ? 1 : 0));
  const decls = new Map<string, QuintDecl>();
  const isModule = new Map<string, boolean>();
  for (const s of alive) {
    const d = parseQuintDeclTokens(tokenizeQuint(s.body));
    if (d !== null) decls.set(s.symbol_id, d);
    isModule.set(s.symbol_id, s.kind === "module" || d?.kind === "module");
  }

  const modules: QuintModule[] = [];
  const byModuleId = new Map<string, QuintModule>();
  const byContainerGroup = new Map<string, QuintModule>();
  for (const s of alive) {
    if (!isModule.get(s.symbol_id)) continue;
    const m: QuintModule = {
      name: s.display_name || (decls.get(s.symbol_id)?.name ?? ""),
      moduleId: s.symbol_id,
      containerId: s.container_id,
      members: new Map(),
      imports: [],
    };
    modules.push(m);
    byModuleId.set(s.symbol_id, m);
  }

  const owningModule = (s: QuintSymbolLike): QuintModule => {
    const seen = new Set<string>();
    let p = s.parent_id;
    while (p !== null && !seen.has(p)) {
      seen.add(p);
      const m = byModuleId.get(p);
      if (m !== undefined) return m;
      p = snapshot.symbols[p]?.parent_id ?? null;
    }
    let g = byContainerGroup.get(s.container_id);
    if (g === undefined) {
      g = { name: "", moduleId: null, containerId: s.container_id, members: new Map(), imports: [] };
      byContainerGroup.set(s.container_id, g);
      modules.push(g);
    }
    return g;
  };

  const moduleOf = new Map<string, QuintModule>();
  for (const s of alive) {
    if (isModule.get(s.symbol_id)) continue;
    const m = owningModule(s);
    moduleOf.set(s.symbol_id, m);
    const d = decls.get(s.symbol_id) ?? null;
    const kind = declKindOf(s, d);
    if (IMPORT_KINDS.has(kind) || IMPORT_KINDS.has(s.kind)) {
      const imp = parseImportTokens(d?.tokens ?? tokenizeQuint(s.body), s.symbol_id);
      if (imp !== null) m.imports.push(imp);
      continue;
    }
    const name = s.display_name || (d?.name ?? "");
    if (name !== "" && name !== "_") addMember(m, name, { id: s.symbol_id, kind: targetKind(kind) });
    if (d !== null) {
      for (const c of sumTypeConstructors(d)) addMember(m, c, { id: s.symbol_id, kind: "constructor" });
    }
  }

  // Fallback: modules whose imports are not separate symbols but live inside the module body.
  for (const m of modules) {
    if (m.moduleId === null || m.imports.length > 0) continue;
    const body = snapshot.symbols[m.moduleId]?.body ?? "";
    m.imports.push(...embeddedImports(body, m.moduleId));
  }
  return { snapshot, modules, moduleOf, decls };
}

// ── Module resolution ────────────────────────────────────────────────────────

function normPath(p: string): string {
  const parts: string[] = [];
  for (const seg of p.replace(/\\/g, "/").split("/")) {
    if (seg === "" || seg === ".") continue;
    if (seg === "..") parts.pop();
    else parts.push(seg);
  }
  return parts.join("/");
}

function dirOf(p: string): string {
  const n = p.replace(/\\/g, "/");
  const k = n.lastIndexOf("/");
  return k === -1 ? "" : n.slice(0, k);
}

/** Modules an import statement in `from` may denote (empty = unresolved). */
export function resolveImportModule(index: QuintIndex, from: QuintModule, imp: QuintImport): QuintModule[] {
  const named = index.modules.filter((m) => m.moduleId !== null && m.name === imp.moduleName);
  if (imp.fromPath !== null) {
    const here = index.snapshot.containers[from.containerId]?.path_meta ?? "";
    const raw = normPath(`${dirOf(here)}/${imp.fromPath}`);
    const want = new Set([raw, raw.endsWith(".qnt") ? raw : `${raw}.qnt`]);
    const hit = named.filter((m) =>
      want.has(normPath(index.snapshot.containers[m.containerId]?.path_meta ?? "")),
    );
    if (hit.length > 0) return hit;
  }
  const local = named.filter((m) => m.containerId === from.containerId);
  if (local.length > 0) return local;
  return named;
}

interface Hit {
  target: Target;
  /** Import/export statement symbols the name flowed through. */
  via: string[];
}

/** Names a module exposes to importers: its own members plus re-exports. */
function lookupExported(index: QuintIndex, m: QuintModule, name: string, seen: Set<QuintModule>): Hit[] {
  if (seen.has(m)) return [];
  seen.add(m);
  const own = m.members.get(name);
  if (own !== undefined && own.length > 0) return own.map((t) => ({ target: t, via: [] }));
  const out: Hit[] = [];
  for (const ex of m.imports) {
    if (!ex.isExport || ex.alias !== null) continue;
    if (!ex.wildcard && !ex.names.includes(name)) continue;
    for (const tm of resolveImportModule(index, m, ex)) {
      for (const h of lookupExported(index, tm, name, new Set(seen))) {
        out.push({ target: h.target, via: [ex.providerId, ...h.via] });
      }
    }
  }
  return out;
}

function lookupQualifiedExported(
  index: QuintIndex,
  m: QuintModule,
  qual: string,
  name: string,
  seen: Set<QuintModule>,
): Hit[] {
  if (seen.has(m)) return [];
  seen.add(m);
  const out: Hit[] = [];
  for (const ex of m.imports) {
    if (!ex.isExport || ex.alias !== qual) continue;
    for (const tm of resolveImportModule(index, m, ex)) {
      for (const h of lookupExported(index, tm, name, new Set())) {
        out.push({ target: h.target, via: [ex.providerId, ...h.via] });
      }
    }
  }
  return out;
}

interface Resolution {
  hits: Hit[];
  unresolved: string[];
}

function resolveName(index: QuintIndex, m: QuintModule, name: string): Resolution {
  const own = m.members.get(name);
  if (own !== undefined && own.length > 0) return { hits: own.map((t) => ({ target: t, via: [] })), unresolved: [] };
  const hits: Hit[] = [];
  const unresolved: string[] = [];
  for (const imp of m.imports) {
    if (imp.alias !== null) continue;
    if (!imp.wildcard && !imp.names.includes(name)) continue;
    const mods = resolveImportModule(index, m, imp);
    if (mods.length === 0) {
      if (!QUINT_BUILTINS.has(name)) unresolved.push(`${UNRESOLVED_PREFIX}${imp.moduleName}#${name}`);
      continue;
    }
    for (const tm of mods) {
      for (const h of lookupExported(index, tm, name, new Set())) {
        hits.push({ target: h.target, via: [imp.providerId, ...h.via] });
      }
    }
  }
  // A name found through a resolved import is not attributed to unresolved wildcard imports too.
  return { hits, unresolved: hits.length > 0 ? [] : unresolved };
}

function resolveQualified(index: QuintIndex, m: QuintModule, qual: string, name: string): Resolution {
  const hits: Hit[] = [];
  const unresolved: string[] = [];
  let matched = false;
  for (const imp of m.imports) {
    if (imp.alias !== qual) continue;
    matched = true;
    const mods = resolveImportModule(index, m, imp);
    if (mods.length === 0) {
      unresolved.push(`${UNRESOLVED_PREFIX}${imp.moduleName}#${name}`);
      continue;
    }
    for (const tm of mods) {
      const found = lookupExported(index, tm, name, new Set());
      if (found.length === 0) unresolved.push(`${UNRESOLVED_PREFIX}${imp.moduleName}#${name}`);
      for (const h of found) hits.push({ target: h.target, via: [imp.providerId, ...h.via] });
    }
  }
  // `N::x` where `N` comes from an imported module's `export M as N`.
  if (!matched) {
    for (const imp of m.imports) {
      if (imp.alias !== null || !imp.wildcard) continue;
      for (const tm of resolveImportModule(index, m, imp)) {
        for (const h of lookupQualifiedExported(index, tm, qual, name, new Set())) {
          hits.push({ target: h.target, via: [imp.providerId, ...h.via] });
        }
      }
    }
  }
  return { hits, unresolved };
}

// ── Lexical scopes ───────────────────────────────────────────────────────────

const KEYWORDS = new Set([
  "module",
  "import",
  "export",
  "from",
  "as",
  "const",
  "var",
  "type",
  "val",
  "def",
  "pure",
  "action",
  "temporal",
  "run",
  "nondet",
  "assume",
  "if",
  "else",
  "match",
  "and",
  "or",
  "not",
  "iff",
  "implies",
  "all",
  "any",
  "true",
  "false",
  "_",
]);

/** Quint builtin operators/types (used only to suppress `Unresolved` noise). */
export const QUINT_BUILTINS: ReadonlySet<string> = new Set([
  "int", "str", "bool", "Set", "List", "Map", "Tup", "Rec", "Nat", "Int", "Bool",
  "eq", "neq", "iff", "implies", "not", "and", "or", "exists", "forall", "in", "contains",
  "union", "intersect", "exclude", "subseteq", "filter", "map", "fold", "powerset", "flatten",
  "allLists", "allListsUpTo", "chooseSome", "oneOf", "isFinite", "size", "get", "keys", "mapBy",
  "setToMap", "setOfMaps", "set", "setBy", "put", "with", "fields", "item", "tuples", "append",
  "concat", "head", "tail", "length", "nth", "indices", "replaceAt", "slice", "range", "select",
  "foldl", "foldr", "to", "always", "eventually", "next", "orKeep", "mustChange", "enabled",
  "weakFair", "strongFair", "assert", "actionAll", "actionAny", "ite", "then", "expect", "reps",
  "fail", "iadd", "isub", "imul", "idiv", "imod", "ipow", "ilt", "igt", "ilte", "igte",
  "iuminus", "Some", "None", "variant", "matchVariant", "label", "unionMatch",
]);

interface Binder {
  name: string;
  from: number;
  to: number;
}

const LOCAL_DEF_KW = new Set(["val", "def", "nondet", "action", "temporal"]);

/** True when the `{` at `o` opens a `match` arm block. */
function isMatchBrace(tokens: readonly QuintToken[], encl: readonly number[], o: number): boolean {
  const depth = encl[o];
  for (let k = o - 1; k >= 0; k--) {
    if (encl[k] !== depth) continue;
    const t = tokens[k]?.text ?? "";
    if (t === "match") return true;
    if (t === "=" || t === "," || t === "=>" || t === "else" || t === "{" || t === "(" || t === "[") return false;
    if (LOCAL_DEF_KW.has(t)) return false;
  }
  return false;
}

function lexicalBinders(tokens: readonly QuintToken[], decl: QuintDecl | null): { binders: Binder[]; binderAt: Set<number> } {
  const { closeOf, openOf, encl } = quintBrackets(tokens);
  const n = tokens.length;
  const binders: Binder[] = [];
  const binderAt = new Set<number>();
  const groupEnd = (i: number): number => {
    const o = encl[i] ?? -1;
    return o === -1 ? n : (closeOf.get(o) ?? n);
  };
  const bind = (idx: number, from: number, to: number): void => {
    const t = tokens[idx];
    if (t?.kind !== "ident") return;
    binderAt.add(idx);
    binders.push({ name: t.text, from, to });
  };
  const nextSiblingKw = (from: number, o: number, end: number): number => {
    for (let k = from; k < end; k++) if (encl[k] === o && LOCAL_DEF_KW.has(tokens[k]?.text ?? "")) return k;
    return end;
  };

  // Top-level declaration: its own name, type parameters and parameters scope over everything.
  const headerEnd = decl?.headerEnd ?? 0;
  if (decl !== null) {
    if (decl.nameIndex >= 0) binderAt.add(decl.nameIndex);
    for (const i of decl.typeParamIndexes) bind(i, 0, n);
    for (const p of decl.params ?? []) bind(p.nameIndex, 0, n);
  }

  for (let j = Math.max(0, headerEnd); j < n; j++) {
    const t = tokens[j];
    if (t === undefined) continue;

    // Local definitions: `val x = ...`, `def f(p) = ...`, `nondet x = ...`.
    if (t.kind === "ident" && LOCAL_DEF_KW.has(t.text) && tokens[j + 1]?.kind === "ident") {
      const o = encl[j] ?? -1;
      const end = groupEnd(j);
      bind(j + 1, j + 2, end);
      let k = j + 2;
      const paramsEnd = nextSiblingKw(j + 2, o, end);
      if (tokens[k]?.text === "[") {
        const c = closeOf.get(k) ?? n;
        for (let q = k + 1; q < c; q++) if (tokens[q]?.kind === "ident" && encl[q] === k) bind(q, k, paramsEnd);
        k = c + 1;
      }
      if (tokens[k]?.text === "(") {
        const c = closeOf.get(k) ?? n;
        for (const [s] of splitTopLevel(tokens, k + 1, c)) bind(s, k, paramsEnd);
      }
      continue;
    }

    if (t.text !== "=>" || t.kind !== "punct") continue;
    const o = encl[j] ?? -1;
    if (o !== -1 && tokens[o]?.text === "{" && isMatchBrace(tokens, encl, o)) {
      // Match arm `| Ctor(x) => body`: pattern variables scope over the arm body.
      let ps = o + 1;
      for (let k = j - 1; k > o; k--) {
        if (encl[k] === o && tokens[k]?.text === "|") {
          ps = k + 1;
          break;
        }
      }
      let armEnd = closeOf.get(o) ?? n;
      for (let k = j + 1; k < armEnd; k++) {
        if (encl[k] === o && tokens[k]?.text === "|") {
          armEnd = k;
          break;
        }
      }
      for (let k = ps + 1; k < j; k++) if (encl[k] !== o) bind(k, j + 1, armEnd);
      continue;
    }
    // Lambda `x => e` / `(x, y) => e` / `((a, b)) => e`: body runs to the next sibling comma.
    let bodyEnd = groupEnd(j);
    for (let k = j + 1; k < bodyEnd; k++) {
      if (encl[k] === o && tokens[k]?.text === ",") {
        bodyEnd = k;
        break;
      }
    }
    const prev = tokens[j - 1];
    if (prev?.kind === "ident") bind(j - 1, j + 1, bodyEnd);
    else if (prev?.text === ")") {
      const op = openOf.get(j - 1) ?? j - 1;
      for (let k = op + 1; k < j - 1; k++) {
        if (tokens[k]?.kind === "ident" && tokens[k - 1]?.text !== ":") bind(k, j + 1, bodyEnd);
      }
    }
  }
  return { binders, binderAt };
}

// ── Reference extraction ─────────────────────────────────────────────────────

export interface QuintRefsResult {
  /** Resolved edges, sorted by (`to`, `kind`), deduplicated. Includes `Unresolved` edges. */
  edges: QuintEdge[];
  /** Names used but found nowhere (builtins excluded); left to the checker to report. */
  unknownNames: string[];
}

function edgeKindFor(t: Target): QuintEdgeKind {
  switch (t.kind) {
    case "callable":
      return "Calls";
    case "type":
      return "TypeRef";
    case "constructor":
      return "Instantiates";
    default:
      return "References";
  }
}

function sortEdges(edges: Map<string, QuintEdge>): QuintEdge[] {
  return Array.from(edges.values()).sort((a, b) =>
    a.to < b.to ? -1 : a.to > b.to ? 1 : a.kind < b.kind ? -1 : a.kind > b.kind ? 1 : 0,
  );
}

/**
 * Extract the outgoing edges of one symbol against `snapshot` (pass a prebuilt `index` when
 * extracting many symbols). Unknown symbol ids yield no edges.
 */
export function extractRefs(snapshot: QuintSnapshotLike, symbolId: string, index?: QuintIndex): QuintRefsResult {
  const idx = index ?? buildQuintIndex(snapshot);
  const sym = snapshot.symbols[symbolId];
  const m = idx.moduleOf.get(symbolId);
  if (sym === undefined || !sym.alive || m === undefined) return { edges: [], unknownNames: [] };
  const tokens = tokenizeQuint(sym.body);
  const decl = parseQuintDeclTokens(tokens);
  const kind = declKindOf(sym, decl);
  const edges = new Map<string, QuintEdge>();
  const unknown = new Set<string>();
  const add = (to: string, k: QuintEdgeKind): void => {
    if (to === symbolId) return;
    const key = `${to}\0${k}`;
    if (!edges.has(key)) edges.set(key, { to, kind: k });
  };
  const addResolution = (r: Resolution, name: string): void => {
    for (const h of r.hits) {
      add(h.target.id, edgeKindFor(h.target));
      for (const v of h.via) add(v, "References");
    }
    for (const u of r.unresolved) add(u, "Unresolved");
    if (r.hits.length === 0 && r.unresolved.length === 0 && !QUINT_BUILTINS.has(name)) unknown.add(name);
  };

  if (IMPORT_KINDS.has(kind) || IMPORT_KINDS.has(sym.kind)) {
    extractImportRefs(idx, m, tokens, symbolId, add, addResolution);
    return { edges: sortEdges(edges), unknownNames: Array.from(unknown).sort() };
  }
  if (kind === "module") return { edges: [], unknownNames: [] };

  scanExpression(idx, m, tokens, decl, 0, tokens.length, addResolution);
  return { edges: sortEdges(edges), unknownNames: Array.from(unknown).sort() };
}

function scanExpression(
  idx: QuintIndex,
  m: QuintModule,
  tokens: readonly QuintToken[],
  decl: QuintDecl | null,
  from: number,
  to: number,
  addResolution: (r: Resolution, name: string) => void,
): void {
  const { binders, binderAt } = lexicalBinders(tokens, decl);
  const isLocal = (name: string, at: number): boolean =>
    binders.some((b) => b.name === name && b.from <= at && at < b.to);
  for (let i = from; i < to; i++) {
    const t = tokens[i];
    if (t === undefined || t.kind !== "ident" || binderAt.has(i) || KEYWORDS.has(t.text)) continue;
    const prev = tokens[i - 1]?.text;
    const next = tokens[i + 1]?.text;
    if (next === "::") {
      const member = tokens[i + 2];
      if (member?.kind === "ident") {
        addResolution(resolveQualified(idx, m, t.text, member.text), member.text);
      }
      i += 2;
      continue;
    }
    if (prev === ".") {
      // `e.f(args)` is UFCS for `f(e, args)`; bare `e.f` is record field access.
      if (next !== "(" || isLocal(t.text, i)) continue;
      addResolution(resolveName(idx, m, t.text), t.text);
      continue;
    }
    if (next === ":" && prev !== ":") continue; // record label / annotated binder
    if (isLocal(t.text, i)) continue;
    addResolution(resolveName(idx, m, t.text), t.text);
  }
}

function extractImportRefs(
  idx: QuintIndex,
  m: QuintModule,
  tokens: readonly QuintToken[],
  symbolId: string,
  add: (to: string, k: QuintEdgeKind) => void,
  addResolution: (r: Resolution, name: string) => void,
): void {
  const imp = parseImportTokens(tokens, symbolId);
  if (imp === null) return;
  const mods = resolveImportModule(idx, m, imp);
  if (mods.length === 0) {
    add(`${UNRESOLVED_PREFIX}${imp.moduleName}`, "Unresolved");
    return;
  }
  for (const tm of mods) {
    if (tm.moduleId !== null) add(tm.moduleId, "References");
    for (const name of [...imp.names, ...imp.instanceConsts]) {
      const found = lookupExported(idx, tm, name, new Set());
      if (found.length === 0) add(`${UNRESOLVED_PREFIX}${imp.moduleName}#${name}`, "Unresolved");
      for (const h of found) {
        add(h.target.id, "References");
        for (const v of h.via) add(v, "References");
      }
    }
  }
  // Instance arguments `M(c = expr)`: `expr` is resolved in the importing module.
  if (tokens[2]?.text === "(") {
    const { closeOf } = quintBrackets(tokens);
    const close = closeOf.get(2) ?? tokens.length;
    for (const [s, e] of splitTopLevel(tokens, 3, close)) {
      const valueFrom = tokens[s + 1]?.text === "=" ? s + 2 : s;
      scanExpression(idx, m, tokens, null, valueFrom, e, addResolution);
    }
  }
}

/** Extract edges for every alive symbol at once (shares one index). */
export function extractAllRefs(snapshot: QuintSnapshotLike): Map<string, QuintRefsResult> {
  const index = buildQuintIndex(snapshot);
  const out = new Map<string, QuintRefsResult>();
  const ids = Object.keys(snapshot.symbols).sort();
  for (const id of ids) {
    if (snapshot.symbols[id]?.alive) out.set(id, extractRefs(snapshot, id, index));
  }
  return out;
}

// ── Reverse impact ───────────────────────────────────────────────────────────

export interface ComputeImpactedOptions {
  /** Follow dependents of dependents (default: false, direct dependents only). */
  transitive?: boolean;
  /**
   * Re-extract edges from bodies instead of trusting stored `refs` (default: false; symbols
   * without a stored `refs` array are always re-extracted).
   */
  recompute?: boolean;
}

/**
 * Symbols whose meaning depends on `target`: alive symbols with a resolved (non-`Unresolved`)
 * edge to it, plus its structural children (`parent_id`, e.g. module members). Sorted, without
 * `target` itself.
 */
export function computeImpacted(
  snapshot: QuintSnapshotLike,
  target: string,
  opts: ComputeImpactedOptions = {},
): string[] {
  let index: QuintIndex | undefined;
  const edgesOf = (s: QuintSymbolLike): readonly QuintEdge[] => {
    if (s.refs !== undefined && !opts.recompute) return s.refs;
    index ??= buildQuintIndex(snapshot);
    return extractRefs(snapshot, s.symbol_id, index).edges;
  };
  const reverse = new Map<string, Set<string>>();
  const alive = Object.values(snapshot.symbols).filter((s) => s.alive);
  for (const s of alive) {
    for (const e of edgesOf(s)) {
      if (e.kind === "Unresolved") continue;
      let set = reverse.get(e.to);
      if (set === undefined) reverse.set(e.to, (set = new Set()));
      set.add(s.symbol_id);
    }
    if (s.parent_id !== null) {
      let set = reverse.get(s.parent_id);
      if (set === undefined) reverse.set(s.parent_id, (set = new Set()));
      set.add(s.symbol_id);
    }
  }
  const out = new Set<string>();
  const queue = [target];
  while (queue.length > 0) {
    const cur = queue.shift() ?? "";
    for (const dep of reverse.get(cur) ?? []) {
      if (dep === target || out.has(dep)) continue;
      out.add(dep);
      if (opts.transitive) queue.push(dep);
    }
  }
  return Array.from(out).sort();
}
