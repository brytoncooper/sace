/**
 * Quint contract canonicalization and compatibility classification (issue #9, §2 "contract").
 *
 * A contract is the part of a declaration that other declarations depend on:
 *
 * - `def` / `pure def` / `action` / `val` / `pure val` / `temporal`: qualifier, name, type
 *   parameters, parameter list and explicit type annotation. When every type is written out the
 *   body is NOT part of the contract, so proof/logic edits inside the body keep the hash stable.
 *   When a type is left to inference the canonical body is folded in (sound: a body edit could
 *   change the inferred type), and `classifyCompat` answers `Unknown` instead of `Breaking`.
 *   `action` and `temporal` always return `bool`, so their return annotation is implied.
 * - `type` / `const` / `var` / `assume` / `import` / `export`: the full canonical declaration.
 * - `run`: an isolated leaf (`run <name>`), so independent witness tests never conflict.
 * - `module`: `module <Name>` (members are separate symbols).
 *
 * Canonical text is produced from tokens (comments dropped, whitespace normalized), so the
 * surface is itself valid Quint header text and canonicalization is idempotent.
 */

import crypto from "node:crypto";

export const QUINT_LANGUAGE = "quint";

export type QuintDeclKind =
  | "module"
  | "type"
  | "const"
  | "assume"
  | "var"
  | "pure_val"
  | "pure_def"
  | "val"
  | "def"
  | "action"
  | "temporal"
  | "run"
  | "import"
  | "export";

export type QuintCompatClass = "Identical" | "Compatible" | "Breaking" | "Unknown";

/** Wire-compatible with `Contract` in `crates/sace-model/src/lib.rs`. */
export interface QuintContract {
  contract_hash: string;
  language: string;
  surface: string;
}

// ── Lexer ────────────────────────────────────────────────────────────────────

export type QuintTokenKind = "ident" | "number" | "string" | "punct";

export interface QuintToken {
  kind: QuintTokenKind;
  text: string;
  /** Byte-agnostic UTF-16 offsets into the source string. */
  start: number;
  end: number;
}

const MULTI_PUNCT: readonly string[] = ["...", "::", "=>", "->", "==", "!=", "<=", ">=", "&&", "||"];

/** Tokenize Quint source. Comments (`//`, `///`, `/* *\/`) and whitespace are dropped. */
export function tokenizeQuint(src: string): QuintToken[] {
  const out: QuintToken[] = [];
  let i = 0;
  const n = src.length;
  while (i < n) {
    const c = src[i] ?? "";
    if (c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f" || c === "\v") {
      i++;
      continue;
    }
    if (c === "/" && src[i + 1] === "/") {
      while (i < n && src[i] !== "\n") i++;
      continue;
    }
    if (c === "/" && src[i + 1] === "*") {
      const close = src.indexOf("*/", i + 2);
      i = close === -1 ? n : close + 2;
      continue;
    }
    const start = i;
    if (c === '"') {
      i++;
      while (i < n && src[i] !== '"') {
        if (src[i] === "\\") i++;
        i++;
      }
      i = Math.min(n, i + 1);
      out.push({ kind: "string", text: src.slice(start, i), start, end: i });
      continue;
    }
    if (/[A-Za-z_]/.test(c)) {
      while (i < n && /[A-Za-z0-9_]/.test(src[i] ?? "")) i++;
      out.push({ kind: "ident", text: src.slice(start, i), start, end: i });
      continue;
    }
    if (/[0-9]/.test(c)) {
      while (i < n && /[0-9A-Za-z_]/.test(src[i] ?? "")) i++;
      out.push({ kind: "number", text: src.slice(start, i), start, end: i });
      continue;
    }
    const multi = MULTI_PUNCT.find((p) => src.startsWith(p, i));
    const text = multi ?? c;
    i += text.length;
    out.push({ kind: "punct", text, start, end: i });
  }
  return out;
}

const NO_SPACE_BEFORE = new Set([",", ")", "]", "}", ":", ".", "::", "'", ";"]);
const NO_SPACE_AFTER = new Set(["(", "[", "{", ".", "::", "..."]);

/** Deterministic, whitespace-insensitive rendering of a token run. Re-lexing it is lossless. */
export function joinQuintTokens(tokens: readonly QuintToken[]): string {
  let out = "";
  let prev: QuintToken | undefined;
  for (const t of tokens) {
    if (prev !== undefined) {
      // Application / indexing binds tightly: `f(x)`, `Set[a]`, `g(x)(y)`.
      const applied =
        (t.text === "(" || t.text === "[") &&
        (prev.kind === "ident" || prev.text === ")" || prev.text === "]");
      const tight = applied || NO_SPACE_BEFORE.has(t.text) || NO_SPACE_AFTER.has(prev.text);
      // Never glue two word-like tokens together (`a` `b` -> `ab` would re-lex differently).
      const wordy = (x: QuintToken): boolean => x.kind === "ident" || x.kind === "number";
      if (!tight || (wordy(prev) && wordy(t))) out += " ";
    }
    out += t.text;
    prev = t;
  }
  return out;
}

/** Canonical text of arbitrary Quint source: comments dropped, whitespace normalized. */
export function canonicalQuintText(src: string): string {
  return joinQuintTokens(tokenizeQuint(src));
}

// ── Bracket structure ────────────────────────────────────────────────────────

const OPENERS: Readonly<Record<string, string>> = { "(": ")", "[": "]", "{": "}" };
const CLOSERS = new Set([")", "]", "}"]);

/** Bracket structure of a token run (unbalanced brackets are tolerated). */
export interface QuintBrackets {
  /** For an opener: index of its matching closer (or `tokens.length` if unclosed). */
  closeOf: Map<number, number>;
  /** For a closer: index of its matching opener. */
  openOf: Map<number, number>;
  /** Innermost enclosing opener index for every token (-1 at top level). */
  encl: number[];
}

export function quintBrackets(tokens: readonly QuintToken[]): QuintBrackets {
  const closeOf = new Map<number, number>();
  const openOf = new Map<number, number>();
  const encl: number[] = new Array<number>(tokens.length).fill(-1);
  const stack: number[] = [];
  tokens.forEach((t, i) => {
    encl[i] = stack.length > 0 ? (stack[stack.length - 1] ?? -1) : -1;
    if (t.kind !== "punct") return;
    if (OPENERS[t.text] !== undefined) {
      stack.push(i);
    } else if (CLOSERS.has(t.text)) {
      // Pop to the nearest matching opener; tolerate stray closers.
      for (let s = stack.length - 1; s >= 0; s--) {
        const o = stack[s] ?? -1;
        if (OPENERS[tokens[o]?.text ?? ""] === t.text) {
          closeOf.set(o, i);
          openOf.set(i, o);
          stack.length = s;
          encl[i] = stack.length > 0 ? (stack[stack.length - 1] ?? -1) : -1;
          break;
        }
      }
    }
  });
  for (const o of stack) closeOf.set(o, tokens.length);
  return { closeOf, openOf, encl };
}

/** Split `[from, to)` at depth-0 commas (relative to `from`). Returns `[start, end)` ranges. */
export function splitTopLevel(
  tokens: readonly QuintToken[],
  from: number,
  to: number,
  sep = ",",
): Array<[number, number]> {
  const out: Array<[number, number]> = [];
  let depth = 0;
  let segStart = from;
  for (let i = from; i < to; i++) {
    const t = tokens[i];
    if (t === undefined) break;
    if (t.kind === "punct" && OPENERS[t.text] !== undefined) depth++;
    else if (t.kind === "punct" && CLOSERS.has(t.text)) depth--;
    else if (depth === 0 && t.text === sep && t.kind === "punct") {
      out.push([segStart, i]);
      segStart = i + 1;
    }
  }
  if (segStart < to || out.length > 0) out.push([segStart, to]);
  return out.filter(([s, e]) => e > s);
}

// ── Declaration header parser ────────────────────────────────────────────────

export interface QuintParam {
  name: string;
  /** Canonical type text, or `null` when left to inference. */
  type: string | null;
  /** Token index of the parameter name within `QuintDecl.tokens`. */
  nameIndex: number;
}

export interface QuintDecl {
  kind: QuintDeclKind;
  /** Declared name (`_` for anonymous `assume _ = ...`; module name for import/export). */
  name: string;
  tokens: QuintToken[];
  /** Token index of the declared name, or -1 (import/export). */
  nameIndex: number;
  typeParams: string[];
  typeParamIndexes: number[];
  /** `null` when the declaration has no parameter list (`val`, `def f = ...`). */
  params: QuintParam[] | null;
  /** Canonical explicit type annotation (or implied `bool` for action/temporal), else `null`. */
  returnType: string | null;
  /** Token index range of the body after `=` (`[bodyStart, tokens.length)`), or -1. */
  bodyStart: number;
  /** Index of the first token after the header (`=` or end); header tokens are `[0, headerEnd)`. */
  headerEnd: number;
}

const DEF_LIKE: ReadonlySet<QuintDeclKind> = new Set<QuintDeclKind>([
  "pure_val",
  "pure_def",
  "val",
  "def",
  "action",
  "temporal",
]);

function kindKeyword(kind: QuintDeclKind): string {
  switch (kind) {
    case "pure_val":
      return "pure val";
    case "pure_def":
      return "pure def";
    default:
      return kind;
  }
}

/** Find the first depth-0 token with text `text` in `[from, to)`. */
function findTopLevel(tokens: readonly QuintToken[], from: number, to: number, text: string): number {
  let depth = 0;
  for (let i = from; i < to; i++) {
    const t = tokens[i];
    if (t === undefined) break;
    if (t.kind === "punct" && OPENERS[t.text] !== undefined) depth++;
    else if (t.kind === "punct" && CLOSERS.has(t.text)) depth--;
    else if (depth === 0 && t.text === text && t.kind === "punct") return i;
  }
  return -1;
}

function matchingClose(tokens: readonly QuintToken[], open: number): number {
  const want = OPENERS[tokens[open]?.text ?? ""];
  if (want === undefined) return -1;
  let depth = 0;
  for (let i = open; i < tokens.length; i++) {
    const t = tokens[i];
    if (t === undefined || t.kind !== "punct") continue;
    if (OPENERS[t.text] !== undefined) depth++;
    else if (CLOSERS.has(t.text)) {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

/**
 * Parse the header of ONE top-level Quint declaration (leading doc comments allowed).
 * Returns `null` when the text does not start with a recognised declaration keyword.
 */
export function parseQuintDecl(src: string): QuintDecl | null {
  return parseQuintDeclTokens(tokenizeQuint(src));
}

export function parseQuintDeclTokens(input: readonly QuintToken[]): QuintDecl | null {
  const tokens = [...input];
  while (tokens.length > 0 && tokens[tokens.length - 1]?.text === ";") tokens.pop();
  const t0 = tokens[0]?.text;
  const t1 = tokens[1]?.text;
  let kind: QuintDeclKind;
  let k = 1;
  if (t0 === "pure" && t1 === "def") [kind, k] = ["pure_def", 2];
  else if (t0 === "pure" && t1 === "val") [kind, k] = ["pure_val", 2];
  else if (
    t0 === "def" ||
    t0 === "val" ||
    t0 === "action" ||
    t0 === "temporal" ||
    t0 === "run" ||
    t0 === "type" ||
    t0 === "const" ||
    t0 === "var" ||
    t0 === "assume" ||
    t0 === "module" ||
    t0 === "import" ||
    t0 === "export"
  )
    kind = t0;
  else return null;

  const base: QuintDecl = {
    kind,
    name: "",
    tokens,
    nameIndex: -1,
    typeParams: [],
    typeParamIndexes: [],
    params: null,
    returnType: null,
    bodyStart: -1,
    headerEnd: tokens.length,
  };

  if (kind === "import" || kind === "export") {
    base.name = tokens[1]?.text ?? "";
    return base;
  }

  const nameTok = tokens[k];
  if (nameTok === undefined || nameTok.kind !== "ident") return null;
  base.name = nameTok.text;
  base.nameIndex = k;
  let i = k + 1;

  if (kind === "module") {
    base.headerEnd = i;
    return base;
  }

  // Type parameters: `def f[a, b](...)`, `type T[a] = ...`.
  if (tokens[i]?.text === "[") {
    const close = matchingClose(tokens, i);
    if (close === -1) return null;
    for (const [s, e] of splitTopLevel(tokens, i + 1, close)) {
      if (e - s === 1 && tokens[s]?.kind === "ident") {
        base.typeParams.push(tokens[s]?.text ?? "");
        base.typeParamIndexes.push(s);
      }
    }
    i = close + 1;
  }

  // Parameter list.
  if (tokens[i]?.text === "(" && (DEF_LIKE.has(kind) || kind === "run")) {
    const close = matchingClose(tokens, i);
    if (close === -1) return null;
    base.params = [];
    for (const [s, e] of splitTopLevel(tokens, i + 1, close)) {
      const nm = tokens[s];
      if (nm === undefined) continue;
      const hasType = tokens[s + 1]?.text === ":";
      base.params.push({
        name: nm.text,
        type: hasType ? joinQuintTokens(tokens.slice(s + 2, e)) : null,
        nameIndex: s,
      });
    }
    i = close + 1;
  }

  // Annotation `: T` up to the depth-0 `=` (type/assume have none).
  const eq = findTopLevel(tokens, i, tokens.length, "=");
  base.headerEnd = eq === -1 ? tokens.length : eq;
  if (tokens[i]?.text === ":") {
    base.returnType = joinQuintTokens(tokens.slice(i + 1, base.headerEnd)) || null;
  }
  if ((kind === "action" || kind === "temporal") && base.returnType === null) base.returnType = "bool";
  base.bodyStart = eq === -1 ? -1 : eq + 1;
  return base;
}

// ── Contracts ────────────────────────────────────────────────────────────────

/** True when every type of a def-like declaration is written out (body is not in the contract). */
export function isExplicitlyTyped(decl: QuintDecl): boolean {
  if (!DEF_LIKE.has(decl.kind)) return true;
  if (decl.returnType === null) return false;
  return (decl.params ?? []).every((p) => p.type !== null);
}

function headerSurface(decl: QuintDecl): string {
  const tp = decl.typeParams.length > 0 ? `[${decl.typeParams.join(", ")}]` : "";
  const ps =
    decl.params === null
      ? ""
      : `(${decl.params.map((p) => (p.type === null ? p.name : `${p.name}: ${p.type}`)).join(", ")})`;
  const rt = decl.returnType === null ? "" : `: ${decl.returnType}`;
  return `${kindKeyword(decl.kind)} ${decl.name}${tp}${ps}${rt}`;
}

/**
 * Canonical contract surface of one Quint declaration (see module doc). Unrecognised text
 * falls back to its full canonical form, which is always sound.
 */
export function canonicalContractSurface(src: string): string {
  const decl = parseQuintDecl(src);
  if (decl === null) return canonicalQuintText(src);
  return surfaceOfDecl(decl);
}

export function surfaceOfDecl(decl: QuintDecl): string {
  switch (decl.kind) {
    case "run":
      return `run ${decl.name}`;
    case "module":
      return `module ${decl.name}`;
    case "type":
    case "const":
    case "var":
    case "assume":
    case "import":
    case "export":
      return joinQuintTokens(decl.tokens);
    default: {
      const head = headerSurface(decl);
      if (isExplicitlyTyped(decl)) return head;
      const body = decl.bodyStart === -1 ? "" : joinQuintTokens(decl.tokens.slice(decl.bodyStart));
      return `${head} = ${body}`;
    }
  }
}

export function contractHash(surface: string): string {
  return crypto.createHash("sha256").update(`${QUINT_LANGUAGE}\0${surface}`, "utf8").digest("hex");
}

/** Contract of one Quint declaration's source text. */
export function extractContract(src: string): QuintContract {
  const surface = canonicalContractSurface(src);
  return { contract_hash: contractHash(surface), language: QUINT_LANGUAGE, surface };
}

// ── Compatibility ────────────────────────────────────────────────────────────

/** Rename type variables positionally (`t0`, `t1`, ...) so alpha-equivalent types compare equal. */
function alphaNormalize(text: string, typeParams: readonly string[]): string {
  if (typeParams.length === 0) return text;
  const ren = new Map(typeParams.map((p, idx) => [p, `\u0000t${idx}`]));
  const toks = tokenizeQuint(text).map((t) =>
    t.kind === "ident" && ren.has(t.text) ? { ...t, text: ren.get(t.text) ?? t.text } : t,
  );
  return joinQuintTokens(toks);
}

/** Positional shape: types only (param names erased), type variables alpha-normalized. */
function defShape(decl: QuintDecl): string {
  const tp = decl.typeParams;
  const ps =
    decl.params === null
      ? "-"
      : decl.params.map((p) => (p.type === null ? "?" : alphaNormalize(p.type, tp))).join(",");
  const rt = decl.returnType === null ? "?" : alphaNormalize(decl.returnType, tp);
  return `${tp.length}|${ps}|${rt}`;
}

function typeShape(decl: QuintDecl): string {
  const body = decl.bodyStart === -1 ? "" : joinQuintTokens(decl.tokens.slice(decl.bodyStart));
  return `${decl.typeParams.length}|${alphaNormalize(body, decl.typeParams)}`;
}

/** Callers of the old qualifier keep type/mode-checking against the new one. */
function qualifierCompat(oldK: QuintDeclKind, newK: QuintDeclKind): "same" | "widened" | "breaking" {
  if (oldK === newK) return "same";
  // Strengthening purity is safe for callers; weakening it is not.
  if ((oldK === "def" && newK === "pure_def") || (oldK === "val" && newK === "pure_val")) return "widened";
  return "breaking";
}

export type ContractLike = Pick<QuintContract, "contract_hash" | "surface">;

/**
 * Classify a contract change for callers:
 * - `Identical`: same hash.
 * - `Compatible`: only parameter names, type-variable names or purity strengthening changed.
 * - `Unknown`: an inferred type is involved and its body changed (the type may or may not differ).
 * - `Breaking`: anything else (name, arity, explicit types, mode weakening, type/const/var change).
 */
export function classifyCompat(oldC: ContractLike, newC: ContractLike): QuintCompatClass {
  if (oldC.contract_hash === newC.contract_hash) return "Identical";
  if (oldC.surface === newC.surface) return "Identical";
  const a = parseQuintDecl(oldC.surface);
  const b = parseQuintDecl(newC.surface);
  if (a === null || b === null) return "Unknown";
  if (a.name !== b.name) return "Breaking";
  if (a.kind === "run" && b.kind === "run") return "Identical";

  if (DEF_LIKE.has(a.kind) && DEF_LIKE.has(b.kind)) {
    const q = qualifierCompat(a.kind, b.kind);
    if (q === "breaking") return "Breaking";
    const aTyped = isExplicitlyTyped(a);
    const bTyped = isExplicitlyTyped(b);
    if ((a.params === null) !== (b.params === null)) return "Breaking";
    if ((a.params?.length ?? 0) !== (b.params?.length ?? 0)) return "Breaking";
    if (aTyped && bTyped) return defShape(a) === defShape(b) ? "Compatible" : "Breaking";
    // Inference involved: explicit slots that disagree are still a definite break.
    const conflict = (x: string | null, y: string | null): boolean => x !== null && y !== null && x !== y;
    const aTp = a.typeParams;
    const bTp = b.typeParams;
    const norm = (t: string | null, tp: readonly string[]): string | null =>
      t === null ? null : alphaNormalize(t, tp);
    if (conflict(norm(a.returnType, aTp), norm(b.returnType, bTp))) return "Breaking";
    const pa = a.params ?? [];
    const pb = b.params ?? [];
    for (let i = 0; i < pa.length; i++) {
      if (conflict(norm(pa[i]?.type ?? null, aTp), norm(pb[i]?.type ?? null, bTp))) return "Breaking";
    }
    return "Unknown";
  }

  if (a.kind !== b.kind) return "Breaking";
  if (a.kind === "type") return typeShape(a) === typeShape(b) ? "Compatible" : "Breaking";
  return "Breaking";
}
