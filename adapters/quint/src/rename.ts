/**
 * Token-aware Quint lexer and identifier rewriter for the SACE Quint adapter (issue #9).
 *
 * `lexQuint` splits Quint source into a lossless token stream (every byte belongs to exactly one
 * token, so `tokens.map(t => t.text).join("") === source`). `renameSymbolBody` uses it to rewrite
 * references to one declaration inside a symbol body while leaving comments (`//`, `///`,
 * `/* *\/`), string literals, record field names, `.field` accesses and longer identifiers
 * untouched, and skipping regions where a nested binder (operator parameter, lambda / match
 * pattern variable, `val` / `def` / `nondet` let binding) shadows the renamed name.
 */

export type QuintTokenKind =
  | "ident"
  | "number"
  | "string"
  | "punct"
  | "comment"
  | "doc"
  | "ws"
  | "newline";

export interface QuintToken {
  kind: QuintTokenKind;
  /** UTF-16 offset of the first character (JavaScript string index). */
  start: number;
  /** UTF-16 offset one past the last character. */
  end: number;
  text: string;
}

const MULTI_CHAR_PUNCT: readonly string[] = ["...", "::", "=>", "->", "==", "!=", "<=", ">=", "&&", "||"];

function isIdentStart(ch: string): boolean {
  return (ch >= "a" && ch <= "z") || (ch >= "A" && ch <= "Z") || ch === "_";
}

function isIdentPart(ch: string): boolean {
  return isIdentStart(ch) || (ch >= "0" && ch <= "9");
}

function isDigit(ch: string): boolean {
  return ch >= "0" && ch <= "9";
}

/**
 * Lossless Quint lexer. Never throws: unterminated strings stop at the end of their line and
 * unterminated block comments run to the end of input, so callers always get a full cover.
 */
export function lexQuint(src: string): QuintToken[] {
  const out: QuintToken[] = [];
  const n = src.length;
  let i = 0;
  const push = (kind: QuintTokenKind, end: number): void => {
    out.push({ kind, start: i, end, text: src.slice(i, end) });
    i = end;
  };
  while (i < n) {
    const ch = src[i] as string;
    if (ch === "\n") {
      push("newline", i + 1);
      continue;
    }
    if (ch === "\r" && src[i + 1] === "\n") {
      push("newline", i + 2);
      continue;
    }
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\f" || ch === "\v") {
      let j = i + 1;
      while (j < n) {
        const c = src[j] as string;
        if (c === " " || c === "\t" || c === "\f" || c === "\v" || (c === "\r" && src[j + 1] !== "\n")) j++;
        else break;
      }
      push("ws", j);
      continue;
    }
    if (ch === "/" && src[i + 1] === "/") {
      let j = i + 2;
      while (j < n && src[j] !== "\n" && !(src[j] === "\r" && src[j + 1] === "\n")) j++;
      push(src[i + 2] === "/" ? "doc" : "comment", j);
      continue;
    }
    if (ch === "/" && src[i + 1] === "*") {
      const close = src.indexOf("*/", i + 2);
      push("comment", close < 0 ? n : close + 2);
      continue;
    }
    if (ch === '"') {
      let j = i + 1;
      while (j < n) {
        const c = src[j] as string;
        if (c === "\\" && j + 1 < n && src[j + 1] !== "\n") {
          j += 2;
          continue;
        }
        if (c === '"') {
          j++;
          break;
        }
        if (c === "\n") break;
        j++;
      }
      push("string", j);
      continue;
    }
    if (isIdentStart(ch)) {
      let j = i + 1;
      while (j < n && isIdentPart(src[j] as string)) j++;
      push("ident", j);
      continue;
    }
    if (isDigit(ch)) {
      let j = i + 1;
      while (j < n && (isIdentPart(src[j] as string))) j++;
      push("number", j);
      continue;
    }
    const multi = MULTI_CHAR_PUNCT.find((p) => src.startsWith(p, i));
    if (multi !== undefined) {
      push("punct", i + multi.length);
      continue;
    }
    // One UTF-16 unit, or a full surrogate pair so non-BMP characters are never split.
    const code = src.charCodeAt(i);
    push("punct", code >= 0xd800 && code <= 0xdbff && i + 1 < n ? i + 2 : i + 1);
  }
  return out;
}

/** Tokens that carry syntax (everything except whitespace, newlines and comments). */
export function isSignificant(t: QuintToken): boolean {
  return t.kind !== "ws" && t.kind !== "newline" && t.kind !== "comment" && t.kind !== "doc";
}

/** Quint reserved words and built-in type names that can never be used as a declaration name. */
export const QUINT_RESERVED: ReadonlySet<string> = new Set([
  "module",
  "import",
  "export",
  "from",
  "as",
  "const",
  "var",
  "def",
  "val",
  "pure",
  "nondet",
  "action",
  "temporal",
  "run",
  "assume",
  "type",
  "if",
  "else",
  "match",
  "all",
  "any",
  "and",
  "or",
  "iff",
  "implies",
  "true",
  "false",
  "Set",
  "List",
  "Rec",
  "Tup",
  "int",
  "str",
  "bool",
]);

/** `true` when `name` is a single Quint identifier token that is not a reserved word. */
export function isQuintIdentifier(name: string): boolean {
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) return false;
  return !QUINT_RESERVED.has(name);
}

export interface RenameOptions {
  /**
   * Only rewrite qualified references `Q::oldName` whose qualifier is `Q`. When omitted, every
   * `X::oldName` is rewritten.
   */
  qualifier?: string;
}

export interface RenameResult {
  body: string;
  replacements: number;
}

const DECL_KEYWORDS: ReadonlySet<string> = new Set([
  "module",
  "const",
  "var",
  "type",
  "val",
  "def",
  "action",
  "temporal",
  "run",
  "assume",
]);

const OPERATOR_DECLS: ReadonlySet<string> = new Set(["val", "def", "action", "temporal", "run"]);

const LET_KEYWORDS: ReadonlySet<string> = new Set(["val", "def", "nondet"]);

const OPENERS: Readonly<Record<string, string>> = { "(": ")", "[": "]", "{": "}" };
const CLOSERS: ReadonlySet<string> = new Set([")", "]", "}"]);

interface Structure {
  sig: QuintToken[];
  /** Bracket depth of each significant token (openers/closers count at their outer depth). */
  depth: number[];
  /** Index of the matching closer for each opener (or `sig.length` when unbalanced). */
  close: Map<number, number>;
  /** Index of the innermost enclosing opener of each token (`-1` at top level). */
  encl: number[];
}

function structure(tokens: QuintToken[]): Structure {
  const sig = tokens.filter(isSignificant);
  const depth: number[] = [];
  const encl: number[] = [];
  const close = new Map<number, number>();
  const stack: number[] = [];
  sig.forEach((t, i) => {
    if (CLOSERS.has(t.text)) {
      const open = stack.pop();
      if (open !== undefined) close.set(open, i);
    }
    depth.push(stack.length);
    encl.push(stack.length > 0 ? (stack[stack.length - 1] as number) : -1);
    if (OPENERS[t.text] !== undefined) stack.push(i);
  });
  for (const open of stack) close.set(open, sig.length);
  return { sig, depth, close, encl };
}

/**
 * End (exclusive, significant-token index) of the region a binder introduced at `from` scopes
 * over: up to the first `,` / `|` at depth `d`, the closer of the enclosing group, or the end.
 */
function scopeEnd(st: Structure, from: number, d: number, stopAtBar: boolean): number {
  for (let k = from; k < st.sig.length; k++) {
    const dk = st.depth[k] as number;
    const text = (st.sig[k] as QuintToken).text;
    if (dk < d) return k;
    if (dk === d && (text === "," || (stopAtBar && text === "|"))) return k;
  }
  return st.sig.length;
}

/** Identifier binders inside the group opened at `open` (exclusive of type annotations). */
function bindersInGroup(st: Structure, open: number, name: string): number[] {
  const end = st.close.get(open) ?? st.sig.length;
  const found: number[] = [];
  let inType = false;
  for (let k = open + 1; k < end; k++) {
    const t = st.sig[k] as QuintToken;
    const dk = st.depth[k] as number;
    const base = (st.depth[open] as number) + 1;
    if (dk === base && t.text === ":") inType = true;
    else if (dk === base && t.text === ",") inType = false;
    else if (!inType && t.kind === "ident" && t.text === name) found.push(k);
  }
  return found;
}

/**
 * Token-aware rename of the Quint declaration `oldName` -> `newName` inside one symbol body.
 *
 * Rewritten: bare references, the primed form `oldName'`, UFCS calls `x.oldName(...)`, qualified
 * references `M::oldName` (filtered by `options.qualifier`), the module qualifier in
 * `oldName::x`, instance parameters `import M(oldName = ...)`, and — when `isDefinition` — the
 * body's own declaration name. Never rewritten: comments, doc comments, string literals,
 * record field keys (`{ oldName: e }`, `{ oldName: int }`), field accesses `r.oldName`, longer
 * identifiers, and any region where a nested binder named `oldName` shadows the declaration.
 *
 * When `isDefinition` is false and the body itself declares `oldName` (a homonymous declaration
 * in another module), the body is returned unchanged. All untouched bytes are preserved exactly.
 */
export function renameSymbolBody(
  body: string,
  oldName: string,
  newName: string,
  isDefinition: boolean,
  options: RenameOptions = {},
): RenameResult {
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(oldName)) {
    throw new Error(`rename_symbol_body: \`${oldName}\` is not a valid Quint identifier`);
  }
  if (!isQuintIdentifier(newName)) {
    throw new Error(`rename_symbol_body: \`${newName}\` is not a valid Quint identifier`);
  }
  if (oldName === newName || !body.includes(oldName)) return { body, replacements: 0 };

  const tokens = lexQuint(body);
  const st = structure(tokens);
  const { sig } = st;
  const skip = new Set<number>();
  const shadow = (from: number, to: number): void => {
    for (let k = from; k < to; k++) skip.add(k);
  };

  // ── The body's own declaration header ──────────────────────────────────────────────────────
  let head = 0;
  if (sig[head]?.text === "pure") head++;
  const declKw = sig[head]?.text ?? "";
  let declName = -1;
  if (DECL_KEYWORDS.has(declKw) && sig[head + 1]?.kind === "ident") {
    declName = head + 1;
    if ((sig[declName] as QuintToken).text === oldName && !isDefinition) return { body, replacements: 0 };
    // Operator parameters scope over the whole declaration.
    let p = declName + 1;
    if (sig[p]?.text === "[") p = (st.close.get(p) ?? p) + 1;
    if (OPERATOR_DECLS.has(declKw) && sig[p]?.text === "(") {
      if (bindersInGroup(st, p, oldName).length > 0) {
        shadow(0, sig.length);
        skip.delete(declName);
      }
    }
  }

  // ── Nested binders ─────────────────────────────────────────────────────────────────────────
  sig.forEach((t, k) => {
    // Let bindings: `val x = ...`, `def g(y) = ...`, `nondet x = ...`, `pure val/def ...`.
    if (t.kind === "ident" && LET_KEYWORDS.has(t.text) && k !== head && k > declName) {
      const nameIdx = k + 1;
      const nameTok = sig[nameIdx];
      if (nameTok?.kind !== "ident") return;
      const d = st.depth[k] as number;
      const end = scopeEnd(st, k, d, false);
      if (nameTok.text === oldName) shadow(nameIdx, end);
      let p = nameIdx + 1;
      if (sig[p]?.text === "[") p = (st.close.get(p) ?? p) + 1;
      if (sig[p]?.text === "(" && bindersInGroup(st, p, oldName).length > 0) shadow(p, end);
      return;
    }
    // Lambdas `x => e`, `(a, b) => e` and match arms `| C(x) => e`.
    if (t.text !== "=>") return;
    const prev = sig[k - 1];
    if (prev === undefined) return;
    const d = st.depth[k] as number;
    if (prev.kind === "ident") {
      if (prev.text !== oldName) return;
      if (sig[k - 2]?.text === "|") return; // nullary constructor pattern, not a binder
      shadow(k - 1, scopeEnd(st, k, d, true));
      return;
    }
    if (prev.text === ")") {
      let open = -1;
      for (const [o, c] of st.close) if (c === k - 1) open = o;
      if (open < 0) return;
      if (bindersInGroup(st, open, oldName).length === 0) return;
      shadow(open, scopeEnd(st, k, d, true));
    }
  });

  // ── Collect edits ──────────────────────────────────────────────────────────────────────────
  const edits: Array<{ start: number; end: number }> = [];
  sig.forEach((t, k) => {
    if (t.kind !== "ident" || t.text !== oldName || skip.has(k)) return;
    const prev = sig[k - 1];
    const next = sig[k + 1];
    if (prev?.text === ".") {
      // `x.oldName(...)` is a UFCS operator call; `r.oldName` is a record field access.
      if (next?.text !== "(") return;
    }
    if (prev?.text === "::" && options.qualifier !== undefined) {
      if (sig[k - 2]?.text !== options.qualifier) return;
    }
    if (next?.text === ":") {
      const opener = st.encl[k] as number;
      if (opener >= 0 && (sig[opener] as QuintToken).text === "{") return; // record field key
    }
    edits.push({ start: t.start, end: t.end });
  });

  if (edits.length === 0) return { body, replacements: 0 };
  let out = "";
  let last = 0;
  for (const e of edits) {
    out += body.slice(last, e.start) + newName;
    last = e.end;
  }
  out += body.slice(last);
  return { body: out, replacements: edits.length };
}
