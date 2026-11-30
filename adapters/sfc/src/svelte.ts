/**
 * Svelte single-file-component (`.svelte`) extractor for the SACE SFC adapter (issue #13).
 *
 * Responsibilities:
 *  1. **Lossless partition**: split a `.svelte` file into an ordered list of symbols whose `text`
 *     fields concatenate back to the original source byte-for-byte (UTF-16 code-unit exact).
 *     - `<script context="module">` / `<script module>` and the instance `<script>` are decomposed
 *       into their open tag, one symbol per top-level TS/JS statement, and a close tag, so two agents
 *       editing different declarations inside `<script>` never touch the same symbol.
 *     - Markup is split into contiguous markup regions, outermost Svelte 5 `{#snippet}` blocks, and
 *       the top-level `<svelte:options>` element.
 *     - `<style>` blocks are kept whole, with their attributes (`lang="scss"`, `global`, ...) preserved.
 *     Every symbol carries an exact 1-based `source_line` (line of its first significant character).
 *  2. **Contracts**: `$props()` (Svelte 5 runes), `export let` (Svelte 4), `$bindable()`, rest props,
 *     component `generics`, component/module exports, snippet signatures, and cross-component
 *     references (`<Foo/>`, `<Foo.Bar/>`, `<svelte:component this={X}/>`, `<svelte:self/>`,
 *     `{@render x()}`) resolved against script imports.
 *
 * Pure and deterministic: no filesystem access, no global state.
 */
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import ts from "typescript";
import type {
  Container,
  Contract,
  DepOrderEntry,
  DependencyEdge,
  EdgeKind,
  ParsedSymbol,
  SfcBlock,
  SfcBlockKind,
  SfcContext,
  SfcDialect,
  Snapshot,
  SymbolAnalysis,
  SymbolVersion,
} from "./protocol.js";

// ---------------------------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------------------------

/** Which region of the component a symbol belongs to. */
export type SvelteSection = "module" | "instance" | "markup" | "style" | "options";

export type SvelteSymbolKind =
  | "script_open"
  | "script_close"
  | "import"
  | "function"
  | "class"
  | "variable"
  | "type"
  | "interface"
  | "enum"
  | "namespace"
  | "reactive"
  | "effect"
  | "export"
  | "statement"
  | "markup"
  | "snippet"
  | "style"
  | "options";

export interface SvelteSymbol {
  /** Unique within the file: `${section}/${name}` with a `#n` suffix on collisions. */
  id: string;
  /** Human-facing name (declaration name, `import:<spec>`, `$props`, `markup`, snippet name, ...). */
  name: string;
  kind: SvelteSymbolKind;
  section: SvelteSection;
  /** Exact source slice `[start, end)` including leading trivia. */
  text: string;
  /** UTF-16 offset (inclusive). */
  start: number;
  /** UTF-16 offset (exclusive). */
  end: number;
  /** UTF-16 offset of the first significant (non-trivia) character of the symbol. */
  sig_start: number;
  /** 1-based line of the first significant (non-trivia) character of the symbol. */
  source_line: number;
  /** 1-based line of the last character of the symbol. */
  end_line: number;
  /** True when the statement carries an `export` modifier / is an export declaration. */
  exported: boolean;
  /** Tag attributes for `script_open` / `style` / `options` symbols (raw, unquoted values). */
  attrs?: Record<string, string | true>;
  /** `lang` attribute of the owning `<script>` / `<style>`, when present. */
  lang?: string;
}

export interface SvelteDiagnostic {
  line: number;
  message: string;
}

export interface SvelteProp {
  /** Public prop name (what parents pass). */
  name: string;
  /** Local binding name inside the component. */
  local: string;
  /** Declared type text (whitespace-normalised), or null. */
  type: string | null;
  /** Default value expression text, or null. For `$bindable(x)` this is `x`. */
  default: string | null;
  optional: boolean;
  bindable: boolean;
  origin: "export_let" | "props_rune";
  source_line: number;
}

export interface SvelteExport {
  name: string;
  /** `instance`: component instance export (`bind:this` API); `module`: module-script export. */
  scope: "instance" | "module";
  kind: SvelteSymbolKind;
  source_line: number;
}

export interface SvelteSnippetSignature {
  name: string;
  /** Header text after the name, e.g. `(item: Item, index: number)` or `<T>(x: T)`. */
  params: string;
  /** Snippet declared at markup top level (not nested in an element/block/snippet). */
  top_level: boolean;
  /** Exported from `<script module>` via `export { name }`. */
  exported: boolean;
  source_line: number;
}

export type SvelteReferenceKind = "component" | "dynamic" | "self" | "render";

export interface SvelteComponentRef {
  /** Tag name (`Foo`, `Foo.Bar`), dynamic expression text, `svelte:self`, or rendered snippet name. */
  name: string;
  kind: SvelteReferenceKind;
  /** Import specifier the root identifier resolves to, or null when local / unresolved. */
  source: string | null;
  /** Imported binding name (`default`, `*`, or the named export), or null. */
  imported: string | null;
  source_line: number;
  /** Id of the partition symbol that contains the reference. */
  symbol: string;
}

export interface SvelteContracts {
  /** Svelte 5 runes mode (rune usage or `<svelte:options runes>`). */
  runes: boolean;
  props: SvelteProp[];
  /** `...rest` binding of `$props()`, `$props()` assigned whole, or `$$restProps` / `$$props` usage. */
  rest_props: string | null;
  /** Type annotation text on the `$props()` destructuring, e.g. `Props`. */
  props_type: string | null;
  /** `<script generics="...">` text. */
  generics: string | null;
  exports: SvelteExport[];
  snippets: SvelteSnippetSignature[];
  references: SvelteComponentRef[];
  /** Canonical, deterministic public surface (hash this for `Contract.contract_hash`). */
  surface: string;
}

export interface SveltePartition {
  symbols: SvelteSymbol[];
  diagnostics: SvelteDiagnostic[];
}

export interface SvelteExtraction extends SveltePartition {
  contracts: SvelteContracts;
}

// ---------------------------------------------------------------------------------------------
// Line index
// ---------------------------------------------------------------------------------------------

class LineIndex {
  private readonly starts: number[] = [0];

  constructor(src: string) {
    for (let i = 0; i < src.length; i++) {
      if (src.charCodeAt(i) === 10) this.starts.push(i + 1);
    }
  }

  /** 1-based line containing UTF-16 offset `off`. */
  lineAt(off: number): number {
    let lo = 0;
    let hi = this.starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((this.starts[mid] ?? 0) <= off) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }
}

// ---------------------------------------------------------------------------------------------
// Low-level scanning helpers
// ---------------------------------------------------------------------------------------------

function isWs(c: string | undefined): boolean {
  return c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f" || c === "\v" || c === "﻿";
}

function isTagStart(c: string | undefined): boolean {
  return c !== undefined && /[A-Za-z]/.test(c);
}

function firstNonWs(src: string, start: number, end: number): number {
  let i = start;
  while (i < end && isWs(src[i])) i++;
  return i < end ? i : start;
}

function isBlank(text: string): boolean {
  return /^[\s﻿]*$/.test(text);
}

/**
 * Given `src[i] === "{"`, return the offset just past the matching `}`, skipping JS strings,
 * template literals (with nested `${}`), and comments. Returns `src.length` when unbalanced.
 */
function skipBraces(src: string, i: number): number {
  let depth = 0;
  // Stack of template-literal brace depths: when `}` brings depth back to a recorded value we
  // resume scanning template text.
  const tplStack: number[] = [];
  let p = i;
  const n = src.length;
  while (p < n) {
    const c = src[p];
    if (c === "{") {
      depth++;
      p++;
    } else if (c === "}") {
      depth--;
      p++;
      if (depth === 0) return p;
      if (tplStack.length > 0 && tplStack[tplStack.length - 1] === depth) {
        tplStack.pop();
        p = skipTemplateBody(src, p, tplStack, depth, (d) => {
          depth = d;
        });
      }
    } else if (c === "'" || c === '"') {
      p = skipQuoted(src, p, c);
    } else if (c === "`") {
      p = skipTemplateBody(src, p + 1, tplStack, depth, (d) => {
        depth = d;
      });
    } else if (c === "/" && src[p + 1] === "/") {
      const nl = src.indexOf("\n", p);
      p = nl < 0 ? n : nl;
    } else if (c === "/" && src[p + 1] === "*") {
      const e = src.indexOf("*/", p + 2);
      p = e < 0 ? n : e + 2;
    } else {
      p++;
    }
  }
  return n;
}

/** Scan template-literal text from `p` until the closing backtick or a `${` (which re-enters code). */
function skipTemplateBody(
  src: string,
  p: number,
  tplStack: number[],
  depth: number,
  setDepth: (d: number) => void,
): number {
  const n = src.length;
  while (p < n) {
    const c = src[p];
    if (c === "\\") {
      p += 2;
    } else if (c === "`") {
      return p + 1;
    } else if (c === "$" && src[p + 1] === "{") {
      tplStack.push(depth);
      setDepth(depth + 1);
      return p + 2;
    } else {
      p++;
    }
  }
  return n;
}

function skipQuoted(src: string, p: number, q: string): number {
  const n = src.length;
  p++;
  while (p < n) {
    const c = src[p];
    if (c === "\\") p += 2;
    else if (c === q) return p + 1;
    else if (c === "\n") return p + 1; // unterminated string literal: recover at end of line
    else p++;
  }
  return n;
}

const VOID_ELEMENTS = new Set([
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
]);

interface ParsedTag {
  name: string;
  attrs: Record<string, string | true>;
  /** Raw attribute expression text for `{...}` values (keyed by attribute name). */
  exprAttrs: Record<string, string>;
  /** Every `{...}` expression inside the tag (spreads, shorthands, values, quoted interpolations). */
  exprs: { text: string; offset: number }[];
  selfClosing: boolean;
  /** Offset just past `>`. */
  end: number;
}

/** Parse an opening tag at `src[i] === "<"`. */
function parseOpenTag(src: string, i: number): ParsedTag {
  const n = src.length;
  let p = i + 1;
  const nameStart = p;
  while (p < n && /[A-Za-z0-9_:.\-$]/.test(src[p] ?? "")) p++;
  const name = src.slice(nameStart, p);
  const attrs: Record<string, string | true> = {};
  const exprAttrs: Record<string, string> = {};
  const exprs: { text: string; offset: number }[] = [];
  const pushExpr = (from: number, to: number): void => {
    exprs.push({ text: src.slice(from + 1, Math.max(from + 1, to - 1)), offset: from + 1 });
  };
  let selfClosing = false;
  while (p < n) {
    while (p < n && isWs(src[p])) p++;
    const c = src[p];
    if (c === undefined) break;
    if (c === ">") {
      p++;
      return { name, attrs, exprAttrs, exprs, selfClosing, end: p };
    }
    if (c === "/" && src[p + 1] === ">") {
      selfClosing = true;
      p += 2;
      return { name, attrs, exprAttrs, exprs, selfClosing, end: p };
    }
    if (c === "{") {
      const ve = skipBraces(src, p); // spread / shorthand attribute
      exprAttrs[`{${p}}`] = src.slice(p + 1, Math.max(p + 1, ve - 1));
      pushExpr(p, ve);
      p = ve;
      continue;
    }
    const an = p;
    while (p < n && !isWs(src[p]) && src[p] !== "=" && src[p] !== ">" && !(src[p] === "/" && src[p + 1] === ">")) {
      p++;
    }
    if (p === an) {
      p++; // stray character such as a lone "/"
      continue;
    }
    const attrName = src.slice(an, p);
    let q = p;
    while (q < n && isWs(src[q])) q++;
    if (src[q] !== "=") {
      attrs[attrName] = true;
      continue;
    }
    p = q + 1;
    while (p < n && isWs(src[p])) p++;
    const v = src[p];
    if (v === '"' || v === "'") {
      const vs = p + 1;
      p++;
      while (p < n && src[p] !== v) {
        if (src[p] === "{") {
          const ve = skipBraces(src, p);
          pushExpr(p, ve);
          p = ve;
        } else p++;
      }
      attrs[attrName] = src.slice(vs, Math.min(p, n));
      if (p < n) p++;
    } else if (v === "{") {
      const ve = skipBraces(src, p);
      exprAttrs[attrName] = src.slice(p + 1, Math.max(p + 1, ve - 1));
      attrs[attrName] = src.slice(p, ve);
      pushExpr(p, ve);
      p = ve;
    } else {
      const vs = p;
      while (p < n && !isWs(src[p]) && src[p] !== ">") p++;
      attrs[attrName] = src.slice(vs, p);
    }
  }
  return { name, attrs, exprAttrs, exprs, selfClosing, end: n };
}

/** Find `</name ...>` (case-insensitive) at or after `from`. Returns [closeStart, closeEnd] or null. */
function findClosingTag(src: string, name: string, from: number): [number, number] | null {
  const re = new RegExp(`</${name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(?=[\\s>/])`, "gi");
  re.lastIndex = from;
  const m = re.exec(src);
  if (!m) return null;
  const gt = src.indexOf(">", m.index);
  return [m.index, gt < 0 ? src.length : gt + 1];
}

// ---------------------------------------------------------------------------------------------
// Structural scan
// ---------------------------------------------------------------------------------------------

interface TopBlock {
  type: "script" | "style" | "options";
  start: number;
  /** End of the opening tag. */
  openEnd: number;
  /** Start of the closing tag (== end for self-closing). */
  closeStart: number;
  end: number;
  attrs: Record<string, string | true>;
}

interface SnippetSpan {
  name: string;
  params: string;
  start: number;
  end: number;
  topLevel: boolean;
}

interface RawRef {
  name: string;
  kind: SvelteReferenceKind;
  offset: number;
}

interface ScanResult {
  blocks: TopBlock[];
  /** Outermost snippet spans (used for partitioning). */
  outerSnippets: SnippetSpan[];
  /** Every snippet (including nested) for signatures. */
  allSnippets: SnippetSpan[];
  refs: RawRef[];
  /** Markup expressions (mustache inner text and attribute expressions) with their offsets. */
  exprs: { text: string; offset: number }[];
  /** Identifiers referenced by directives: `use:x`, `transition:x`, `in:x`, `out:x`, `animate:x`, bare `bind:x`. */
  directives: { name: string; offset: number }[];
  usesRestPropsGlobal: string | null;
  diagnostics: { offset: number; message: string }[];
}

function scan(src: string): ScanResult {
  const n = src.length;
  const blocks: TopBlock[] = [];
  const outerSnippets: SnippetSpan[] = [];
  const allSnippets: SnippetSpan[] = [];
  const refs: RawRef[] = [];
  const diagnostics: { offset: number; message: string }[] = [];
  const exprs: { text: string; offset: number }[] = [];
  const directives: { name: string; offset: number }[] = [];
  const snippetStack: { name: string; params: string; start: number; depth: number; blockDepth: number }[] = [];
  /** Open non-snippet logic blocks (`{#if}`, `{#each}`, `{#await}`, `{#key}`). */
  const blockStack: { name: string; offset: number }[] = [];
  let usesRestPropsGlobal: string | null = null;
  let depth = 0;
  let i = 0;

  const noteGlobals = (text: string): void => {
    if (usesRestPropsGlobal === null) {
      const m = /\$\$(restProps|props)\b/.exec(text);
      if (m) usesRestPropsGlobal = `$$${m[1]}`;
    }
  };

  while (i < n) {
    const c = src[i];
    if (c === "<") {
      if (src.startsWith("<!--", i)) {
        const e = src.indexOf("-->", i + 4);
        i = e < 0 ? n : e + 3;
        continue;
      }
      if (src[i + 1] === "!" || src[i + 1] === "?") {
        const e = src.indexOf(">", i);
        i = e < 0 ? n : e + 1;
        continue;
      }
      if (src[i + 1] === "/") {
        const e = src.indexOf(">", i);
        depth = Math.max(0, depth - 1);
        i = e < 0 ? n : e + 1;
        continue;
      }
      if (!isTagStart(src[i + 1])) {
        i++;
        continue;
      }
      const tag = parseOpenTag(src, i);
      const lower = tag.name.toLowerCase();
      const atTop = depth === 0 && snippetStack.length === 0 && blockStack.length === 0;
      for (const v of Object.values(tag.exprAttrs)) noteGlobals(v);
      if (lower === "script" || lower === "style") {
        let closeStart: number;
        let end: number;
        if (tag.selfClosing) {
          closeStart = tag.end;
          end = tag.end;
        } else {
          const close = findClosingTag(src, lower, tag.end);
          if (close) {
            [closeStart, end] = close;
          } else {
            diagnostics.push({ offset: i, message: `unclosed <${lower}> element` });
            closeStart = n;
            end = n;
          }
        }
        if (atTop) {
          blocks.push({ type: lower === "script" ? "script" : "style", start: i, openEnd: tag.end, closeStart, end, attrs: tag.attrs });
        }
        i = end;
        continue;
      }
      if (lower === "svelte:options") {
        let closeStart = tag.end;
        let end = tag.end;
        if (!tag.selfClosing) {
          const close = findClosingTag(src, "svelte:options", tag.end);
          if (close) [closeStart, end] = close;
        }
        if (atTop) blocks.push({ type: "options", start: i, openEnd: tag.end, closeStart, end, attrs: tag.attrs });
        i = end;
        continue;
      }
      if (lower !== "script" && lower !== "style" && lower !== "svelte:options") {
        exprs.push(...tag.exprs);
        for (const [an, av] of Object.entries(tag.attrs)) {
          const dm = /^(use|transition|in|out|animate|bind):([A-Za-z_$][\w$]*)/.exec(an);
          if (dm?.[2] && (dm[1] !== "bind" || av === true)) directives.push({ name: dm[2], offset: i });
        }
      }
      if (lower === "svelte:self") {
        refs.push({ name: "svelte:self", kind: "self", offset: i });
      } else if (lower === "svelte:component") {
        const expr = tag.exprAttrs["this"];
        refs.push({ name: expr !== undefined ? expr.trim() : "", kind: "dynamic", offset: i });
      } else if (!lower.startsWith("svelte:") && (/^[A-Z]/.test(tag.name) || tag.name.includes("."))) {
        refs.push({ name: tag.name, kind: "component", offset: i });
      }
      if (lower === "textarea" || lower === "title") {
        // Escapable raw text: may contain `{}` but no child tags.
        const close = !tag.selfClosing ? findClosingTag(src, lower, tag.end) : null;
        i = close ? close[1] : tag.end;
        continue;
      }
      if (!tag.selfClosing && !VOID_ELEMENTS.has(lower)) depth++;
      i = tag.end;
      continue;
    }
    if (c === "{") {
      const close = skipBraces(src, i);
      const inner = src.slice(i + 1, Math.max(i + 1, close - 1));
      const head = inner.trimStart();
      if (head.startsWith("#snippet") && /^#snippet\b/.test(head)) {
        const rest = head.slice("#snippet".length).trim();
        const m = /^([A-Za-z_$][\w$]*)/.exec(rest);
        const name = m?.[1] ?? "";
        const params = rest.slice(name.length).trim();
        snippetStack.push({ name, params, start: i, depth, blockDepth: blockStack.length });
        exprs.push({ text: params, offset: i });
      } else if (/^\/snippet\b/.test(head)) {
        const open = snippetStack.pop();
        if (open === undefined) {
          diagnostics.push({ offset: i, message: "{/snippet} without matching {#snippet}" });
        } else {
          const span: SnippetSpan = {
            name: open.name,
            params: open.params,
            start: open.start,
            end: close,
            topLevel: snippetStack.length === 0 && open.depth === 0 && open.blockDepth === 0,
          };
          allSnippets.push(span);
          if (snippetStack.length === 0) outerSnippets.push(span);
        }
      } else if (/^#[A-Za-z]/.test(head)) {
        blockStack.push({ name: /^#([A-Za-z]+)/.exec(head)?.[1] ?? "", offset: i });
        exprs.push({ text: inner, offset: i + 1 });
        noteGlobals(inner);
      } else if (/^\/[A-Za-z]/.test(head)) {
        const name = /^\/([A-Za-z]+)/.exec(head)?.[1] ?? "";
        const open = blockStack.pop();
        if (open === undefined) {
          diagnostics.push({ offset: i, message: `{/${name}} without matching {#${name}}` });
        } else if (open.name !== name) {
          diagnostics.push({ offset: i, message: `{/${name}} closes {#${open.name}}` });
        }
      } else {
        if (/^@render\b/.test(head)) {
          const m = /^@render\s+([A-Za-z_$][\w$]*)/.exec(head);
          if (m?.[1]) refs.push({ name: m[1], kind: "render", offset: i });
        }
        exprs.push({ text: inner, offset: i + 1 });
        noteGlobals(inner);
      }
      i = close;
      continue;
    }
    i++;
  }
  for (const open of snippetStack) {
    diagnostics.push({ offset: open.start, message: `unclosed {#snippet ${open.name}}` });
  }
  for (const open of blockStack) {
    diagnostics.push({ offset: open.offset, message: `unclosed {#${open.name}} block` });
  }
  diagnostics.sort((a, b) => a.offset - b.offset);
  allSnippets.sort((a, b) => a.start - b.start);
  return { blocks, outerSnippets, allSnippets, refs, exprs, directives, usesRestPropsGlobal, diagnostics };
}

// ---------------------------------------------------------------------------------------------
// Script decomposition
// ---------------------------------------------------------------------------------------------

function scriptSection(attrs: Record<string, string | true>): "module" | "instance" {
  return attrs["module"] !== undefined || attrs["context"] === "module" ? "module" : "instance";
}

function langOf(attrs: Record<string, string | true>): string | undefined {
  const l = attrs["lang"] ?? attrs["type"];
  return typeof l === "string" ? l : undefined;
}

function isTsLang(lang: string | undefined): boolean {
  return lang !== undefined && /^(ts|typescript|text\/typescript)$/i.test(lang);
}

function parseScript(content: string, lang: string | undefined): ts.SourceFile {
  return ts.createSourceFile(
    isTsLang(lang) ? "component.svelte.ts" : "component.svelte.js",
    content,
    ts.ScriptTarget.Latest,
    true,
    isTsLang(lang) ? ts.ScriptKind.TS : ts.ScriptKind.JS,
  );
}

function hasExportModifier(node: ts.Node): boolean {
  return ts.canHaveModifiers(node) && (ts.getModifiers(node) ?? []).some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
}

function bindingNames(name: ts.BindingName, out: string[]): void {
  if (ts.isIdentifier(name)) {
    out.push(name.text);
    return;
  }
  for (const el of name.elements) {
    if (ts.isOmittedExpression(el)) continue;
    bindingNames(el.name, out);
  }
}

function isPropsCall(expr: ts.Expression | undefined): boolean {
  return (
    expr !== undefined &&
    ts.isCallExpression(expr) &&
    ts.isIdentifier(expr.expression) &&
    expr.expression.text === "$props"
  );
}

function calleeText(expr: ts.Expression, sf: ts.SourceFile): string {
  let e: ts.Expression = expr;
  while (ts.isAwaitExpression(e) || ts.isParenthesizedExpression(e)) e = e.expression;
  if (ts.isCallExpression(e)) return e.expression.getText(sf).replace(/\s+/g, "");
  return "";
}

interface StmtInfo {
  kind: SvelteSymbolKind;
  name: string;
  exported: boolean;
}

function statementInfo(stmt: ts.Statement, sf: ts.SourceFile): StmtInfo {
  const exported = hasExportModifier(stmt);
  if (ts.isImportDeclaration(stmt)) {
    const spec = ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : stmt.moduleSpecifier.getText(sf);
    return { kind: "import", name: `import:${spec}`, exported: false };
  }
  if (ts.isImportEqualsDeclaration(stmt)) return { kind: "import", name: `import:${stmt.name.text}`, exported };
  if (ts.isFunctionDeclaration(stmt)) return { kind: "function", name: stmt.name?.text ?? "default", exported };
  if (ts.isClassDeclaration(stmt)) return { kind: "class", name: stmt.name?.text ?? "default", exported };
  if (ts.isInterfaceDeclaration(stmt)) return { kind: "interface", name: stmt.name.text, exported };
  if (ts.isTypeAliasDeclaration(stmt)) return { kind: "type", name: stmt.name.text, exported };
  if (ts.isEnumDeclaration(stmt)) return { kind: "enum", name: stmt.name.text, exported };
  if (ts.isModuleDeclaration(stmt)) return { kind: "namespace", name: stmt.name.getText(sf), exported };
  if (ts.isVariableStatement(stmt)) {
    const decls = stmt.declarationList.declarations;
    if (decls.some((d) => isPropsCall(d.initializer))) return { kind: "variable", name: "$props", exported };
    const names: string[] = [];
    for (const d of decls) bindingNames(d.name, names);
    return { kind: "variable", name: names.join(",") || "variable", exported };
  }
  if (ts.isExportDeclaration(stmt)) {
    if (stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      const names = stmt.exportClause.elements.map((e) => e.name.text);
      return { kind: "export", name: `export{${names.join(",")}}`, exported: true };
    }
    const spec = stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : "";
    return { kind: "export", name: `export*:${spec}`, exported: true };
  }
  if (ts.isExportAssignment(stmt)) return { kind: "export", name: "export default", exported: true };
  if (ts.isLabeledStatement(stmt) && stmt.label.text === "$") {
    const body = stmt.statement;
    if (
      ts.isExpressionStatement(body) &&
      ts.isBinaryExpression(body.expression) &&
      body.expression.operatorToken.kind === ts.SyntaxKind.EqualsToken
    ) {
      const left = body.expression.left;
      const target = ts.isIdentifier(left)
        ? left.text
        : ts.isParenthesizedExpression(left)
          ? left.expression.getText(sf).replace(/\s+/g, "")
          : left.getText(sf).replace(/\s+/g, "");
      return { kind: "reactive", name: `$:${target}`, exported: false };
    }
    return { kind: "reactive", name: "$:", exported: false };
  }
  if (ts.isExpressionStatement(stmt)) {
    const callee = calleeText(stmt.expression, sf);
    if (callee.startsWith("$effect")) return { kind: "effect", name: `${callee}()`, exported: false };
    return { kind: "statement", name: callee ? `${callee}()` : "statement", exported: false };
  }
  return { kind: "statement", name: "statement", exported: false };
}

// ---------------------------------------------------------------------------------------------
// Partition
// ---------------------------------------------------------------------------------------------

interface Piece {
  name: string;
  kind: SvelteSymbolKind;
  section: SvelteSection;
  start: number;
  end: number;
  /** Offset of the first significant character (for `source_line`); defaults to first non-ws. */
  sigStart?: number;
  exported: boolean;
  attrs?: Record<string, string | true>;
  lang?: string;
  /** Top-level statement (script pieces only) and the index of its `ScriptParse`. */
  stmt?: { node: ts.Statement; script: number };
}

interface ScriptParse {
  section: "module" | "instance";
  block: TopBlock;
  sf: ts.SourceFile;
  /** Offset of script content within the file. */
  base: number;
  lang: string | undefined;
}

function scriptPieces(src: string, block: TopBlock, parses: ScriptParse[]): Piece[] {
  const section = scriptSection(block.attrs);
  const lang = langOf(block.attrs);
  const pieces: Piece[] = [];
  const langProp = lang !== undefined ? { lang } : {};
  pieces.push({
    name: "<script>",
    kind: "script_open",
    section,
    start: block.start,
    end: block.openEnd,
    exported: false,
    attrs: block.attrs,
    ...langProp,
  });
  const base = block.openEnd;
  const content = src.slice(base, block.closeStart);
  const sf = parseScript(content, lang);
  parses.push({ section, block, sf, base, lang });
  let prev = 0;
  for (const stmt of sf.statements) {
    if (ts.isEmptyStatement(stmt)) {
      // A stray `;` - fold it into the neighbouring piece rather than minting a symbol.
      continue;
    }
    const info = statementInfo(stmt, sf);
    pieces.push({
      name: info.name,
      kind: info.kind,
      section,
      start: base + prev,
      end: base + stmt.end,
      sigStart: base + stmt.getStart(sf, false),
      exported: info.exported,
      ...langProp,
      stmt: { node: stmt, script: parses.length - 1 },
    });
    prev = stmt.end;
  }
  // Stray trailing `;` statements were skipped: extend the last statement piece over them.
  const last = sf.statements.length > 0 ? sf.statements[sf.statements.length - 1] : undefined;
  if (last !== undefined && last.end > prev && pieces.length > 1) {
    const lp = pieces[pieces.length - 1];
    if (lp !== undefined) lp.end = base + last.end;
    prev = last.end;
  }
  pieces.push({
    name: "</script>",
    kind: "script_close",
    section,
    start: base + prev,
    end: block.end,
    sigStart: block.closeStart < block.end ? block.closeStart : undefined,
    exported: false,
    ...langProp,
  });
  return pieces;
}

function markupPieces(start: number, end: number, snippets: SnippetSpan[]): Piece[] {
  const out: Piece[] = [];
  let cur = start;
  for (const s of snippets) {
    if (s.start < start || s.end > end) continue;
    if (s.start > cur) out.push({ name: "markup", kind: "markup", section: "markup", start: cur, end: s.start, exported: false });
    out.push({
      name: s.name || "snippet",
      kind: "snippet",
      section: "markup",
      start: s.start,
      end: s.end,
      exported: false,
    });
    cur = s.end;
  }
  if (end > cur) out.push({ name: "markup", kind: "markup", section: "markup", start: cur, end, exported: false });
  return out;
}

interface PartitionInternal {
  symbols: SvelteSymbol[];
  diagnostics: SvelteDiagnostic[];
  scan: ScanResult;
  scripts: ScriptParse[];
  lines: LineIndex;
  /** Partition symbol id -> its top-level statement (script statement symbols only). */
  stmts: Map<string, { node: ts.Statement; script: number }>;
}

function partitionInternal(src: string): PartitionInternal {
  const lines = new LineIndex(src);
  const sc = scan(src);
  const scripts: ScriptParse[] = [];
  let pieces: Piece[] = [];
  let cur = 0;
  const blocks = [...sc.blocks].sort((a, b) => a.start - b.start);
  for (const b of blocks) {
    if (b.start > cur) pieces.push(...markupPieces(cur, b.start, sc.outerSnippets));
    if (b.type === "script") {
      pieces.push(...scriptPieces(src, b, scripts));
    } else if (b.type === "style") {
      const lang = langOf(b.attrs);
      pieces.push({
        name: "style",
        kind: "style",
        section: "style",
        start: b.start,
        end: b.end,
        exported: false,
        attrs: b.attrs,
        ...(lang !== undefined ? { lang } : {}),
      });
    } else {
      pieces.push({ name: "svelte:options", kind: "options", section: "options", start: b.start, end: b.end, exported: false, attrs: b.attrs });
    }
    cur = b.end;
  }
  if (src.length > cur) pieces.push(...markupPieces(cur, src.length, sc.outerSnippets));

  // Absorb whitespace-only markup pieces as leading trivia of the next piece (or trailing
  // trivia of the previous piece at end of file) so they never become symbols on their own.
  pieces = absorbBlankMarkup(src, pieces);

  const seen = new Map<string, number>();
  const stmts = new Map<string, { node: ts.Statement; script: number }>();
  const symbols: SvelteSymbol[] = pieces.map((p) => {
    const base = `${p.section}/${p.name}`;
    const count = (seen.get(base) ?? 0) + 1;
    seen.set(base, count);
    const id = count === 1 ? base : `${base}#${count}`;
    // Repeated pieces (markup on both sides of an outermost snippet, several `$:` statements) get
    // a `#n` display-name suffix so no two live symbols share a (container, namespace, name) scope.
    const name = count === 1 ? p.name : `${p.name}#${count}`;
    const sig = p.sigStart !== undefined && p.sigStart >= p.start && p.sigStart < p.end ? p.sigStart : firstNonWs(src, p.start, p.end);
    const sym: SvelteSymbol = {
      id,
      name,
      kind: p.kind,
      section: p.section,
      text: src.slice(p.start, p.end),
      start: p.start,
      end: p.end,
      sig_start: sig,
      source_line: lines.lineAt(sig),
      end_line: lines.lineAt(Math.max(p.start, p.end - 1)),
      exported: p.exported,
    };
    if (p.attrs !== undefined) sym.attrs = { ...p.attrs };
    if (p.lang !== undefined) sym.lang = p.lang;
    if (p.stmt !== undefined) stmts.set(id, p.stmt);
    return sym;
  });
  const diagnostics = sc.diagnostics.map((d) => ({ line: lines.lineAt(d.offset), message: d.message }));
  for (const s of scripts) {
    for (const d of (s.sf as unknown as { parseDiagnostics?: ts.DiagnosticWithLocation[] }).parseDiagnostics ?? []) {
      diagnostics.push({
        line: lines.lineAt(s.base + (d.start ?? 0)),
        message: ts.flattenDiagnosticMessageText(d.messageText, "\n"),
      });
    }
  }
  return { symbols, diagnostics, scan: sc, scripts, lines, stmts };
}

function absorbBlankMarkup(src: string, pieces: Piece[]): Piece[] {
  const out: Piece[] = [];
  let pendingStart: number | null = null;
  for (const p of pieces) {
    if (p.kind === "markup" && isBlank(src.slice(p.start, p.end))) {
      if (pendingStart === null) pendingStart = p.start;
      continue;
    }
    if (pendingStart !== null) {
      // Keep the significant-start pointing at the piece's real first token.
      if (p.sigStart === undefined) p.sigStart = firstNonWs(src, p.start, p.end);
      p.start = pendingStart;
      pendingStart = null;
    }
    out.push(p);
  }
  if (pendingStart !== null) {
    const last = out[out.length - 1];
    if (last !== undefined) {
      last.end = src.length;
    } else {
      // Entire file is whitespace: keep a single markup symbol so the partition stays lossless.
      out.push({ name: "markup", kind: "markup", section: "markup", start: pendingStart, end: src.length, exported: false });
    }
  }
  return out;
}

/**
 * Losslessly partition a `.svelte` source into ordered symbols. `reassembleSvelte(result.symbols)`
 * always equals `source`.
 */
export function partitionSvelte(source: string): SveltePartition {
  const { symbols, diagnostics } = partitionInternal(source);
  return { symbols, diagnostics };
}

/** Concatenate partition symbols (in order) back into file text. */
export function reassembleSvelte(symbols: readonly Pick<SvelteSymbol, "text">[]): string {
  let out = "";
  for (const s of symbols) out += s.text;
  return out;
}

// ---------------------------------------------------------------------------------------------
// Contracts
// ---------------------------------------------------------------------------------------------

const RUNES = new Set(["$state", "$derived", "$effect", "$props", "$bindable", "$inspect", "$host"]);

function norm(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function usesRunes(sf: ts.SourceFile): boolean {
  let found = false;
  const visit = (node: ts.Node): void => {
    if (found) return;
    if (ts.isCallExpression(node)) {
      let callee: ts.Expression = node.expression;
      while (ts.isPropertyAccessExpression(callee)) callee = callee.expression;
      if (ts.isIdentifier(callee) && RUNES.has(callee.text)) {
        found = true;
        return;
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return found;
}

interface ImportInfo {
  source: string;
  imported: string;
}

function collectImports(sf: ts.SourceFile, into: Map<string, ImportInfo>): void {
  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    const source = stmt.moduleSpecifier.text;
    const clause = stmt.importClause;
    if (!clause) continue;
    if (clause.name) into.set(clause.name.text, { source, imported: "default" });
    const nb = clause.namedBindings;
    if (nb && ts.isNamespaceImport(nb)) into.set(nb.name.text, { source, imported: "*" });
    if (nb && ts.isNamedImports(nb)) {
      for (const el of nb.elements) into.set(el.name.text, { source, imported: (el.propertyName ?? el.name).text });
    }
  }
}

/** Members of an inline type literal or a same-script interface / type alias. */
function propsTypeMembers(
  typeNode: ts.TypeNode | undefined,
  sfs: ts.SourceFile[],
): Map<string, { type: string | null; optional: boolean }> {
  const out = new Map<string, { type: string | null; optional: boolean }>();
  if (!typeNode) return out;
  const addMembers = (members: ts.NodeArray<ts.TypeElement>, sf: ts.SourceFile): void => {
    for (const m of members) {
      if (!ts.isPropertySignature(m) && !ts.isMethodSignature(m)) continue;
      const name = ts.isIdentifier(m.name) || ts.isStringLiteral(m.name) ? m.name.text : m.name.getText(sf);
      let type: string | null = null;
      if (ts.isPropertySignature(m)) type = m.type ? norm(m.type.getText(sf)) : null;
      else type = norm(m.getText(sf).slice(m.name.getText(sf).length + (m.questionToken ? 1 : 0)));
      out.set(name, { type, optional: m.questionToken !== undefined });
    }
  };
  const typeSf = typeNode.getSourceFile();
  if (ts.isTypeLiteralNode(typeNode)) {
    addMembers(typeNode.members, typeSf);
    return out;
  }
  if (ts.isTypeReferenceNode(typeNode) && ts.isIdentifier(typeNode.typeName)) {
    const ref = typeNode.typeName.text;
    for (const sf of sfs) {
      for (const stmt of sf.statements) {
        if (ts.isInterfaceDeclaration(stmt) && stmt.name.text === ref) addMembers(stmt.members, sf);
        if (ts.isTypeAliasDeclaration(stmt) && stmt.name.text === ref && ts.isTypeLiteralNode(stmt.type)) {
          addMembers(stmt.type.members, sf);
        }
      }
    }
  }
  return out;
}

function snippetNamesExportedFromModule(module: ScriptParse | undefined): Set<string> {
  const names = new Set<string>();
  if (!module) return names;
  for (const stmt of module.sf.statements) {
    if (ts.isExportDeclaration(stmt) && !stmt.moduleSpecifier && stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) names.add((el.propertyName ?? el.name).text);
    }
  }
  return names;
}

function symbolAt(symbols: SvelteSymbol[], off: number): string {
  let lo = 0;
  let hi = symbols.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const s = symbols[mid];
    if (s === undefined) break;
    if (off < s.start) hi = mid - 1;
    else if (off >= s.end) lo = mid + 1;
    else return s.id;
  }
  return "";
}

/** Contract facts contributed by one top-level script statement. */
interface StatementContract {
  props: SvelteProp[];
  exports: SvelteExport[];
  rest: string | null;
  propsType: string | null;
}

interface ScriptScope {
  section: "module" | "instance";
  sf: ts.SourceFile;
  base: number;
  lines: LineIndex;
  runes: boolean;
  /** Every script's source file (for resolving a `Props` interface declared in either script). */
  sfs: ts.SourceFile[];
  /** `let`/`var` locals of the instance script (Svelte 4 `export { x }` props). */
  letLocals: Set<string>;
}

function letLocalsOf(sf: ts.SourceFile): Set<string> {
  const out = new Set<string>();
  for (const stmt of sf.statements) {
    if (ts.isVariableStatement(stmt) && !(stmt.declarationList.flags & (ts.NodeFlags.Const | ts.NodeFlags.Using))) {
      for (const d of stmt.declarationList.declarations) {
        const names: string[] = [];
        bindingNames(d.name, names);
        for (const nm of names) out.add(nm);
      }
    }
  }
  return out;
}

function propsFromPropsCall(d: ts.VariableDeclaration, scope: ScriptScope, out: StatementContract): void {
  const { sf } = scope;
  const lineOf = (node: ts.Node): number => scope.lines.lineAt(scope.base + node.getStart(sf, false));
  out.propsType = d.type ? norm(d.type.getText(sf)) : out.propsType;
  const members = propsTypeMembers(d.type, scope.sfs);
  if (ts.isIdentifier(d.name)) {
    out.rest = d.name.text;
    for (const [name, m] of members) {
      out.props.push({ name, local: name, type: m.type, default: null, optional: m.optional, bindable: false, origin: "props_rune", source_line: lineOf(d) });
    }
    return;
  }
  if (!ts.isObjectBindingPattern(d.name)) return;
  for (const el of d.name.elements) {
    if (el.dotDotDotToken) {
      out.rest = el.name.getText(sf);
      continue;
    }
    const local = el.name.getText(sf);
    const name = el.propertyName
      ? ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName)
        ? el.propertyName.text
        : el.propertyName.getText(sf)
      : local;
    let def: string | null = null;
    let bindable = false;
    const init = el.initializer;
    if (init && ts.isCallExpression(init) && ts.isIdentifier(init.expression) && init.expression.text === "$bindable") {
      bindable = true;
      const arg = init.arguments[0];
      def = arg ? norm(arg.getText(sf)) : null;
    } else if (init) {
      def = norm(init.getText(sf));
    }
    const m = members.get(name);
    out.props.push({
      name,
      local,
      type: m?.type ?? null,
      default: def,
      optional: init !== undefined || (m?.optional ?? false),
      bindable,
      origin: "props_rune",
      source_line: lineOf(el),
    });
  }
}

/** Props / exports / rest props declared by one top-level statement of an instance or module script. */
function statementContract(stmt: ts.Statement, scope: ScriptScope): StatementContract {
  const out: StatementContract = { props: [], exports: [], rest: null, propsType: null };
  const { sf, section } = scope;
  const lineOf = (node: ts.Node): number => scope.lines.lineAt(scope.base + node.getStart(sf, false));
  if (ts.isVariableStatement(stmt)) {
    const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
    const exported = hasExportModifier(stmt);
    for (const d of stmt.declarationList.declarations) {
      if (section === "instance" && isPropsCall(d.initializer)) {
        propsFromPropsCall(d, scope, out);
        continue;
      }
      if (!exported) continue;
      const names: string[] = [];
      bindingNames(d.name, names);
      if (section === "instance" && !isConst && !scope.runes && ts.isIdentifier(d.name)) {
        out.props.push({
          name: d.name.text,
          local: d.name.text,
          type: d.type ? norm(d.type.getText(sf)) : null,
          default: d.initializer ? norm(d.initializer.getText(sf)) : null,
          optional: d.initializer !== undefined,
          bindable: true,
          origin: "export_let",
          source_line: lineOf(d),
        });
      } else {
        for (const nm of names) out.exports.push({ name: nm, scope: section, kind: "variable", source_line: lineOf(d) });
      }
    }
    return out;
  }
  if (ts.isExportDeclaration(stmt)) {
    if (stmt.isTypeOnly) return out;
    if (stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) {
        if (el.isTypeOnly) continue;
        const local = (el.propertyName ?? el.name).text;
        if (section === "instance" && !stmt.moduleSpecifier && !scope.runes && scope.letLocals.has(local)) {
          out.props.push({ name: el.name.text, local, type: null, default: null, optional: true, bindable: true, origin: "export_let", source_line: lineOf(el) });
        } else {
          out.exports.push({ name: el.name.text, scope: section, kind: "export", source_line: lineOf(el) });
        }
      }
    } else {
      const spec = stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : "";
      out.exports.push({ name: `*:${spec}`, scope: section, kind: "export", source_line: lineOf(stmt) });
    }
    return out;
  }
  if (hasExportModifier(stmt)) {
    const info = statementInfo(stmt, sf);
    if (info.kind === "type" || info.kind === "interface") return out; // types are not runtime exports
    out.exports.push({ name: info.name, scope: section, kind: info.kind, source_line: lineOf(stmt) });
  }
  return out;
}

function scriptScopes(internal: PartitionInternal, runes: boolean): ScriptScope[] {
  const sfs = internal.scripts.map((s) => s.sf);
  return internal.scripts.map((s) => ({
    section: s.section,
    sf: s.sf,
    base: s.base,
    lines: internal.lines,
    runes,
    sfs,
    letLocals: s.section === "instance" ? letLocalsOf(s.sf) : new Set<string>(),
  }));
}

function runesModeOf(internal: PartitionInternal): boolean {
  const optionsBlock = internal.scan.blocks.find((b) => b.type === "options");
  const runesOpt = optionsBlock?.attrs["runes"];
  if (runesOpt === true || runesOpt === "{true}" || runesOpt === "true") return true;
  if (runesOpt === "{false}" || runesOpt === "false") return false;
  return internal.scripts.some((s) => usesRunes(s.sf));
}

function buildContracts(internal: PartitionInternal): SvelteContracts {
  const { scan: sc, scripts, lines, symbols } = internal;
  const instance = scripts.find((s) => s.section === "instance");
  const module = scripts.find((s) => s.section === "module");
  const runes = runesModeOf(internal);
  const props: SvelteProp[] = [];
  const exports: SvelteExport[] = [];
  let restProps: string | null = null;
  let propsType: string | null = null;
  const genericsAttr = instance?.block.attrs["generics"];
  const generics = typeof genericsAttr === "string" ? norm(genericsAttr) : null;

  for (const scope of scriptScopes(internal, runes)) {
    for (const stmt of scope.sf.statements) {
      const c = statementContract(stmt, scope);
      props.push(...c.props);
      exports.push(...c.exports);
      if (c.rest !== null) restProps = c.rest;
      if (c.propsType !== null) propsType = c.propsType;
    }
  }

  if (restProps === null && !runes) {
    if (sc.usesRestPropsGlobal !== null) restProps = sc.usesRestPropsGlobal;
    for (const s of scripts) {
      if (restProps !== null) break;
      const m = /\$\$(restProps|props)\b/.exec(s.sf.text);
      if (m) restProps = `$$${m[1]}`;
    }
  }

  const exportedSnippetNames = snippetNamesExportedFromModule(module);
  const snippets: SvelteSnippetSignature[] = sc.allSnippets.map((s) => ({
    name: s.name,
    params: norm(s.params),
    top_level: s.topLevel,
    exported: s.topLevel && exportedSnippetNames.has(s.name),
    source_line: lines.lineAt(s.start),
  }));

  const imports = new Map<string, ImportInfo>();
  for (const s of scripts) collectImports(s.sf, imports);
  const references: SvelteComponentRef[] = sc.refs.map((r) => {
    let source: string | null = null;
    let imported: string | null = null;
    const root = r.kind === "self" ? undefined : /^[A-Za-z_$][\w$]*/.exec(r.name)?.[0];
    const imp = root !== undefined ? imports.get(root) : undefined;
    if (imp) {
      source = imp.source;
      imported = imp.imported;
      if (imp.imported === "*" && root !== undefined && r.name.length > root.length) {
        imported = r.name.slice(root.length).replace(/^\./, "").split(".")[0] ?? "*";
      }
    }
    return { name: r.name, kind: r.kind, source, imported, source_line: lines.lineAt(r.offset), symbol: symbolAt(symbols, r.offset) };
  });

  const surface = contractSurface({ runes, props, rest_props: restProps, props_type: propsType, generics, exports, snippets });
  return { runes, props, rest_props: restProps, props_type: propsType, generics, exports, snippets, references, surface };
}

/**
 * Canonical public surface of a component: props (name/type/optional/bindable), rest props,
 * generics, runtime exports and exported snippet signatures. Ordering-insensitive and free of
 * line numbers or default-value text, so purely internal edits never change the contract hash.
 */
export function contractSurface(c: Pick<SvelteContracts, "runes" | "props" | "rest_props" | "props_type" | "generics" | "exports" | "snippets">): string {
  const props = [...c.props]
    .map((p) => `${p.name}${p.optional ? "?" : ""}:${p.type ?? "any"}${p.bindable ? " bindable" : ""}`)
    .sort();
  const exports = [...c.exports].map((e) => `${e.scope}:${e.name}`).sort();
  const snippets = c.snippets
    .filter((s) => s.exported)
    .map((s) => `${s.name}${s.params}`)
    .sort();
  const lines = [
    `svelte${c.runes ? " runes" : ""}`,
    ...(c.generics !== null ? [`generics ${c.generics}`] : []),
    ...props.map((p) => `prop ${p}`),
    ...(c.rest_props !== null ? ["rest_props"] : []),
    ...exports.map((e) => `export ${e}`),
    ...snippets.map((s) => `snippet ${s}`),
  ];
  return lines.join("\n");
}

/** Extract Svelte component contracts (props, bindables, exports, snippets, references). */
export function extractSvelteContracts(source: string): SvelteContracts {
  return buildContracts(partitionInternal(source));
}

/** Partition and extract contracts in one parse. */
export function extractSvelte(source: string): SvelteExtraction {
  const internal = partitionInternal(source);
  return { symbols: internal.symbols, diagnostics: internal.diagnostics, contracts: buildContracts(internal) };
}

// ---------------------------------------------------------------------------------------------
// Per-symbol analysis: declarations, uses, component instantiations, contract surface, doc
// ---------------------------------------------------------------------------------------------

export interface SvelteSymbolUse {
  /** Component-scope name used by the symbol (store auto-subscriptions `$x` also yield `x`). */
  name: string;
  kind: EdgeKind;
}

export interface SvelteSymbolAnalysis {
  /** Partition symbol id this analysis belongs to. */
  id: string;
  /** Names this symbol declares into the component scope. */
  declares: string[];
  /** Component-scope names it uses (unresolved; resolve against other symbols' `declares`). */
  uses: SvelteSymbolUse[];
  /** Import specifiers of components it instantiates in markup (`<Child/>` -> `./Child.svelte`). */
  instantiates: string[];
  /** Canonical contract surface of this one symbol ("" when it has no public surface). */
  surface: string;
  /** Leading `/** ... *\/` JSDoc of a script statement, else "". */
  doc: string;
  /** SACE namespace: the symbol's section (`instance`, `module`, `markup`, `style`, `options`). */
  namespace: SvelteSection;
  visibility: "exported" | "private";
}

export interface SvelteAnalysis extends SvelteExtraction {
  /** One entry per partition symbol, same order as `symbols`. */
  analyses: SvelteSymbolAnalysis[];
}

const NON_STORE_DOLLAR = new Set([...RUNES, "$$props", "$$restProps", "$$slots", "$$events"]);

/** Keywords / primitive type names never treated as component-scope references. */
const NOT_REFERENCES = new Set(
  (
    "as async await break case catch class const continue debugger default delete do else enum export extends false " +
    "finally for function if import in instanceof let new null of return super switch this throw true try typeof " +
    "undefined var void while with yield then each key snippet render html debug any unknown never string number " +
    "boolean object symbol bigint keyof readonly infer is satisfies"
  ).split(" "),
);

function edgeKindForIdentifier(node: ts.Identifier): EdgeKind {
  const p = node.parent;
  if (ts.isCallExpression(p) && p.expression === node) return "Calls";
  if (ts.isNewExpression(p) && p.expression === node) return "Instantiates";
  if (ts.isExpressionWithTypeArguments(p) && ts.isHeritageClause(p.parent)) {
    return p.parent.token === ts.SyntaxKind.ImplementsKeyword ? "Implements" : "Extends";
  }
  if (ts.isTypeReferenceNode(p) || ts.isTypeQueryNode(p) || (ts.isQualifiedName(p) && p.left === node)) return "TypeRef";
  return "References";
}

/** True when `node` is a reference (not a declaration name, member name or label). */
function isReferenceIdentifier(node: ts.Identifier): boolean {
  const p = node.parent as ts.Node | undefined;
  if (p === undefined) return false;
  if (ts.isPropertyAccessExpression(p) && p.name === node) return false;
  if (ts.isQualifiedName(p) && p.right === node) return false;
  if (ts.isShorthandPropertyAssignment(p)) return true;
  if (ts.isExportSpecifier(p)) {
    return p.parent.parent.moduleSpecifier === undefined && (p.propertyName ?? p.name) === node;
  }
  if (ts.isLabeledStatement(p) || ts.isBreakOrContinueStatement(p)) return false;
  const named = p as { name?: ts.Node; propertyName?: ts.Node };
  if (named.name === node || named.propertyName === node) return false;
  return true;
}

function scriptStatementUses(stmt: ts.Statement): SvelteSymbolUse[] {
  const out: SvelteSymbolUse[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node) && isReferenceIdentifier(node) && !NOT_REFERENCES.has(node.text)) {
      const kind = edgeKindForIdentifier(node);
      out.push({ name: node.text, kind });
      if (node.text.length > 1 && node.text.startsWith("$") && !node.text.startsWith("$$") && !NON_STORE_DOLLAR.has(node.text)) {
        out.push({ name: node.text.slice(1), kind: "References" });
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(stmt);
  return out;
}

function statementDeclares(stmt: ts.Statement): string[] {
  if (ts.isImportDeclaration(stmt)) {
    const out: string[] = [];
    const clause = stmt.importClause;
    if (clause?.name) out.push(clause.name.text);
    const nb = clause?.namedBindings;
    if (nb && ts.isNamespaceImport(nb)) out.push(nb.name.text);
    if (nb && ts.isNamedImports(nb)) for (const el of nb.elements) out.push(el.name.text);
    return out;
  }
  if (ts.isVariableStatement(stmt)) {
    const out: string[] = [];
    for (const d of stmt.declarationList.declarations) bindingNames(d.name, out);
    return out;
  }
  if (
    (ts.isFunctionDeclaration(stmt) ||
      ts.isClassDeclaration(stmt) ||
      ts.isInterfaceDeclaration(stmt) ||
      ts.isTypeAliasDeclaration(stmt) ||
      ts.isEnumDeclaration(stmt) ||
      ts.isImportEqualsDeclaration(stmt)) &&
    stmt.name !== undefined
  ) {
    return [stmt.name.text];
  }
  if (ts.isModuleDeclaration(stmt) && ts.isIdentifier(stmt.name)) return [stmt.name.text];
  return [];
}

/** Replace string-literal and comment contents with spaces so identifier scanning ignores them. */
function blankJsLiterals(text: string): string {
  const chars = text.split("");
  const n = chars.length;
  let i = 0;
  while (i < n) {
    const c = chars[i];
    if (c === "'" || c === '"') {
      const e = skipQuoted(text, i, c);
      for (let k = i + 1; k < e - 1 && k < n; k++) chars[k] = " ";
      i = e;
    } else if (c === "/" && chars[i + 1] === "/") {
      const nl = text.indexOf("\n", i);
      const e = nl < 0 ? n : nl;
      for (let k = i; k < e; k++) chars[k] = " ";
      i = e;
    } else if (c === "/" && chars[i + 1] === "*") {
      const ce = text.indexOf("*/", i + 2);
      const e = ce < 0 ? n : ce + 2;
      for (let k = i; k < e; k++) chars[k] = " ";
      i = e;
    } else {
      i++;
    }
  }
  return chars.join("");
}

/** Free identifiers of a markup expression (over-approximate: block bindings are included). */
function expressionUses(text: string): SvelteSymbolUse[] {
  // Drop a logic-block / tag sigil such as `#each`, `:else if`, `@render`, `@const`.
  const code = blankJsLiterals(text).replace(/^\s*[#:/@][A-Za-z]+/, "");
  const out: SvelteSymbolUse[] = [];
  const re = /[A-Za-z_$][\w$]*/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(code)) !== null) {
    const name = m[0];
    const at = m.index;
    if (NOT_REFERENCES.has(name)) continue;
    const before = code[at - 1];
    if (before !== undefined && /[\w$]/.test(before)) continue;
    // Member access `a.b` / `a?.b` (but not spread `...b`).
    let k = at - 1;
    while (k >= 0 && isWs(code[k])) k--;
    if (code[k] === "." && code[k - 1] !== ".") continue;
    let j = at + name.length;
    while (j < code.length && isWs(code[j])) j++;
    out.push({ name, kind: code[j] === "(" ? "Calls" : "References" });
    if (name.length > 1 && name.startsWith("$") && !name.startsWith("$$") && !NON_STORE_DOLLAR.has(name)) {
      out.push({ name: name.slice(1), kind: "References" });
    }
  }
  return out;
}

function markupUses(text: string, imports: Map<string, ImportInfo>): { uses: SvelteSymbolUse[]; instantiates: string[] } {
  const sc = scan(text);
  const uses: SvelteSymbolUse[] = [];
  const instantiates: string[] = [];
  for (const e of sc.exprs) uses.push(...expressionUses(e.text));
  for (const d of sc.directives) uses.push({ name: d.name, kind: "References" });
  for (const r of sc.refs) {
    if (r.kind === "render") {
      uses.push({ name: r.name, kind: "Calls" });
      continue;
    }
    if (r.kind === "dynamic") {
      uses.push(...expressionUses(r.name));
      continue;
    }
    if (r.kind !== "component") continue;
    const root = /^[A-Za-z_$][\w$]*/.exec(r.name)?.[0];
    if (root === undefined) continue;
    uses.push({ name: root, kind: "Instantiates" });
    const imp = imports.get(root);
    if (imp && /\.svelte$/i.test(imp.source)) instantiates.push(imp.source);
  }
  return { uses, instantiates };
}

/** Statement text with every function-like block body replaced by `{}` (whitespace-normalised). */
function signatureText(node: ts.Node, sf: ts.SourceFile): string {
  const cuts: [number, number][] = [];
  const visit = (n: ts.Node): void => {
    if (ts.isFunctionLike(n)) {
      const body = (n as { body?: ts.Node }).body;
      if (body !== undefined && ts.isBlock(body)) {
        ts.forEachChild(n, (child) => {
          if (child !== body) visit(child);
        });
        cuts.push([body.getStart(sf, false), body.end]);
        return;
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  cuts.sort((a, b) => a[0] - b[0]);
  let out = "";
  let cur = node.getStart(sf, false);
  for (const [s, e] of cuts) {
    if (s < cur) continue;
    out += sf.text.slice(cur, s) + "{}";
    cur = e;
  }
  out += sf.text.slice(cur, node.end);
  return norm(out);
}

function leadingJsDoc(stmt: ts.Statement, sf: ts.SourceFile): string {
  const ranges = ts.getLeadingCommentRanges(sf.text, stmt.pos) ?? [];
  for (let k = ranges.length - 1; k >= 0; k--) {
    const r = ranges[k];
    if (r === undefined) continue;
    const t = sf.text.slice(r.pos, r.end);
    if (t.startsWith("/**") && !t.startsWith("/**/")) return t;
  }
  return "";
}

function renderPropLine(p: SvelteProp): string {
  return `prop ${p.name}${p.optional ? "?" : ""}:${p.type ?? "any"}${p.bindable ? " bindable" : ""}`;
}

function statementSurface(stmt: ts.Statement, scope: ScriptScope, info: StmtInfo): { surface: string; publicApi: boolean } {
  const c = statementContract(stmt, scope);
  const lines = [
    ...c.props.map(renderPropLine).sort(),
    ...(c.rest !== null ? ["rest_props"] : []),
    ...c.exports.map((e) => `export ${e.scope}:${e.name}`).sort(),
  ];
  const shapeKinds: SvelteSymbolKind[] = ["type", "interface", "enum"];
  if (shapeKinds.includes(info.kind) || (info.exported && info.kind !== "export")) {
    lines.push(`decl ${signatureText(stmt, scope.sf)}`);
  }
  return { surface: lines.join("\n"), publicApi: c.props.length > 0 || c.exports.length > 0 || c.rest !== null };
}

function analyzeInternal(internal: PartitionInternal): SvelteSymbolAnalysis[] {
  const runes = runesModeOf(internal);
  const scopes = scriptScopes(internal, runes);
  const imports = new Map<string, ImportInfo>();
  for (const s of internal.scripts) collectImports(s.sf, imports);
  const exportedSnippets = snippetNamesExportedFromModule(internal.scripts.find((s) => s.section === "module"));
  const snippetByStart = new Map(internal.scan.allSnippets.map((s) => [s.start, s]));

  return internal.symbols.map((sym): SvelteSymbolAnalysis => {
    const base: SvelteSymbolAnalysis = {
      id: sym.id,
      declares: [],
      uses: [],
      instantiates: [],
      surface: "",
      doc: "",
      namespace: sym.section,
      visibility: sym.exported ? "exported" : "private",
    };
    const st = internal.stmts.get(sym.id);
    if (st !== undefined) {
      const scope = scopes[st.script];
      if (scope === undefined) return base;
      const info = statementInfo(st.node, scope.sf);
      const declares = statementDeclares(st.node);
      const own = new Set(declares);
      const { surface, publicApi } = statementSurface(st.node, scope, info);
      return {
        ...base,
        declares,
        uses: scriptStatementUses(st.node).filter((u) => !own.has(u.name) || u.kind === "Calls"),
        surface,
        doc: leadingJsDoc(st.node, scope.sf),
        visibility: sym.exported || publicApi ? "exported" : "private",
      };
    }
    if (sym.kind === "script_open") {
      const generics = sym.attrs?.["generics"];
      const parts = [`script ${sym.section}`];
      if (sym.lang !== undefined) parts.push(`lang=${sym.lang}`);
      if (typeof generics === "string") parts.push(`generics=${norm(generics)}`);
      return { ...base, surface: parts.join(" ") };
    }
    if (sym.kind === "markup" || sym.kind === "snippet") {
      const { uses, instantiates } = markupUses(sym.text, imports);
      if (sym.kind === "markup") return { ...base, uses, instantiates };
      const sn = snippetByStart.get(sym.sig_start);
      const name = sn?.name ?? sym.name;
      const exported = sn?.topLevel === true && exportedSnippets.has(name);
      return {
        ...base,
        declares: [name],
        uses,
        instantiates,
        surface: `snippet ${name}${norm(sn?.params ?? "")}`,
        visibility: exported ? "exported" : "private",
      };
    }
    return base;
  });
}

function dedupeUses(uses: SvelteSymbolUse[]): SvelteSymbolUse[] {
  const seen = new Set<string>();
  const out: SvelteSymbolUse[] = [];
  for (const u of uses) {
    const k = `${u.name}\0${u.kind}`;
    if (seen.has(k)) continue;
    seen.add(k);
    out.push(u);
  }
  return out;
}

/** Partition, extract contracts, and analyse every symbol (declarations, uses, surface) in one parse. */
export function analyzeSvelte(source: string): SvelteAnalysis {
  const internal = partitionInternal(source);
  return {
    symbols: internal.symbols,
    diagnostics: internal.diagnostics,
    contracts: buildContracts(internal),
    analyses: analyzeInternal(internal).map((a) => ({ ...a, uses: dedupeUses(a.uses) })),
  };
}

// ---------------------------------------------------------------------------------------------
// SfcDialect implementation (`index.ts` loads `svelteDialect`)
// ---------------------------------------------------------------------------------------------

const LANGUAGE = "svelte";

function sha256Hex(input: string): string {
  return createHash("sha256").update(input, "utf8").digest("hex");
}

/** Container id of a repo-relative path (same scheme as the TS adapter: `ctr_` + sha256(path)[..12]). */
export function svelteContainerId(relPath: string): string {
  return `ctr_${sha256Hex(relPath).slice(0, 12)}`;
}

/** Stable symbol id of partition symbol `localId` (e.g. `instance/count`) in `relPath`. */
export function svelteSymbolId(relPath: string, localId: string): string {
  return `sym_${sha256Hex(`${relPath}:${LANGUAGE}:${localId}`).slice(0, 12)}`;
}

function makeContract(surface: string): Contract {
  return { contract_hash: sha256Hex(`${LANGUAGE}\0${surface}`), language: LANGUAGE, surface };
}

function withHashes(sv: Omit<SymbolVersion, "body_hash" | "version_hash">): SymbolVersion {
  const body_hash = sha256Hex(`body:${LANGUAGE}\0${sv.body}`);
  const payload = `ver:${sv.symbol_id}\0${sv.alive}\0${body_hash}\0${sv.kind}\0${sv.display_name}\0${sv.namespace}\0${sv.container_id}\0${sv.parent_id ?? ""}\0${sv.visibility}\0${sv.doc}\0${sv.contract.contract_hash}\0${sv.order_rank}`;
  return { ...sv, body_hash, version_hash: sha256Hex(payload) };
}

function containerHash(c: Omit<Container, "container_hash">): string {
  return sha256Hex(
    JSON.stringify([c.container_id, c.language, c.kind, c.path_meta, c.members, c.dep_order, c.external_imports ?? [], c.ordering_sensitive, c.order_ver]),
  );
}

/** Resolve a relative import specifier against a repo-relative POSIX path; null if bare / escaping. */
function resolveRelative(fromRel: string, spec: string): string | null {
  if (!spec.startsWith("./") && !spec.startsWith("../")) return null;
  const joined = path.posix.normalize(path.posix.join(path.posix.dirname(fromRel), spec));
  return joined.startsWith("../") || joined === ".." ? null : joined;
}

const RESOLVE_SUFFIXES = ["", ".ts", ".js", ".svelte.ts", ".svelte.js", ".mjs", ".mts", "/index.ts", "/index.js"];

function resolveOnDisk(repoRoot: string, rel: string): string | null {
  for (const suffix of RESOLVE_SUFFIXES) {
    const cand = `${rel}${suffix}`;
    try {
      if (fs.statSync(path.join(repoRoot, cand)).isFile()) return cand;
    } catch {
      // not found: try the next suffix
    }
  }
  return null;
}

function sortedEdges(edges: Map<string, DependencyEdge>): DependencyEdge[] {
  return [...edges.values()].sort((a, b) => (a.to === b.to ? a.kind.localeCompare(b.kind) : a.to.localeCompare(b.to)));
}

function addEdge(edges: Map<string, DependencyEdge>, to: string, kind: EdgeKind): void {
  edges.set(`${to}\0${kind}`, { to, kind });
}

/** Declaration kinds that can carry a component's props shape (`interface Props`, `type Props`). */
const PROPS_TYPE_KINDS: ReadonlySet<string> = new Set(["interface", "type"]);

/**
 * Symbols of a component that carry its props contract (targets of `Instantiates` edges): the
 * `$props()` / `export let` symbols, plus the in-file `interface` / `type` declarations they name
 * (transitively, e.g. `interface Props extends Base`). Without the type declarations a parent
 * would sit two hops away from `interface Props` (parent -> `$props()` -> `Props`), so adding a
 * required prop to `Props` would never re-check the parents that do not pass it.
 */
function propSurfaceTargets(
  members: readonly { id: string; surface: string; kind: string; refs: readonly string[] }[],
): string[] {
  const byId = new Map(members.map((m) => [m.id, m]));
  const out = members.filter((m) => /^(prop |rest_props)/m.test(m.surface)).map((m) => m.id);
  const seen = new Set(out);
  for (let i = 0; i < out.length; i++) {
    for (const to of byId.get(out[i] ?? "")?.refs ?? []) {
      const dep = byId.get(to);
      if (dep === undefined || seen.has(to) || !PROPS_TYPE_KINDS.has(dep.kind)) continue;
      seen.add(to);
      out.push(to);
    }
  }
  return out;
}

function readText(repoRoot: string, rel: string): string | null {
  try {
    return fs.readFileSync(path.join(repoRoot, rel), "utf8");
  } catch {
    return null;
  }
}

function importSvelteFiles(repoRoot: string, relPaths: readonly string[]): Snapshot {
  interface Loaded {
    rel: string;
    analysis: SvelteAnalysis;
    ids: string[];
    names: Map<string, string>;
  }
  const loaded: Loaded[] = [];
  for (const rel of relPaths) {
    const text = readText(repoRoot, rel);
    if (text === null) continue;
    const analysis = analyzeSvelte(text);
    const ids = analysis.symbols.map((s) => svelteSymbolId(rel, s.id));
    const names = new Map<string, string>();
    analysis.analyses.forEach((a, k) => {
      const id = ids[k];
      if (id === undefined) return;
      for (const nm of a.declares) if (!names.has(nm)) names.set(nm, id);
    });
    loaded.push({ rel, analysis, ids, names });
  }
  const propTargets = new Map<string, string[]>();
  for (const f of loaded) {
    propTargets.set(
      f.rel,
      propSurfaceTargets(
        f.analysis.analyses.map((a, k) => ({
          id: f.ids[k] ?? "",
          surface: a.surface,
          kind: f.analysis.symbols[k]?.kind ?? "",
          refs: a.uses.map((u) => f.names.get(u.name)).filter((to): to is string => to !== undefined),
        })),
      ),
    );
  }

  const symbols: Record<string, SymbolVersion> = {};
  const containers: Record<string, Container> = {};
  for (const f of loaded) {
    const ctrId = svelteContainerId(f.rel);
    f.analysis.symbols.forEach((sym, k) => {
      const a = f.analysis.analyses[k];
      const id = f.ids[k];
      if (a === undefined || id === undefined) return;
      const edges = new Map<string, DependencyEdge>();
      for (const u of a.uses) {
        const to = f.names.get(u.name);
        if (to !== undefined && to !== id) addEdge(edges, to, u.kind);
      }
      for (const spec of a.instantiates) {
        const target = resolveRelative(f.rel, spec);
        for (const to of (target !== null ? propTargets.get(target) : undefined) ?? []) addEdge(edges, to, "Instantiates");
      }
      symbols[id] = withHashes({
        symbol_id: id,
        alive: true,
        language: LANGUAGE,
        kind: sym.kind,
        display_name: sym.name,
        namespace: a.namespace,
        container_id: ctrId,
        parent_id: null,
        visibility: a.visibility,
        body: sym.text,
        doc: a.doc,
        contract: makeContract(a.surface),
        refs: sortedEdges(edges),
        order_rank: k,
        body_commit: "",
        meta_commit: "",
        last_commit: "",
        sym_ver: 0,
      });
    });

    const depOrder: DepOrderEntry[] = [];
    const external = new Set<string>();
    const seenDeps = new Set<string>();
    const internal = partitionInternal(reassembleSvelte(f.analysis.symbols));
    for (const s of internal.scripts) {
      for (const stmt of s.sf.statements) {
        if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
        const spec = stmt.moduleSpecifier.text;
        const rel = resolveRelative(f.rel, spec);
        if (rel === null) {
          if (!spec.startsWith(".") && !spec.startsWith("/")) external.add(spec);
          continue;
        }
        const onDisk = resolveOnDisk(repoRoot, rel);
        if (onDisk === null) continue;
        const dep = svelteContainerId(onDisk);
        if (seenDeps.has(dep)) continue;
        seenDeps.add(dep);
        depOrder.push({ container_id: dep, side_effect_only: stmt.importClause === undefined });
      }
    }
    const ctrBase: Omit<Container, "container_hash"> = {
      container_id: ctrId,
      language: LANGUAGE,
      kind: "component",
      path_meta: f.rel,
      members: [...f.ids],
      dep_order: depOrder,
      external_imports: [...external].sort(),
      ordering_sensitive: true,
      order_ver: 0,
    };
    containers[ctrId] = { ...ctrBase, container_hash: containerHash(ctrBase) };
  }
  return { snapshot_id: "", symbols, containers };
}

function analyzeSvelteSymbol(snapshot: Snapshot, symbolId: string): SymbolAnalysis {
  const sv = snapshot.symbols[symbolId];
  if (sv === undefined) throw new Error(`unknown symbol ${symbolId}`);
  const ctr = snapshot.containers[sv.container_id];
  const memberIds = (ctr?.members ?? []).filter((id) => id === symbolId || snapshot.symbols[id]?.alive === true);
  if (!memberIds.includes(symbolId)) memberIds.push(symbolId);
  const ranges: { id: string; start: number; end: number }[] = [];
  let text = "";
  for (const id of memberIds) {
    const body = snapshot.symbols[id]?.body ?? "";
    ranges.push({ id, start: text.length, end: text.length + body.length });
    text += body;
  }
  const ownerOf = (off: number): string | undefined => {
    for (const r of ranges) if (off >= r.start && off < r.end) return r.id;
    return ranges.length > 0 ? ranges[ranges.length - 1]?.id : undefined;
  };
  const analysis = analyzeSvelte(text);
  const owners = analysis.symbols.map((s) => ownerOf(s.sig_start));
  const names = new Map<string, string>();
  analysis.analyses.forEach((a, k) => {
    const owner = owners[k];
    if (owner === undefined) return;
    for (const nm of a.declares) if (!names.has(nm)) names.set(nm, owner);
  });

  const edges = new Map<string, DependencyEdge>();
  const surfaces: string[] = [];
  let doc = "";
  const fromRel = ctr?.path_meta ?? "";
  analysis.analyses.forEach((a, k) => {
    if (owners[k] !== symbolId) return;
    if (a.surface !== "") surfaces.push(a.surface);
    if (doc === "" && a.doc !== "") doc = a.doc;
    for (const u of a.uses) {
      const to = names.get(u.name);
      if (to !== undefined && to !== symbolId) addEdge(edges, to, u.kind);
    }
    for (const spec of a.instantiates) {
      const target = resolveRelative(fromRel, spec);
      if (target === null) continue;
      for (const c of Object.values(snapshot.containers)) {
        if (c.path_meta !== target || c.language !== LANGUAGE) continue;
        const targets = c.members
          .map((id) => snapshot.symbols[id])
          .filter((t): t is SymbolVersion => t !== undefined && t.alive)
          .map((t) => ({ id: t.symbol_id, surface: t.contract.surface, kind: t.kind, refs: t.refs.map((e) => e.to) }));
        for (const to of propSurfaceTargets(targets)) addEdge(edges, to, "Instantiates");
      }
    }
  });
  return { refs: sortedEdges(edges), contract: makeContract(surfaces.join("\n")), doc };
}

const SCRIPT_START = /^(import|export|let|const|var|function|async\s+function|class|abstract\s+class|interface|type\s+[A-Za-z_$]|enum|declare|namespace|module\s+[A-Za-z_$"']|\$:|using\s)/;

function looksLikeScriptStatement(trimmed: string): boolean {
  if (SCRIPT_START.test(trimmed) || trimmed.startsWith("/**") || trimmed.startsWith("//")) return true;
  if (trimmed.startsWith("<") || trimmed.startsWith("{")) return false;
  const sf = parseScript(trimmed, "ts");
  const diags = (sf as unknown as { parseDiagnostics?: unknown[] }).parseDiagnostics ?? [];
  if (diags.length > 0 || sf.statements.length !== 1) return false;
  const stmt = sf.statements[0];
  if (stmt === undefined || !ts.isExpressionStatement(stmt)) return stmt !== undefined;
  const e = stmt.expression;
  return ts.isCallExpression(e) || ts.isAwaitExpression(e) || (ts.isBinaryExpression(e) && e.operatorToken.kind >= ts.SyntaxKind.FirstAssignment && e.operatorToken.kind <= ts.SyntaxKind.LastAssignment);
}

function parseSvelteSymbol(body: string): ParsedSymbol {
  const trimmed = body.trim();
  let text = body;
  /** Lines the wrapper adds before `body`. */
  let lineShift = 0;
  /** Symbol kinds minted only by the wrapper, ignored when checking the body is one symbol. */
  let synthetic: SvelteSymbolKind[] = [];
  let wanted: SvelteSymbolKind[];
  if (/^<script[\s>/]/i.test(trimmed)) {
    if (!/<\/script\s*>$/i.test(trimmed)) {
      text = `${body}</script>`;
      synthetic = ["script_close"];
    }
    wanted = ["script_open"];
  } else if (/^<\/script\s*>$/i.test(trimmed)) {
    text = `<script>${body}`;
    synthetic = ["script_open"];
    wanted = ["script_close"];
  } else if (/^<style[\s>/]/i.test(trimmed)) {
    wanted = ["style"];
  } else if (/^<svelte:options[\s>/]/i.test(trimmed)) {
    wanted = ["options"];
  } else if (/^\{\s*#snippet\b/.test(trimmed)) {
    wanted = ["snippet"];
  } else if (looksLikeScriptStatement(trimmed)) {
    text = `<script lang="ts">\n${body}\n</script>`;
    lineShift = 1;
    synthetic = ["script_open", "script_close"];
    wanted = ["import", "function", "class", "variable", "type", "interface", "enum", "namespace", "reactive", "effect", "export", "statement"];
  } else {
    wanted = ["markup"];
  }
  const a = analyzeSvelte(text);
  const firstDiag = a.diagnostics[0];
  if (firstDiag !== undefined) {
    const bodyLines = body.split("\n").length;
    return { ok: false, syntax_error: { line: Math.min(bodyLines, Math.max(1, firstDiag.line - lineShift)), message: firstDiag.message } };
  }
  const real = a.symbols.map((s, k) => ({ s, k })).filter(({ s }) => !synthetic.includes(s.kind));
  const hit = real[0];
  if (hit === undefined || real.length !== 1 || !wanted.includes(hit.s.kind)) {
    return {
      ok: false,
      syntax_error: {
        line: 1,
        message: `body must be exactly one Svelte symbol (one top-level script statement, markup region, {#snippet}, <style>, <svelte:options> or <script> tag); found ${real.map(({ s }) => s.kind).join(", ") || "nothing"}`,
      },
    };
  }
  const an = a.analyses[hit.k];
  return {
    ok: true,
    kind: hit.s.kind,
    namespace: an?.namespace ?? hit.s.section,
    display_name: hit.s.name,
    visibility: an?.visibility ?? "private",
    contract: makeContract(an?.surface ?? ""),
    doc: an?.doc ?? "",
  };
}

/** Top-level blocks of a `.svelte` file: scripts, styles, `<svelte:options>` and markup regions. */
export function splitSvelteBlocks(source: string): SfcBlock[] {
  const lines = new LineIndex(source);
  const sc = scan(source);
  const blocks = [...sc.blocks].sort((a, b) => a.start - b.start);
  const out: SfcBlock[] = [];
  const pushMarkup = (start: number, end: number): void => {
    if (end <= start || isBlank(source.slice(start, end))) return;
    out.push({ kind: "template", tag: "template", lang: null, attrs: {}, start, end, content_start: start, content_end: end, content_line: lines.lineAt(start) });
  };
  let cur = 0;
  for (const b of blocks) {
    pushMarkup(cur, b.start);
    const tag = /^<([A-Za-z][\w:.-]*)/.exec(source.slice(b.start, b.start + 40))?.[1] ?? b.type;
    const lang = langOf(b.attrs) ?? null;
    const kind: SfcBlockKind = b.type === "script" ? (scriptSection(b.attrs) === "module" ? "script_module" : "script") : b.type === "style" ? "style" : "custom";
    out.push({
      kind,
      tag,
      lang,
      attrs: { ...b.attrs },
      start: b.start,
      end: b.end,
      content_start: b.openEnd,
      content_end: Math.max(b.openEnd, b.closeStart),
      content_line: lines.lineAt(b.openEnd),
    });
    cur = b.end;
  }
  pushMarkup(cur, source.length);
  return out;
}

/** The Svelte dialect consumed by `index.ts`. */
export const svelteDialect: SfcDialect = {
  id: "svelte",
  splitBlocks: (source: string): SfcBlock[] => splitSvelteBlocks(source),
  importFiles: (repoRoot: string, relPaths: readonly string[], _ctx: SfcContext): Snapshot => importSvelteFiles(repoRoot, relPaths),
  parseSymbol: (body: string, _ctx: SfcContext): ParsedSymbol => parseSvelteSymbol(body),
  analyzeSymbol: (snapshot: Snapshot, symbolId: string, _ctx: SfcContext): SymbolAnalysis => analyzeSvelteSymbol(snapshot, symbolId),
};
