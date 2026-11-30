/**
 * Deterministic, lossless projection of Quint containers for the SACE Quint adapter (issue #9).
 *
 * ## Symbol layout
 *
 * One `.qnt` file is one container. Each `module <Name> { ... }` is a symbol of kind `module`;
 * every declaration inside it (`import` / `export` / instance, `const`, `var`, `type`, `val`,
 * `def`, `pure val`, `pure def`, `action`, `temporal`, `run`, `assume`) is a member symbol whose
 * `parent_id` is the module symbol. Members are projected in `(order_rank, symbol_id)` order, so
 * `create_symbol` with `before` / `after` (a rank between two neighbours) lands exactly there.
 *
 * Every byte of the source file belongs to exactly one symbol body, so projection is a plain
 * concatenation and untouched files round-trip byte-for-byte:
 *
 * - **Module body** = its leading trivia (blank lines, comments, `///` doc; for the first module
 *   also the file preamble such as `// -*- mode: Bluespec; -*-`) + `module Name {` + the rest of
 *   that line, then {@link MEMBERS_MARKER}, then the closing part: trivia before `}`, the `}`, the
 *   rest of its line (and, for the last module, everything up to end of file). The marker is a
 *   Quint block comment, so a module body is itself valid Quint. A module body without the marker
 *   (e.g. authored by an agent as `module M {\n}`) is split before its last `}` and laid out
 *   canonically.
 * - **Member body**, in one of two forms:
 *   - *dedented* (the common case): the declaration's leading trivia and text with the module
 *     indentation ({@link MEMBER_INDENT}) removed — e.g. `"\n/// Doc\naction step = all {\n  x' = x,\n}"`.
 *     It is re-indented on projection, starts on a fresh line, and ends with one newline.
 *     A body whose first non-empty line starts in column 0 is in this form, which is also what
 *     agents naturally write.
 *   - *verbatim*: exact source bytes, used whenever the dedented form would not reproduce the
 *     source exactly (one-line modules such as `module real { import gc(N = 3).* }`, unusual
 *     indentation, CRLF line endings). Its first non-empty line always starts with whitespace.
 *
 * `splitQuintSource` produces exactly these bodies and verifies that projecting them reproduces
 * the input, so an importer that stores its output gets byte-exact round-trips by construction.
 *
 * ## Symbol map
 *
 * Offsets are UTF-8 byte offsets into the projected file. Every projected byte is covered by
 * exactly one entry; entries are contiguous and sorted. Symbol entries use `line_offset` = the
 * 1-based line *within the symbol body* on which the entry's first line falls (always 1, except
 * for the closing part of a module body). Generated separators (`symbol_id: null`) use 0.
 */

import { posix } from "node:path";
import type { ContainerMoveRequest, MovePlan, SymbolRewrite } from "./protocol.js";
import { isSignificant, lexQuint, type QuintToken } from "./rename.js";

/** Separates the opening and closing halves of a module body; a valid Quint block comment. */
export const MEMBERS_MARKER = "/* sace:members */";

/** Indentation added to dedented member bodies inside a module. */
export const MEMBER_INDENT = "  ";

// ---------------------------------------------------------------------------------------------
// Wire types (structurally compatible with `crates/sace-model` / `adapters/ts/src/protocol.ts`).
// ---------------------------------------------------------------------------------------------

export interface SymbolMapEntry {
  start_byte: number;
  end_byte: number;
  symbol_id: string | null;
  line_offset: number;
}

export interface ProjectedContainer {
  files: Record<string, string>;
  maps: Record<string, SymbolMapEntry[]>;
}

/** The fields of a `SymbolVersion` that projection reads. */
export interface ProjectableSymbol {
  symbol_id: string;
  alive: boolean;
  kind: string;
  container_id: string;
  parent_id: string | null;
  order_rank: number;
  body: string;
}

/** The fields of a `Snapshot` that projection reads. */
export interface ProjectableSnapshot {
  symbols: Record<string, ProjectableSymbol>;
  containers: Record<string, { path_meta: string }>;
}

export interface QuintProjection {
  path: string;
  text: string;
  map: SymbolMapEntry[];
}

export class QuintProjectionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "QuintProjectionError";
  }
}

// ---------------------------------------------------------------------------------------------
// Projection
// ---------------------------------------------------------------------------------------------

function compareMembers(a: ProjectableSymbol, b: ProjectableSymbol): number {
  if (a.order_rank !== b.order_rank) return a.order_rank - b.order_rank;
  return a.symbol_id < b.symbol_id ? -1 : a.symbol_id > b.symbol_id ? 1 : 0;
}

/** `true` when `body` is in dedented form (its first non-empty line starts in column 0). */
export function isDedentedBody(body: string): boolean {
  for (const line of body.split("\n")) {
    if (line === "") continue;
    const c = line[0] as string;
    return c !== " " && c !== "\t" && c !== "\r";
  }
  return false;
}

/** Re-indent a dedented member body and terminate it with exactly one newline. */
export function indentMemberBody(body: string): string {
  const indented = body
    .split("\n")
    .map((line) => (line === "" ? "" : MEMBER_INDENT + line))
    .join("\n");
  return body.endsWith("\n") ? indented : `${indented}\n`;
}

/** Split a module body into its opening and closing halves. */
export function splitModuleBody(body: string): { open: string; close: string; marked: boolean } {
  const at = body.indexOf(MEMBERS_MARKER);
  if (at >= 0) {
    return { open: body.slice(0, at), close: body.slice(at + MEMBERS_MARKER.length), marked: true };
  }
  const sig = lexQuint(body).filter(isSignificant);
  for (let k = sig.length - 1; k >= 0; k--) {
    const t = sig[k] as QuintToken;
    if (t.text === "}") return { open: body.slice(0, t.start), close: body.slice(t.start), marked: false };
  }
  throw new QuintProjectionError("module body has no closing `}`");
}

interface ModuleGroup {
  module: ProjectableSymbol;
  members: ProjectableSymbol[];
}

/**
 * Group live members under their modules: a member belongs to its `parent_id` module when that
 * module is live in the same container, otherwise to the closest preceding module in
 * `(order_rank, symbol_id)` order (or the first module when none precedes it).
 */
function groupMembers(path: string, live: ProjectableSymbol[]): ModuleGroup[] {
  const sorted = [...live].sort(compareMembers);
  const groups: ModuleGroup[] = [];
  const byId = new Map<string, ModuleGroup>();
  for (const sv of sorted) {
    if (sv.kind !== "module") continue;
    const g: ModuleGroup = { module: sv, members: [] };
    groups.push(g);
    byId.set(sv.symbol_id, g);
  }
  let current: ModuleGroup | undefined;
  for (const sv of sorted) {
    if (sv.kind === "module") {
      current = byId.get(sv.symbol_id);
      continue;
    }
    const g = (sv.parent_id !== null ? byId.get(sv.parent_id) : undefined) ?? current ?? groups[0];
    if (g === undefined) {
      throw new QuintProjectionError(
        `${path}: symbol \`${sv.symbol_id}\` is not inside a module (Quint declarations must live in a module)`,
      );
    }
    g.members.push(sv);
  }
  return groups;
}

class Emitter {
  readonly map: SymbolMapEntry[] = [];
  private readonly chunks: string[] = [];
  private bytes = 0;
  private tail = "";

  emit(text: string, symbolId: string | null, lineOffset: number): void {
    if (text.length === 0) return;
    const len = Buffer.byteLength(text, "utf8");
    const last = this.map[this.map.length - 1];
    if (symbolId === null && last !== undefined && last.symbol_id === null) {
      last.end_byte += len; // merge adjacent generated separators
    } else {
      this.map.push({ start_byte: this.bytes, end_byte: this.bytes + len, symbol_id: symbolId, line_offset: lineOffset });
    }
    this.chunks.push(text);
    this.bytes += len;
    this.tail = (this.tail + text).slice(-2);
  }

  get empty(): boolean {
    return this.bytes === 0;
  }

  atLineStart(): boolean {
    return this.bytes === 0 || this.tail.endsWith("\n");
  }

  endsWithBlankLine(): boolean {
    return this.tail === "\n\n";
  }

  ensureLineStart(): void {
    if (!this.atLineStart()) this.emit("\n", null, 0);
  }

  text(): string {
    return this.chunks.join("");
  }
}

function countNewlines(s: string): number {
  let n = 0;
  for (let i = s.indexOf("\n"); i >= 0; i = s.indexOf("\n", i + 1)) n++;
  return n;
}

/**
 * Project the given live symbols of one container (modules and their members) to Quint source.
 * Dead symbols are ignored. Throws {@link QuintProjectionError} for members outside any module or
 * module bodies without a closing brace.
 */
export function projectQuintMembers(path: string, symbols: ProjectableSymbol[]): QuintProjection {
  const groups = groupMembers(
    path,
    symbols.filter((s) => s.alive),
  );
  const out = new Emitter();
  for (const g of groups) {
    const { open, close, marked } = splitModuleBody(g.module.body);
    const closeLine = 1 + countNewlines(g.module.body.slice(0, g.module.body.length - close.length));
    if (!marked && !out.empty) {
      out.ensureLineStart();
      if (!out.endsWithBlankLine()) out.emit("\n", null, 0);
    }
    out.emit(open, g.module.symbol_id, 1);
    for (const m of g.members) {
      if (isDedentedBody(m.body)) {
        out.ensureLineStart();
        out.emit(indentMemberBody(m.body), m.symbol_id, 1);
      } else {
        out.emit(m.body, m.symbol_id, 1);
      }
    }
    if (marked) {
      out.emit(close, g.module.symbol_id, closeLine);
    } else {
      out.ensureLineStart();
      out.emit(close, g.module.symbol_id, closeLine);
      out.ensureLineStart();
    }
  }
  return { path, text: out.text(), map: out.map };
}

/** `project_container`: project one container of a snapshot into `{ files, maps }`. */
export function projectQuintContainer(snapshot: ProjectableSnapshot, containerId: string): ProjectedContainer {
  const ctr = snapshot.containers[containerId];
  if (ctr === undefined) throw new QuintProjectionError(`container not found: ${containerId}`);
  const members = Object.values(snapshot.symbols).filter((s) => s.alive && s.container_id === containerId);
  const p = projectQuintMembers(ctr.path_meta, members);
  return { files: { [p.path]: p.text }, maps: { [p.path]: p.map } };
}

/**
 * Map a 1-based line of a projected file to the symbol it belongs to and the 1-based line within
 * that symbol's body. Lines in generated separators (or past the end) map to `symbol_id: null`.
 */
export function locateLine(
  projection: { text: string; map: SymbolMapEntry[] },
  line: number,
): { symbol_id: string | null; line: number } {
  const buf = Buffer.from(projection.text, "utf8");
  const lineStarts = [0];
  for (let i = 0; i < buf.length; i++) if (buf[i] === 0x0a) lineStarts.push(i + 1);
  const byte = lineStarts[line - 1];
  if (byte === undefined || line < 1) return { symbol_id: null, line: 0 };
  const lineOfByte = (b: number): number => {
    let lo = 0;
    let hi = lineStarts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((lineStarts[mid] as number) <= b) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  };
  // The entry holding the first non-newline byte of the line (or the newline itself if empty).
  const entry = projection.map.find((e) => e.start_byte <= byte && byte < e.end_byte);
  if (entry === undefined || entry.symbol_id === null) return { symbol_id: null, line: 0 };
  return { symbol_id: entry.symbol_id, line: line - lineOfByte(entry.start_byte) + entry.line_offset };
}

// ---------------------------------------------------------------------------------------------
// Splitting source into symbol bodies
// ---------------------------------------------------------------------------------------------

export type QuintMemberKind =
  | "import"
  | "instance"
  | "export"
  | "const"
  | "var"
  | "type"
  | "val"
  | "def"
  | "pure_val"
  | "pure_def"
  | "action"
  | "temporal"
  | "run"
  | "assume";

export interface QuintSplitMember {
  kind: QuintMemberKind;
  /** Declared name; for `import` / `export` the whitespace-normalized declaration text. */
  name: string;
  /** Text of the `///` doc comment lines directly above the declaration (prefix stripped). */
  doc: string;
  /** Symbol body in dedented or verbatim form (see module docs). */
  body: string;
  /** UTF-8 byte span of this member's slice of the source. */
  start_byte: number;
  end_byte: number;
  /** 1-based source line of the declaration's first keyword. */
  decl_line: number;
}

export interface QuintSplitModule {
  name: string;
  doc: string;
  /** Module symbol body: opening half + {@link MEMBERS_MARKER} + closing half. */
  body: string;
  /** UTF-8 byte span of the opening half (leading trivia through the `{` line). */
  open_start_byte: number;
  open_end_byte: number;
  /** UTF-8 byte span of the closing half. */
  close_start_byte: number;
  close_end_byte: number;
  decl_line: number;
  members: QuintSplitMember[];
}

export interface QuintSplit {
  modules: QuintSplitModule[];
}

export class QuintSplitError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "QuintSplitError";
  }
}

const PAIRS: Readonly<Record<string, string>> = { "(": ")", "[": "]", "{": "}" };

/** Keywords that always start a new module-level declaration at module depth 0. */
const ALWAYS_START: ReadonlySet<string> = new Set([
  "const",
  "var",
  "type",
  "action",
  "temporal",
  "run",
  "assume",
  "import",
  "export",
]);

/** Keywords that start a declaration or, inside an operator body, a `let` binding. */
const LET_CAPABLE: ReadonlySet<string> = new Set(["val", "def", "pure"]);

interface Located {
  tok: QuintToken;
  /** Index into the full token list. */
  ti: number;
  line: number;
  col: number;
  firstOnLine: boolean;
}

function docOf(tokens: QuintToken[], firstTi: number): string {
  const lines: string[] = [];
  let k = firstTi - 1;
  for (;;) {
    while (k >= 0 && (tokens[k] as QuintToken).kind === "ws") k--;
    if (k < 0 || (tokens[k] as QuintToken).kind !== "newline") break;
    k--;
    while (k >= 0 && (tokens[k] as QuintToken).kind === "ws") k--;
    const t = tokens[k];
    if (t === undefined || t.kind !== "doc") break;
    lines.unshift(t.text.slice(3).replace(/^ /, "").replace(/\r$/, ""));
    k--;
  }
  return lines.join("\n");
}

function memberKind(sig: Located[], at: number): { kind: QuintMemberKind; nameAt: number } {
  const kw = (sig[at] as Located).tok.text;
  if (kw === "pure") {
    const next = sig[at + 1]?.tok.text;
    return { kind: next === "def" ? "pure_def" : "pure_val", nameAt: at + 2 };
  }
  return { kind: kw as QuintMemberKind, nameAt: at + 1 };
}

function normalizedText(sig: Located[], from: number, to: number): string {
  let s = "";
  for (let k = from; k < to; k++) {
    const t = (sig[k] as Located).tok.text;
    const prev = k > from ? (sig[k - 1] as Located).tok.text : "";
    const tight = k === from || /^[.,)\]]$|^::$|^\($/.test(t) || /^[.([]$|^::$/.test(prev);
    s += (tight ? "" : " ") + t;
  }
  return s;
}

/**
 * Split Quint source into module and member symbol bodies (see the module docs for the layout).
 * Guarantees `projectQuintMembers` over the result reproduces `source` byte-for-byte, throwing
 * {@link QuintSplitError} for input that is not a sequence of `module` blocks.
 */
export function splitQuintSource(source: string): QuintSplit {
  const tokens = lexQuint(source);
  const lineStartIdx: number[] = [0];
  for (let i = 0; i < source.length; i++) if (source[i] === "\n") lineStartIdx.push(i + 1);
  const lineOfIdx = (idx: number): number => {
    let lo = 0;
    let hi = lineStartIdx.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((lineStartIdx[mid] as number) <= idx) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  };

  const sig: Located[] = [];
  let lastLine = -1;
  tokens.forEach((tok, ti) => {
    if (!isSignificant(tok)) return;
    const line = lineOfIdx(tok.start);
    sig.push({ tok, ti, line: line + 1, col: tok.start - (lineStartIdx[line] as number), firstOnLine: line !== lastLine });
    lastLine = line;
  });

  // Matching brackets over significant tokens.
  const close = new Map<number, number>();
  const depthOf: number[] = [];
  const stack: number[] = [];
  sig.forEach((s, k) => {
    const t = s.tok.text;
    if (t === ")" || t === "]" || t === "}") {
      const open = stack.pop();
      const want = open === undefined ? undefined : PAIRS[(sig[open] as Located).tok.text];
      if (want !== t) throw new QuintSplitError(`unbalanced \`${t}\` at line ${s.line}`);
      close.set(open as number, k);
    }
    depthOf.push(stack.length);
    if (t === "(" || t === "[" || t === "{") stack.push(k);
  });
  if (stack.length > 0) {
    throw new QuintSplitError(`unclosed \`${(sig[stack[0] as number] as Located).tok.text}\` at line ${(sig[stack[0] as number] as Located).line}`);
  }

  /** String index just past the trailing same-line trivia of the token ending at `ti`. */
  const cutAfter = (ti: number): number => {
    let k = ti + 1;
    for (; k < tokens.length; k++) {
      const t = tokens[k] as QuintToken;
      if (t.kind === "ws" || t.kind === "doc" || (t.kind === "comment" && !t.text.includes("\n"))) continue;
      if (t.kind === "newline") return t.end;
      break;
    }
    return (tokens[ti] as QuintToken).end;
  };

  interface RawModule {
    name: string;
    start: number;
    openCut: number;
    memberStarts: number[]; // sig indices of each member's first token
    memberLast: number[]; // sig indices of each member's last token
    closeSig: number;
    declSig: number;
  }
  const raws: RawModule[] = [];
  let k = 0;
  let prevEnd = 0;
  while (k < sig.length) {
    const kw = sig[k] as Located;
    const nameTok = sig[k + 1];
    const brace = sig[k + 2];
    if (kw.tok.text !== "module" || nameTok?.tok.kind !== "ident" || brace?.tok.text !== "{") {
      throw new QuintSplitError(`expected \`module <Name> {\` at line ${kw.line}, found \`${kw.tok.text}\``);
    }
    const closeSig = close.get(k + 2) as number;
    const starts: number[] = [];
    let currentCol = -1;
    for (let j = k + 3; j < closeSig; j++) {
      const s = sig[j] as Located;
      if (starts.length === 0) {
        starts.push(j);
        currentCol = s.col;
        continue;
      }
      const t = s.tok.text;
      if (s.tok.kind !== "ident" || depthOf[j] !== 1) continue;
      if (!(ALWAYS_START.has(t) || (LET_CAPABLE.has(t) && s.firstOnLine && s.col <= currentCol))) continue;
      starts.push(j);
      currentCol = s.firstOnLine ? s.col : Number.MAX_SAFE_INTEGER;
    }
    const lasts = starts.map((s, i) => (i + 1 < starts.length ? (starts[i + 1] as number) - 1 : closeSig - 1));
    raws.push({ name: nameTok.tok.text, start: prevEnd, openCut: cutAfter(brace.ti), memberStarts: starts, memberLast: lasts, closeSig, declSig: k });
    prevEnd = cutAfter((sig[closeSig] as Located).ti);
    k = closeSig + 1;
  }

  // Byte offsets for reporting.
  const byteAt = (idx: number): number => Buffer.byteLength(source.slice(0, idx), "utf8");

  const modules: QuintSplitModule[] = [];
  raws.forEach((rm, mi) => {
    const isLast = mi === raws.length - 1;
    const closeTok = (sig[rm.closeSig] as Located).tok;
    // Member boundaries (string indices): b[0] = opening cut, b[i] = end of member i.
    const b: number[] = [rm.openCut];
    for (const last of rm.memberLast) b.push(cutAfter((sig[last] as Located).ti));
    const closeEnd = isLast ? source.length : cutAfter((sig[rm.closeSig] as Located).ti);
    // A member boundary can never pass the closing brace.
    for (let i = 0; i < b.length; i++) b[i] = Math.min(b[i] as number, closeTok.start);
    // Decide the form of each member: dedented when that reproduces the source exactly, else
    // verbatim — which needs a first non-empty line that starts with whitespace to be told apart.
    const forms: Array<"dedented" | "verbatim"> = rm.memberStarts.map((startSig, i) => {
      const from = b[i] as number;
      const seg = source.slice(from, b[i + 1] as number);
      if (source[from - 1] === "\n" && dedentSegment(seg) !== null) return "dedented";
      if (isDedentedBody(seg)) {
        throw new QuintSplitError(
          `cannot represent the declaration at line ${(sig[startSig] as Located).line} losslessly ` +
            `(module members must be indented by ${JSON.stringify(MEMBER_INDENT)} or follow other text on their line)`,
        );
      }
      return "verbatim";
    });
    const open = source.slice(rm.start, b[0]);
    const closeText = source.slice(b[b.length - 1] as number, closeEnd);
    if (open.includes(MEMBERS_MARKER) || closeText.includes(MEMBERS_MARKER)) {
      throw new QuintSplitError(`module \`${rm.name}\` contains the reserved text ${MEMBERS_MARKER}`);
    }
    const members: QuintSplitMember[] = rm.memberStarts.map((startSig, i) => {
      const from = b[i] as number;
      const to = b[i + 1] as number;
      const seg = source.slice(from, to);
      const body = forms[i] === "dedented" ? (dedentSegment(seg) as string) : seg;
      const first = sig[startSig] as Located;
      const kwText = first.tok.text;
      let kind: QuintMemberKind;
      let name: string;
      if (kwText === "import" || kwText === "export") {
        const declSig = sig.slice(startSig, (rm.memberLast[i] as number) + 1);
        // `import M(N = 3).*` / `import M(N = 3) as I` instantiate `M`.
        kind = kwText === "import" && declSig.some((s) => s.tok.text === "(") ? "instance" : kwText;
        name = normalizedText(sig, startSig, (rm.memberLast[i] as number) + 1);
      } else if (ALWAYS_START.has(kwText) || LET_CAPABLE.has(kwText)) {
        const mk = memberKind(sig, startSig);
        kind = mk.kind;
        name = sig[mk.nameAt]?.tok.text ?? "";
      } else {
        throw new QuintSplitError(`unexpected \`${kwText}\` at line ${first.line} in module \`${rm.name}\``);
      }
      return {
        kind,
        name,
        doc: docOf(tokens, first.ti),
        body,
        start_byte: byteAt(from),
        end_byte: byteAt(to),
        decl_line: first.line,
      };
    });
    const declTok = sig[rm.declSig] as Located;
    modules.push({
      name: rm.name,
      doc: docOf(tokens, declTok.ti),
      body: open + MEMBERS_MARKER + closeText,
      open_start_byte: byteAt(rm.start),
      open_end_byte: byteAt(b[0] as number),
      close_start_byte: byteAt(b[b.length - 1] as number),
      close_end_byte: byteAt(closeEnd),
      decl_line: declTok.line,
      members,
    });
  });

  if (raws.length === 0 && source.length > 0) {
    throw new QuintSplitError("a Quint file must contain at least one `module` to be represented");
  }

  // Self-check: the projection of the split must reproduce the source exactly.
  const projected = projectQuintMembers("<split>", splitSymbols(modules)).text;
  if (projected !== source) {
    let at = 0;
    while (at < source.length && source[at] === projected[at]) at++;
    throw new QuintSplitError(`lossless round-trip failed at line ${lineOfIdx(at) + 1}`);
  }
  return { modules };
}

/**
 * Dedent a member segment that starts on a fresh line and ends with a newline, or `null` when
 * the dedented form would not re-indent to exactly the same bytes.
 */
function dedentSegment(seg: string): string | null {
  if (!seg.endsWith("\n")) return null;
  const inner = seg.slice(0, -1);
  const lines = inner.split("\n");
  const out: string[] = [];
  for (const line of lines) {
    if (line === "") out.push("");
    else if (line.startsWith(MEMBER_INDENT) && line.length > MEMBER_INDENT.length) out.push(line.slice(MEMBER_INDENT.length));
    else return null;
  }
  const dedented = out.join("\n");
  if (!isDedentedBody(dedented)) return null;
  return indentMemberBody(dedented) === seg ? dedented : null;
}

/**
 * Turn a split into `ProjectableSymbol`s with synthetic ids (`m<i>` for modules, `m<i>.<j>` for
 * members) and dense document-order ranks — the shape an importer stores.
 */
export function splitSymbols(modules: QuintSplitModule[], containerId = "<split>"): ProjectableSymbol[] {
  const out: ProjectableSymbol[] = [];
  let rank = 0;
  modules.forEach((m, i) => {
    const mid = `m${String(i).padStart(4, "0")}`;
    out.push({ symbol_id: mid, alive: true, kind: "module", container_id: containerId, parent_id: null, order_rank: rank++, body: m.body });
    m.members.forEach((mem, j) => {
      out.push({
        symbol_id: `${mid}.${String(j).padStart(5, "0")}`,
        alive: true,
        kind: mem.kind,
        container_id: containerId,
        parent_id: mid,
        order_rank: rank++,
        body: mem.body,
      });
    });
  });
  return out;
}

// ---------------------------------------------------------------------------------------------
// Bulk container moves (`plan_move_containers`)
// ---------------------------------------------------------------------------------------------

/** The fields of a `Snapshot` that move planning reads. */
export interface MovableSnapshot {
  symbols: Record<string, { symbol_id: string; alive: boolean; container_id: string; body: string }>;
  containers: Record<string, { container_id: string; path_meta: string; language?: string }>;
}

function normalizeRelPath(p: string): string {
  let n = posix.normalize(p.replace(/\\/g, "/"));
  while (n.startsWith("./")) n = n.slice(2);
  return n;
}

/** Target file of `from "<importPath>"` written in `fromFile` (Quint appends `.qnt` when absent). */
function resolveFrom(fromFile: string, importPath: string): string {
  let joined = normalizeRelPath(posix.join(posix.dirname(fromFile), importPath.replace(/\\/g, "/")));
  if (!joined.endsWith(".qnt")) joined += ".qnt";
  return joined;
}

/** The `from` literal that reaches `target` from `fromFile`, in the style of `original`. */
function fromLiteral(fromFile: string, target: string, original: string): string {
  let rel = posix.relative(posix.dirname(fromFile), target);
  if (!original.replace(/\\/g, "/").endsWith(".qnt")) rel = rel.slice(0, -".qnt".length);
  const dotted = original.startsWith("./") || original.startsWith("../");
  if (!rel.startsWith("../") && (dotted || rel.startsWith("."))) rel = `./${rel}`;
  return rel;
}

/**
 * Rewrite every `from "<path>"` of `body` (written in `oldFile`, which lives at `newFile` after
 * the move) so it reaches the moved target. `null` when nothing changes.
 */
function rewriteFromPaths(
  body: string,
  oldFile: string,
  newFile: string,
  newPathOf: (p: string) => string,
): string | null {
  const toks = lexQuint(body);
  let out = "";
  let at = 0;
  let changed = false;
  let sawFrom = false;
  for (const t of toks) {
    if (!isSignificant(t)) continue;
    if (sawFrom && t.kind === "string" && t.text.length >= 2 && t.text.endsWith('"')) {
      const lit = t.text.slice(1, -1);
      const oldTarget = resolveFrom(oldFile, lit);
      const newTarget = newPathOf(oldTarget);
      if (newTarget !== oldTarget || newFile !== oldFile) {
        const next = fromLiteral(newFile, newTarget, lit);
        if (resolveFrom(newFile, next) === newTarget && next !== lit) {
          out += `${body.slice(at, t.start)}"${next}"`;
          at = t.end;
          changed = true;
        }
      }
    }
    sawFrom = t.kind === "ident" && t.text === "from";
  }
  return changed ? out + body.slice(at) : null;
}

/**
 * `plan_move_containers`: every moved `.qnt` container keeps its members; `import ... from "..."`
 * paths are rewritten in the moved files (relative to their new directory) and in every file that
 * imports a moved file. Quint has no other path-bearing syntax, so there are no advisory edits.
 */
export function planMoveContainers(snapshot: MovableSnapshot, moves: ContainerMoveRequest[]): MovePlan {
  const byPath = new Map<string, string>();
  for (const c of Object.values(snapshot.containers)) byPath.set(normalizeRelPath(c.path_meta), c.container_id);
  const moveMap = new Map<string, string>();
  for (const m of moves) {
    const from = normalizeRelPath(m.from_path);
    const to = normalizeRelPath(m.to_path);
    if (!byPath.has(from)) throw new QuintProjectionError(`plan_move_containers: no container at \`${m.from_path}\``);
    if (!to.endsWith(".qnt") || to.startsWith("../") || posix.isAbsolute(to)) {
      throw new QuintProjectionError(`plan_move_containers: \`${m.to_path}\` is not a repo-relative .qnt path`);
    }
    if (moveMap.has(from)) throw new QuintProjectionError(`plan_move_containers: \`${m.from_path}\` is moved twice`);
    moveMap.set(from, to);
  }
  const destinations = new Set<string>();
  for (const to of moveMap.values()) {
    if (destinations.has(to)) throw new QuintProjectionError(`plan_move_containers: two containers move to \`${to}\``);
    destinations.add(to);
    if (byPath.has(to) && !moveMap.has(to)) {
      throw new QuintProjectionError(`plan_move_containers: \`${to}\` already exists`);
    }
  }
  const newPathOf = (p: string): string => moveMap.get(p) ?? p;
  const pathOfCtr = new Map<string, string>();
  for (const c of Object.values(snapshot.containers)) pathOfCtr.set(c.container_id, normalizeRelPath(c.path_meta));

  const renames = new Map<string, SymbolRewrite[]>();
  const fileRewrites = new Map<string, SymbolRewrite[]>();
  const ids = Object.keys(snapshot.symbols).sort();
  for (const id of ids) {
    const sv = snapshot.symbols[id];
    if (sv === undefined || !sv.alive) continue;
    const file = pathOfCtr.get(sv.container_id);
    if (file === undefined || !sv.body.includes("from")) continue;
    const next = rewriteFromPaths(sv.body, file, newPathOf(file), newPathOf);
    if (next === null) continue;
    const bucket = moveMap.has(file) ? renames : fileRewrites;
    const list = bucket.get(file) ?? [];
    list.push({ symbol_id: id, body: next });
    bucket.set(file, list);
  }
  return {
    container_renames: Array.from(moveMap, ([from_path, to_path]) => ({
      from_path,
      to_path,
      external_imports: null,
      symbol_rewrites: renames.get(from_path) ?? [],
    })),
    file_rewrites: Array.from(fileRewrites.keys())
      .sort()
      .map((path) => ({ path, external_imports: null, symbol_rewrites: fileRewrites.get(path) ?? [] })),
    external_file_edits: [],
    dynamic_string_warnings: [],
    runtime_persistence_warnings: [],
  };
}
