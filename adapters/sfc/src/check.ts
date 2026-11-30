/**
 * Scoped validation for single-file components (`.vue`, `.svelte`, `.astro`): issue #13.
 *
 * Three layers, every finding mapped back to an exact SFC `symbol_id` plus a 1-based line
 * *within that symbol* (the engine's `Diagnostic.line` contract) through the container's
 * `SymbolMap` (byte ranges of the projected file -> symbol):
 *
 *  1. **Structure** (`scanSfc`): a framework-aware markup scanner reports unclosed / mismatched
 *     tags, unclosed top-level blocks (`<script>`, `<style>`, `<template>`, Astro `---` fence),
 *     duplicate Vue blocks, malformed attributes (unterminated quotes, missing values, stray
 *     characters, duplicates), unclosed `{{ }}` / `{ }` expressions, unbalanced Svelte
 *     `{#if}` / `{#each}` / `{#await}` / `{#key}` / `{#snippet}` blocks, misplaced `{:else}`, and
 *     syntax errors in template expressions. Styles (`checkStyleSyntax`) get brace / bracket /
 *     comment / string balance and `property: value` declaration checks.
 *  2. **Virtual TypeScript** (`projectVirtualTs`): each component's `<script>` / `<script setup>`
 *     (Vue), module + instance `<script>` (Svelte) or `---` frontmatter (Astro) is copied verbatim
 *     into a virtual `<file>.ts` module with framework ambients (`defineProps`, runes, `Astro`, ...)
 *     and a typed default export `{ readonly __sfcProps: Props }` derived from `defineProps<T>()`,
 *     runtime `defineProps({...})`, options-API `props`, `defineModel`, `$props()`, `export let`,
 *     or `interface Props`. Every child-component usage in the template becomes a generated
 *     prop-contract check against the child's `__sfcProps`, so prop type mismatches, unknown props
 *     (Svelte / Astro; Vue with `strictTemplates`) and missing required props are real TypeScript
 *     errors. `.vue` / `.svelte` / `.astro` imports resolve to the sibling virtual modules (relative
 *     paths and tsconfig `paths` aliases alike).
 *  3. **TypeScript LanguageService** checks the virtual modules (one long-lived service, so lib
 *     files and unchanged modules are reused between calls). Optionally (`SACE_SFC_EXTERNAL_CHECK=1`)
 *     `vue-tsc` / `svelte-check` / `astro check` from the repo's `node_modules/.bin` also run on a
 *     scratch mirror of the proposed state, and their output is mapped back the same way.
 *
 * Entry points: `validateScoped` (the `ValidateScopedFn` contract `index.ts` dispatches
 * `validate_scoped` to) and `checkSfcFiles` (file-level API, also used by tests).
 */
import ts from "typescript";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { projectContainer, projectParts } from "./project.js";
import { dialectOfLanguage, dialectOfPath } from "./protocol.js";
import type {
  Diagnostic,
  SfcContext,
  SfcDialectId,
  Snapshot,
  SymbolMapEntry,
  ValidateScopedFn,
} from "./protocol.js";

// ── Public types ────────────────────────────────────────────────────────────────────────────────

/** What layer produced a finding. `prop` = parent -> child prop contract violation. */
export type SfcIssueCategory = "type" | "prop" | "template" | "style" | "external";

/** A finding located by UTF-16 offset into one SFC source text. */
export interface SfcIssue {
  start: number;
  message: string;
  suggestion: string | null;
  category: SfcIssueCategory;
}

/** One SFC file to check. `map` is its projected `SymbolMap` (byte ranges of `text`). */
export interface SfcSourceFile {
  /** Repo-relative (or absolute) POSIX path, e.g. `src/App.vue`. */
  path: string;
  text: string;
  /** Byte ranges of `text` -> `symbol_id`. When absent, `symbol_id` falls back to `path`. */
  map?: readonly SymbolMapEntry[];
  /** Defaults to `dialectOfPath(path)`. */
  dialect?: SfcDialectId;
}

/** A `Diagnostic` plus where it sits in the SFC file and which layer produced it. */
export interface SfcCheckDiagnostic extends Diagnostic {
  /** Path as given in `SfcSourceFile.path`. */
  file: string;
  /** 1-based line in the whole SFC file. */
  source_line: number;
  /** 1-based UTF-16 column in that line. */
  column: number;
  category: SfcIssueCategory;
  /** TypeScript error code for `type` / `prop` diagnostics, else `null`. */
  code: number | null;
}

export interface SfcCheckOptions {
  /** Directory relative paths resolve against (repo root). Default `process.cwd()`. */
  root?: string;
  /** Compiler options; default: `<root>/tsconfig.json` (when present) over built-in defaults. */
  compilerOptions?: ts.CompilerOptions;
  /** Read `<root>/tsconfig.json` when `compilerOptions` is not given. Default true. */
  useTsconfig?: boolean;
  /** Run the TypeScript layer. Default true. */
  typeCheck?: boolean;
  /** Only report diagnostics for these paths (others are still loaded for import resolution). */
  reportFiles?: readonly string[];
  /** Also report `prop` diagnostics of files that import any `reportFiles` component. Default true. */
  reportDependents?: boolean;
  /** Vue: also reject undeclared props (otherwise they are fallthrough attributes). */
  strictTemplates?: boolean;
  /** Keep "Cannot find module" errors for bare package specifiers. Default false. */
  reportMissingPackages?: boolean;
}

/** One top-level region found by `scanSfc`. Offsets are UTF-16 indices into the source. */
export interface SfcScanBlock {
  kind: "script" | "script_setup" | "script_module" | "frontmatter" | "template" | "style" | "custom";
  tag: string;
  lang: string | null;
  attrs: Record<string, string | true>;
  start: number;
  end: number;
  content_start: number;
  content_end: number;
  /** False when the closing tag / fence is missing (content then runs to EOF). */
  closed: boolean;
}

export interface SfcMarkupAttr {
  name: string;
  name_start: number;
  /** Raw value (without quotes / braces), `null` for bare attributes. */
  value: string | null;
  value_start: number;
  kind: "static" | "expr" | "spread" | "shorthand" | "mixed" | "bool";
}

export interface SfcMarkupElement {
  name: string;
  start: number;
  name_start: number;
  attrs: SfcMarkupAttr[];
  /** Names visible in this element from enclosing `v-for` / `v-slot` / `{#each}` / `.map(x =>`... */
  scope: string[];
  /** Svelte `{#snippet name()}` blocks passed directly as children (snippet props). */
  snippets: Array<{ name: string; start: number }>;
  depth: number;
}

export interface SfcScan {
  dialect: SfcDialectId;
  blocks: SfcScanBlock[];
  elements: SfcMarkupElement[];
  issues: SfcIssue[];
}

/** One mapped slice of a virtual module. */
export interface VirtualSegment {
  v_start: number;
  v_end: number;
  /** `copy`: 1:1 source text at `s_start`; `anchor`: generated text pinned to `s_start`. */
  mode: "copy" | "anchor";
  s_start: number;
  region: "script" | "template" | "prop";
  /** Copied from a non-TS `<script>` (semantic errors there are not reported). */
  js: boolean;
  /** For prop-contract segments: `<Tag>` and the prop name. */
  component?: string;
  prop?: string;
}

export interface VirtualTsModule {
  /** Absolute virtual file name (`<abs sfc path>.ts` / `.tsx`). */
  fileName: string;
  code: string;
  segments: VirtualSegment[];
  /** Component import local name -> module specifier, for SFC specifiers only. */
  componentImports: Record<string, string>;
}

/** One error line of an external checker's output. `line` / `column` are 1-based. */
export interface ExternalIssue {
  file: string;
  line: number;
  column: number;
  message: string;
  code: string | null;
}

export type ExternalTool = "vue-tsc" | "svelte-check" | "astro";

// ── Small helpers ───────────────────────────────────────────────────────────────────────────────

const VOID_ELEMENTS: ReadonlySet<string> = new Set([
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
]);

/** Elements whose end tag HTML lets you omit. */
const OPTIONAL_END: ReadonlySet<string> = new Set([
  "p", "li", "dt", "dd", "option", "optgroup", "tr", "td", "th", "thead", "tbody", "tfoot", "colgroup",
  "rt", "rp", "caption", "html", "head", "body",
]);

const RESERVED: ReadonlySet<string> = new Set([
  "in", "of", "as", "let", "const", "var", "true", "false", "null", "undefined", "this", "new", "typeof",
  "instanceof", "void", "function", "return", "if", "else", "for", "while", "do", "switch", "case", "default",
  "break", "continue", "try", "catch", "finally", "throw", "class", "extends", "super", "import", "export",
  "yield", "await", "delete", "with", "enum", "static", "string", "number", "boolean", "any", "unknown",
  "never", "object", "symbol", "bigint", "then", "async", "keyof", "readonly", "is", "type", "interface",
  "implements", "package", "private", "protected", "public", "debugger", "arguments", "eval",
]);

const SVELTE_BLOCKS: ReadonlySet<string> = new Set(["if", "each", "await", "key", "snippet"]);

const SFC_EXT_RE = /\.(vue|svelte|astro)$/i;

function isWs(c: string): boolean {
  return c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f";
}

function isTagStartChar(c: string): boolean {
  return /[A-Za-z]/.test(c);
}

function sameTag(a: string, b: string): boolean {
  return a === b || a.toLowerCase() === b.toLowerCase();
}

/** Identifiers declared by a binding-ish text (`(item, i)`, `{ a, b: c }`, `[x, y = 1]`). */
function identifiersIn(text: string): string[] {
  const stripped = text.replace(/(["'`])(?:\\.|(?!\1)[^\\])*\1/g, "").replace(/:\s*[^,}\])=]+/g, (m) => {
    // `{ a: b }` keeps `b`; a type annotation `x: string` drops `string` (both harmless as `any`).
    const after = m.slice(1).trim();
    return /^[A-Za-z_$][\w$]*$/.test(after) ? ` ${after}` : "";
  });
  const out: string[] = [];
  const re = /(?<![\w$.])[A-Za-z_$][\w$]*/g;
  for (let m = re.exec(stripped); m; m = re.exec(stripped)) {
    if (!RESERVED.has(m[0]) && !out.includes(m[0])) out.push(m[0]);
  }
  return out;
}

function camelize(name: string): string {
  return name.replace(/-([a-z0-9])/g, (_m, c: string) => c.toUpperCase());
}

function pascalize(name: string): string {
  const c = camelize(name);
  return c.charAt(0).toUpperCase() + c.slice(1);
}

/** Index of the quote that closes the JS string starting at `i`, plus one; stops at newline. */
function skipString(src: string, i: number, end: number): number {
  const q = src.charAt(i);
  let j = i + 1;
  while (j < end) {
    const ch = src.charAt(j);
    if (ch === "\\") {
      j += 2;
      continue;
    }
    if (ch === q) return j + 1;
    if (ch === "\n") return j;
    j++;
  }
  return end;
}

function skipTemplateLiteral(src: string, i: number, end: number): number {
  let j = i + 1;
  while (j < end) {
    const ch = src.charAt(j);
    if (ch === "\\") {
      j += 2;
      continue;
    }
    if (ch === "`") return j + 1;
    if (ch === "$" && src.charAt(j + 1) === "{") {
      const k = skipJs(src, j + 2, end);
      if (k < 0) return end;
      j = k + 1;
      continue;
    }
    j++;
  }
  return end;
}

/** `i` is just after `{`; returns the index of the matching `}` or -1. JS strings/comments aware. */
function skipJs(src: string, i: number, end: number): number {
  let depth = 1;
  while (i < end) {
    const c = src.charAt(i);
    if (c === "'" || c === '"') {
      i = skipString(src, i, end);
      continue;
    }
    if (c === "`") {
      i = skipTemplateLiteral(src, i, end);
      continue;
    }
    if (c === "/") {
      const n = src.charAt(i + 1);
      if (n === "/") {
        const e = src.indexOf("\n", i);
        i = e < 0 || e > end ? end : e;
        continue;
      }
      if (n === "*") {
        const e = src.indexOf("*/", i + 2);
        i = e < 0 || e > end ? end : e + 2;
        continue;
      }
    }
    if (c === "{") depth++;
    else if (c === "}") {
      depth--;
      if (depth === 0) return i;
    }
    i++;
  }
  return -1;
}

/** Parse errors of `text` as a standalone expression: `[offset in text, message]` or null. */
function expressionSyntaxError(text: string): [number, string] | null {
  const sf = ts.createSourceFile("__expr.ts", `(${text}\n)`, ts.ScriptTarget.Latest, false, ts.ScriptKind.TS);
  const diags = (sf as unknown as { parseDiagnostics?: readonly ts.DiagnosticWithLocation[] }).parseDiagnostics;
  const first = diags?.[0];
  if (!first) return null;
  return [Math.min(Math.max(first.start - 1, 0), text.length), ts.flattenDiagnosticMessageText(first.messageText, " ")];
}

// ── Markup scanner ──────────────────────────────────────────────────────────────────────────────

interface Elem extends SfcMarkupElement {
  parent: Elem | null;
}

interface CloseTag {
  name: string;
  start: number;
  end: number;
}

interface NodesResult {
  pos: number;
  close?: CloseTag;
}

class MarkupScanner {
  readonly elements: Elem[] = [];
  readonly roots: Elem[] = [];
  /** Raw-text root elements with their content range and whether they were closed. */
  readonly raw = new Map<Elem, { content_start: number; content_end: number; end: number; closed: boolean }>();
  readonly issues: SfcIssue[];
  private readonly src: string;
  private readonly fw: SfcDialectId;

  constructor(src: string, fw: SfcDialectId, issues: SfcIssue[]) {
    this.src = src;
    this.fw = fw;
    this.issues = issues;
  }

  private issue(start: number, message: string, suggestion: string | null = null): void {
    this.issues.push({ start, message, suggestion, category: "template" });
  }

  private checkExpr(start: number, text: string, what: string): void {
    if (text.trim() === "") {
      this.issue(start, `Empty ${what}`, "Provide an expression");
      return;
    }
    const err = expressionSyntaxError(text);
    if (err) this.issue(start + err[0], `Invalid ${what}: ${err[1]}`, null);
  }

  private isRawTag(name: string, parent: Elem | null, attrs: SfcMarkupAttr[]): boolean {
    const lower = name.toLowerCase();
    if (this.fw === "vue" && parent === null) {
      if (lower !== "template") return true;
      const lang = attrs.find((a) => a.name === "lang")?.value;
      return lang !== undefined && lang !== null && lang !== "html";
    }
    return lower === "script" || lower === "style";
  }

  /** Scan nodes in `[i, end)` until EOF or a closing tag (returned unconsumed). */
  parseNodes(i: number, end: number, parent: Elem | null, scope: string[], root: boolean): NodesResult {
    const src = this.src;
    while (i < end) {
      const c = src.charAt(i);
      if (c === "<") {
        if (src.startsWith("<!--", i)) {
          const e = src.indexOf("-->", i + 4);
          if (e < 0 || e + 3 > end) {
            this.issue(i, "Unclosed HTML comment '<!--'", "Close the comment with '-->'");
            return { pos: end };
          }
          i = e + 3;
          continue;
        }
        if (src.charAt(i + 1) === "/") {
          const m = /<\/\s*([A-Za-z][\w:.-]*)?\s*/y;
          m.lastIndex = i;
          const mm = m.exec(src);
          const name = mm?.[1] ?? "";
          let j = i + (mm?.[0].length ?? 2);
          if (src.charAt(j) !== ">") {
            const gt = src.indexOf(">", j);
            this.issue(i, `Malformed closing tag '</${name}'`, "End the closing tag with '>'");
            j = gt < 0 || gt >= end ? end - 1 : gt;
          }
          return { pos: i, close: { name, start: i, end: Math.min(j + 1, end) } };
        }
        if (src.charAt(i + 1) === "!") {
          const e = src.indexOf(">", i);
          i = e < 0 || e >= end ? end : e + 1;
          continue;
        }
        if (isTagStartChar(src.charAt(i + 1)) || (this.fw === "astro" && src.charAt(i + 1) === ">")) {
          i = this.parseElement(i, end, parent, scope);
          continue;
        }
        i++;
        continue;
      }
      if (!root || this.fw !== "vue") {
        if (this.fw === "vue" && src.startsWith("{{", i)) {
          const e = src.indexOf("}}", i + 2);
          if (e < 0 || e + 2 > end) {
            this.issue(i, "Unclosed interpolation '{{'", "Close it with '}}'");
            return { pos: end };
          }
          this.checkExpr(i + 2, src.slice(i + 2, e), "interpolation expression");
          i = e + 2;
          continue;
        }
        if (c === "{" && this.fw === "svelte") {
          const r = this.parseSvelteTag(i, end, parent, scope);
          if (r.close) return r;
          i = r.pos;
          continue;
        }
        if (c === "{" && this.fw === "astro") {
          i = this.scanAstroJs(i + 1, end, scope);
          continue;
        }
      }
      i++;
    }
    return { pos: end };
  }

  private newElem(name: string, start: number, nameStart: number, parent: Elem | null, scope: string[]): Elem {
    return {
      name,
      start,
      name_start: nameStart,
      attrs: [],
      scope: [...scope],
      snippets: [],
      depth: parent ? parent.depth + 1 : 0,
      parent,
    };
  }

  /** Parse an element starting at `<`; returns the index after it (and its children). */
  parseElement(i: number, end: number, parent: Elem | null, scope: string[]): number {
    const src = this.src;
    const nameRe = /[A-Za-z][\w:.-]*/y;
    nameRe.lastIndex = i + 1;
    const nm = nameRe.exec(src);
    const name = nm ? nm[0] : "";
    const el = this.newElem(name, i, i + 1, parent, scope);
    let j = i + 1 + name.length;
    let selfClosing = false;
    let truncated = false;
    const seen = new Set<string>();
    for (;;) {
      while (j < end && isWs(src.charAt(j))) j++;
      if (j >= end) {
        this.issue(i, `Unclosed start tag <${name}>`, "Finish the tag with '>'");
        this.register(el, parent);
        return end;
      }
      const ch = src.charAt(j);
      if (ch === ">") {
        j++;
        break;
      }
      if (ch === "/" && src.charAt(j + 1) === ">") {
        selfClosing = true;
        j += 2;
        break;
      }
      if (ch === "/") {
        j++;
        continue;
      }
      if (ch === "<") {
        this.issue(i, `Unclosed start tag <${name}>: found '<' before '>'`, "Finish the tag with '>'");
        truncated = true;
        break;
      }
      if (ch === "{" && this.fw !== "vue") {
        const e = skipJs(src, j + 1, end);
        if (e < 0) {
          this.issue(j, `Unclosed '{' in attributes of <${name}>`, "Close the expression with '}'");
          this.register(el, parent);
          return end;
        }
        const inner = src.slice(j + 1, e);
        const lead = inner.length - inner.trimStart().length;
        const trimmed = inner.trim();
        if (trimmed.startsWith("...")) {
          el.attrs.push({ name: "...", name_start: j, value: trimmed.slice(3), value_start: j + 1 + lead + 3, kind: "spread" });
        } else {
          el.attrs.push({ name: trimmed, name_start: j + 1 + lead, value: trimmed, value_start: j + 1 + lead, kind: "shorthand" });
          if (!/^[A-Za-z_$][\w$]*$/.test(trimmed)) this.issue(j, `Malformed shorthand attribute '{${trimmed}}'`, null);
        }
        j = e + 1;
        continue;
      }
      if (ch === '"' || ch === "'" || ch === "=") {
        this.issue(j, `Malformed attribute in <${name}>: unexpected '${ch}'`, "Attribute names cannot start with quotes or '='");
        if (ch !== "=") {
          const close = src.indexOf(ch, j + 1);
          j = close < 0 || close >= end ? j + 1 : close + 1;
        } else j++;
        continue;
      }
      const nameStart = j;
      while (j < end) {
        const c2 = src.charAt(j);
        if (isWs(c2) || c2 === ">" || c2 === "=" || c2 === '"' || c2 === "'" || c2 === "<") break;
        if (c2 === "/" && src.charAt(j + 1) === ">") break;
        if (c2 === "{" && this.fw !== "vue") break;
        j++;
      }
      const attrName = src.slice(nameStart, j);
      let k = j;
      while (k < end && isWs(src.charAt(k))) k++;
      const attr: SfcMarkupAttr = { name: attrName, name_start: nameStart, value: null, value_start: nameStart, kind: "bool" };
      if (src.charAt(k) === "=") {
        k++;
        while (k < end && isWs(src.charAt(k))) k++;
        const v = src.charAt(k);
        if (v === '"' || v === "'") {
          const close = src.indexOf(v, k + 1);
          if (close < 0 || close >= end) {
            this.issue(k, `Unterminated value for attribute '${attrName}' in <${name}>`, `Close the value with ${v}`);
            this.register(el, parent);
            return end;
          }
          attr.value = src.slice(k + 1, close);
          attr.value_start = k + 1;
          attr.kind = "static";
          if (this.fw !== "vue" && attr.value.includes("{")) {
            const t = attr.value.trim();
            const inner = t.startsWith("{") ? skipJs(t, 1, t.length) : -2;
            if (inner === t.length - 1) {
              const lead = attr.value.indexOf("{");
              attr.value = t.slice(1, -1);
              attr.value_start = k + 1 + lead + 1;
              attr.kind = "expr";
            } else attr.kind = "mixed";
            this.checkBraces(attr.value, attr.value_start, attrName);
          }
          j = close + 1;
          const after = src.charAt(j);
          if (j < end && !isWs(after) && after !== ">" && after !== "/") {
            this.issue(j, `Missing whitespace between attributes of <${name}> after '${attrName}'`, null);
          }
        } else if (v === "{" && this.fw !== "vue") {
          const e = skipJs(src, k + 1, end);
          if (e < 0) {
            this.issue(k, `Unclosed '{' in value of attribute '${attrName}'`, "Close the expression with '}'");
            this.register(el, parent);
            return end;
          }
          attr.value = src.slice(k + 1, e);
          attr.value_start = k + 1;
          attr.kind = "expr";
          j = e + 1;
        } else if (k >= end || v === ">" || isWs(v) || (v === "/" && src.charAt(k + 1) === ">")) {
          this.issue(nameStart, `Malformed attribute '${attrName}' in <${name}>: missing value after '='`, "Give the attribute a value or drop the '='");
          j = k;
        } else {
          const vs = k;
          while (k < end && !isWs(src.charAt(k)) && src.charAt(k) !== ">") {
            if (src.charAt(k) === "/" && src.charAt(k + 1) === ">") break;
            k++;
          }
          attr.value = src.slice(vs, k);
          attr.value_start = vs;
          attr.kind = "static";
          if (/["'<=`]/.test(attr.value)) {
            this.issue(vs, `Malformed unquoted value for attribute '${attrName}' in <${name}>`, "Quote the attribute value");
          }
          j = k;
        }
      }
      if (attrName !== "") {
        if (seen.has(attrName)) this.issue(nameStart, `Duplicate attribute '${attrName}' in <${name}>`, "Remove one of them");
        seen.add(attrName);
        el.attrs.push(attr);
      } else if (j === nameStart) {
        j++;
      }
    }

    // Scope introduced by this element (applies to the element and its children).
    const childScope = [...scope];
    for (const a of el.attrs) {
      if (this.fw === "vue") this.vueAttrChecks(a, childScope);
      else if (this.fw === "svelte") this.svelteAttrChecks(a, childScope);
    }
    el.scope = childScope;
    this.register(el, parent);

    if (truncated || selfClosing || VOID_ELEMENTS.has(name.toLowerCase())) return j;

    if (this.isRawTag(name, parent, el.attrs)) {
      const closeRe = new RegExp(`</${name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*>`, "ig");
      closeRe.lastIndex = j;
      const m = closeRe.exec(src);
      if (!m || m.index >= end) {
        const what = parent === null ? `<${name}> block` : `<${name}> element`;
        this.issue(i, `Unclosed ${what}`, `Add </${name}>`);
        this.raw.set(el, { content_start: j, content_end: end, end, closed: false });
        return end;
      }
      this.raw.set(el, { content_start: j, content_end: m.index, end: m.index + m[0].length, closed: true });
      return m.index + m[0].length;
    }

    const contentStart = j;
    const r = this.parseChildrenOf(el, j, end, childScope);
    if (parent === null) this.raw.set(el, { content_start: contentStart, content_end: r.contentEnd, end: r.pos, closed: r.closed });
    return r.pos;
  }

  private register(el: Elem, parent: Elem | null): void {
    this.elements.push(el);
    if (parent === null) this.roots.push(el);
  }

  private checkBraces(text: string, start: number, attrName: string): void {
    let i = 0;
    while (i < text.length) {
      const c = text.charAt(i);
      if (c === "{") {
        const e = skipJs(text, i + 1, text.length);
        if (e < 0) {
          this.issue(start + i, `Unclosed '{' in value of attribute '${attrName}'`, "Close the expression with '}'");
          return;
        }
        i = e + 1;
        continue;
      }
      if (c === "}") {
        this.issue(start + i, `Unexpected '}' in value of attribute '${attrName}'`, null);
        return;
      }
      i++;
    }
  }

  /** Children of `el` until its closing tag; handles mismatched / implicitly closed tags. */
  private parseChildrenOf(el: Elem, j: number, end: number, scope: string[]): { pos: number; contentEnd: number; closed: boolean } {
    const isBlock = el.name.startsWith("#");
    const label = isBlock ? `{${el.name}} block` : `<${el.name}> element`;
    const closeHint = isBlock ? `Add {/${el.name.slice(1)}}` : `Add </${el.name}>`;
    for (;;) {
      const r = this.parseNodes(j, end, el, scope, false);
      if (!r.close) {
        if (isBlock || !OPTIONAL_END.has(el.name.toLowerCase())) {
          this.issue(el.start, `Unclosed ${label}`, closeHint);
        }
        return { pos: r.pos, contentEnd: r.pos, closed: false };
      }
      const close = r.close;
      if (sameTag(close.name, el.name)) return { pos: close.end, contentEnd: close.start, closed: true };
      let anc = el.parent;
      while (anc && !sameTag(anc.name, close.name)) anc = anc.parent;
      if (anc) {
        if (isBlock || !OPTIONAL_END.has(el.name.toLowerCase())) {
          this.issue(el.start, `Unclosed ${label} (found ${this.closeText(close.name)} first)`, closeHint);
        }
        return { pos: r.pos, contentEnd: r.pos, closed: false };
      }
      this.issue(close.start, `Unexpected ${this.closeText(close.name)}: no matching opening ${close.name.startsWith("#") ? "block" : "tag"}`, `Remove it or add a matching ${close.name.startsWith("#") ? `{${close.name}}` : `<${close.name}>`}`);
      j = close.end;
    }
  }

  private closeText(name: string): string {
    return name.startsWith("#") ? `{/${name.slice(1)}}` : `</${name}>`;
  }

  private vueAttrChecks(a: SfcMarkupAttr, scope: string[]): void {
    const n = a.name;
    if (a.value === null) return;
    if (n === "v-for") {
      const m = /^\s*(\([^)]*\)|[^\s]+?)\s+(?:in|of)\s+([\s\S]+)$/.exec(a.value);
      if (!m) {
        this.issue(a.value_start, `Malformed v-for expression '${a.value.trim()}'`, "Use 'item in items' or '(item, index) in items'");
        return;
      }
      scope.push(...identifiersIn(m[1] ?? ""));
      const rhs = m[2] ?? "";
      this.checkExpr(a.value_start + a.value.indexOf(rhs), rhs, "v-for source expression");
      return;
    }
    if (n.startsWith("v-slot") || n.startsWith("#") || n === "slot-scope") {
      scope.push(...identifiersIn(a.value));
      return;
    }
    if (n.startsWith("@") || n.startsWith("v-on")) return;
    if (/^(?::|v-bind(?::|$)|v-(?:if|else-if|show|html|text|model)(?::|$|\.))/.test(n)) {
      if (n.startsWith(":") || n.startsWith("v-bind")) {
        if (/^(?::|v-bind:)\[/.test(n)) return;
      }
      this.checkExpr(a.value_start, a.value, `expression in '${n}'`);
    }
  }

  private svelteAttrChecks(a: SfcMarkupAttr, scope: string[]): void {
    if (a.name.startsWith("let:")) {
      scope.push(...(a.value !== null && a.kind === "expr" ? identifiersIn(a.value) : identifiersIn(a.name.slice(4))));
      return;
    }
    if ((a.kind === "expr" || a.kind === "spread") && a.value !== null) {
      this.checkExpr(a.value_start, a.value, `expression in '${a.name}'`);
    }
  }

  /** Svelte `{...}` at `i`: expression, block open/continue/close, or `{@...}` tag. */
  private parseSvelteTag(i: number, end: number, parent: Elem | null, scope: string[]): NodesResult {
    const src = this.src;
    const e = skipJs(src, i + 1, end);
    if (e < 0) {
      this.issue(i, "Unclosed '{' expression", "Close it with '}'");
      return { pos: end };
    }
    const raw = src.slice(i + 1, e);
    const lead = raw.length - raw.trimStart().length;
    const inner = raw.trim();
    const innerStart = i + 1 + lead;
    if (inner.startsWith("#")) {
      const m = /^#(\w+)\s*([\s\S]*)$/.exec(inner);
      const kind = m?.[1] ?? "";
      const rest = m?.[2] ?? "";
      const restStart = innerStart + inner.length - rest.length;
      if (!SVELTE_BLOCKS.has(kind)) {
        this.issue(i, `Unknown block {#${kind}}`, "Use {#if}, {#each}, {#await}, {#key} or {#snippet}");
        return { pos: e + 1 };
      }
      const block = this.newElem(`#${kind}`, i, i + 2, parent, scope);
      const childScope = [...scope];
      if (kind === "if" || kind === "key") this.checkExpr(restStart, rest, `{#${kind}} expression`);
      else if (kind === "each") {
        const as = /\s+as\s+/.exec(rest);
        if (!as) this.issue(i, "Malformed {#each}: expected '{#each items as item}'", null);
        else {
          this.checkExpr(restStart, rest.slice(0, as.index), "{#each} expression");
          childScope.push(...identifiersIn(rest.slice(as.index + as[0].length).replace(/\([^)]*\)\s*$/, "")));
        }
      } else if (kind === "await") {
        const t = /\s+(then|catch)\b([\s\S]*)$/.exec(rest);
        this.checkExpr(restStart, t ? rest.slice(0, t.index) : rest, "{#await} expression");
        if (t) childScope.push(...identifiersIn(t[2] ?? ""));
      } else if (kind === "snippet") {
        const sm = /^([A-Za-z_$][\w$]*)\s*(?:<[^>]*>)?\s*\(([\s\S]*)\)\s*$/.exec(rest);
        if (!sm) this.issue(i, "Malformed {#snippet}: expected '{#snippet name(params)}'", null);
        else {
          childScope.push(...identifiersIn(sm[2] ?? ""));
          if (parent && /^[A-Z]/.test(parent.name)) parent.snippets.push({ name: sm[1] ?? "", start: restStart });
        }
      }
      block.scope = childScope;
      this.elements.push(block);
      const r = this.parseChildrenOf(block, e + 1, end, childScope);
      return { pos: r.pos };
    }
    if (inner.startsWith(":")) {
      const m = /^:(\w+)(?:\s+if\b)?\s*([\s\S]*)$/.exec(inner);
      const kw = m?.[1] ?? "";
      let blk = parent;
      while (blk && !blk.name.startsWith("#")) blk = blk.parent;
      const allowed = kw === "else" ? ["#if", "#each"] : kw === "then" || kw === "catch" ? ["#await"] : [];
      if (allowed.length === 0) this.issue(i, `Unknown block continuation {:${kw}}`, null);
      else if (!blk || !allowed.includes(blk.name)) {
        this.issue(i, `{:${kw}} is not allowed here: it must be directly inside ${allowed.map((a) => `{${a}}`).join(" or ")}`, null);
      } else if (kw === "then" || kw === "catch") scope.push(...identifiersIn(m?.[2] ?? ""));
      else if (/^:else\s+if\b/.test(inner)) {
        const cond = inner.replace(/^:else\s+if\s*/, "");
        this.checkExpr(innerStart + inner.length - cond.length, cond, "{:else if} expression");
      }
      return { pos: e + 1 };
    }
    if (inner.startsWith("/")) {
      const name = /^\/(\w*)/.exec(inner)?.[1] ?? "";
      return { pos: i, close: { name: `#${name}`, start: i, end: e + 1 } };
    }
    if (inner.startsWith("@")) {
      const m = /^@(\w+)\s*([\s\S]*)$/.exec(inner);
      const kw = m?.[1] ?? "";
      const rest = m?.[2] ?? "";
      const restStart = innerStart + inner.length - rest.length;
      if (kw === "html" || kw === "render") this.checkExpr(restStart, rest, `{@${kw}} expression`);
      else if (kw === "const") scope.push(...identifiersIn(rest.split("=")[0] ?? ""));
      else if (kw !== "debug" && kw !== "attach") this.issue(i, `Unknown tag {@${kw}}`, null);
      return { pos: e + 1 };
    }
    this.checkExpr(innerStart, inner, "expression");
    return { pos: e + 1 };
  }

  /** Astro `{ ... }` expression starting after `{`: JS with embedded JSX-like markup. */
  private scanAstroJs(i: number, end: number, scope: string[]): number {
    const src = this.src;
    const open = i - 1;
    const local = [...scope];
    let depth = 1;
    while (i < end) {
      const c = src.charAt(i);
      if (c === "'" || c === '"') {
        i = skipString(src, i, end);
        continue;
      }
      if (c === "`") {
        i = skipTemplateLiteral(src, i, end);
        continue;
      }
      if (c === "/" && src.charAt(i + 1) === "/") {
        const e = src.indexOf("\n", i);
        i = e < 0 || e > end ? end : e;
        continue;
      }
      if (c === "/" && src.charAt(i + 1) === "*") {
        const e = src.indexOf("*/", i + 2);
        i = e < 0 || e > end ? end : e + 2;
        continue;
      }
      if (c === "{") depth++;
      else if (c === "}") {
        depth--;
        if (depth === 0) return i + 1;
      } else if (c === "=" && src.charAt(i + 1) === ">") {
        local.push(...arrowParams(src, open + 1, i));
      } else if (c === "<" && (isTagStartChar(src.charAt(i + 1)) || src.charAt(i + 1) === ">")) {
        const before = src.slice(open + 1, i).trimEnd();
        const prev = before.charAt(before.length - 1);
        if (before === "" || "(,=:?&|{[!;>".includes(prev) || /\breturn$/.test(before)) {
          i = this.parseElement(i, end, null, local);
          continue;
        }
      }
      i++;
    }
    this.issue(open, "Unclosed '{' expression", "Close it with '}'");
    return end;
  }
}

/** Parameters of the arrow function whose `=>` is at `arrow` (searching back to `from`). */
function arrowParams(src: string, from: number, arrow: number): string[] {
  let k = arrow - 1;
  while (k >= from && isWs(src.charAt(k))) k--;
  if (src.charAt(k) === ")") {
    let depth = 0;
    for (let p = k; p >= from; p--) {
      const ch = src.charAt(p);
      if (ch === ")") depth++;
      else if (ch === "(") {
        depth--;
        if (depth === 0) return identifiersIn(src.slice(p + 1, k));
      }
    }
    return [];
  }
  const m = /[A-Za-z_$][\w$]*$/.exec(src.slice(from, k + 1));
  return m ? identifiersIn(m[0]) : [];
}

function attrMap(attrs: readonly SfcMarkupAttr[]): Record<string, string | true> {
  const out: Record<string, string | true> = {};
  for (const a of attrs) {
    if (a.kind === "spread" || a.kind === "shorthand") continue;
    out[a.name] = a.value === null ? true : a.value;
  }
  return out;
}

/**
 * Scan one SFC source: top-level blocks, markup elements (with scopes), and structural issues of
 * the template and of every `<style>` block.
 */
export function scanSfc(text: string, dialect: SfcDialectId): SfcScan {
  const issues: SfcIssue[] = [];
  const scanner = new MarkupScanner(text, dialect, issues);
  const blocks: SfcScanBlock[] = [];
  let markupStart = 0;
  if (dialect === "astro") {
    const open = /^\s*---[^\S\n]*\r?\n?/.exec(text);
    if (open && text.trimStart().startsWith("---")) {
      const fenceStart = text.indexOf("---");
      const cs = open[0].length;
      const close = /(^|\n)---[^\S\n]*(?=\r?\n|$)/g;
      close.lastIndex = cs;
      let m = close.exec(text);
      if (m && m.index < cs - 1) m = close.exec(text);
      if (!m) {
        issues.push({ start: fenceStart, message: "Unterminated frontmatter: missing closing '---' fence", suggestion: "Add a '---' line after the frontmatter", category: "template" });
        blocks.push({ kind: "frontmatter", tag: "---", lang: "ts", attrs: {}, start: fenceStart, end: text.length, content_start: cs, content_end: text.length, closed: false });
        markupStart = text.length;
      } else {
        const fenceAt = m.index + (m[1] ?? "").length;
        const after = fenceAt + 3 + (/^[^\S\n]*/.exec(text.slice(fenceAt + 3))?.[0].length ?? 0);
        blocks.push({ kind: "frontmatter", tag: "---", lang: "ts", attrs: {}, start: fenceStart, end: after, content_start: cs, content_end: fenceAt, closed: true });
        markupStart = after;
      }
    }
  }
  scanner.parseNodes(markupStart, text.length, null, [], true);

  for (const root of scanner.roots) {
    const raw = scanner.raw.get(root);
    if (!raw) continue;
    const attrs = attrMap(root.attrs);
    const lower = root.name.toLowerCase();
    const langAttr = attrs["lang"];
    const lang = typeof langAttr === "string" ? langAttr : null;
    let kind: SfcScanBlock["kind"];
    if (lower === "script") {
      if (dialect === "vue" && attrs["setup"] !== undefined) kind = "script_setup";
      else if (dialect === "svelte" && (attrs["context"] === "module" || attrs["module"] !== undefined)) kind = "script_module";
      else kind = "script";
    } else if (lower === "style") kind = "style";
    else if (lower === "template" && dialect === "vue") kind = "template";
    else if (dialect === "vue") kind = "custom";
    else continue;
    blocks.push({
      kind,
      tag: root.name,
      lang,
      attrs,
      start: root.start,
      end: raw.end,
      content_start: raw.content_start,
      content_end: raw.content_end,
      closed: raw.closed,
    });
  }
  // Astro / Svelte styles and Astro client scripts nested in markup (not at the root).
  if (dialect !== "vue") {
    for (const [el, raw] of scanner.raw) {
      if (el.parent === null && scanner.roots.includes(el)) continue;
      if (el.name.toLowerCase() !== "style" && el.name.toLowerCase() !== "script") continue;
      const attrs = attrMap(el.attrs);
      const langAttr = attrs["lang"];
      blocks.push({
        kind: el.name.toLowerCase() === "style" ? "style" : "script",
        tag: el.name,
        lang: typeof langAttr === "string" ? langAttr : null,
        attrs,
        start: el.start,
        end: raw.end,
        content_start: raw.content_start,
        content_end: raw.content_end,
        closed: raw.closed,
      });
    }
  }
  blocks.sort((a, b) => a.start - b.start);

  if (dialect === "vue") {
    const once: Array<[SfcScanBlock["kind"], string]> = [
      ["template", "<template>"],
      ["script", "<script>"],
      ["script_setup", "<script setup>"],
    ];
    for (const [kind, label] of once) {
      const same = blocks.filter((b) => b.kind === kind);
      for (const dup of same.slice(1)) {
        issues.push({ start: dup.start, message: `Duplicate ${label} block: a Vue SFC may contain only one`, suggestion: `Merge it into the first ${label} block`, category: "template" });
      }
    }
  } else if (dialect === "svelte") {
    for (const kind of ["script", "script_module"] as const) {
      const same = blocks.filter((b) => b.kind === kind && scanner.roots.some((r) => r.start === b.start));
      for (const dup of same.slice(1)) {
        issues.push({ start: dup.start, message: `Duplicate ${kind === "script" ? "instance <script>" : "module <script>"} block: a Svelte component may contain only one`, suggestion: null, category: "template" });
      }
    }
  }

  for (const b of blocks) {
    if (b.kind !== "style") continue;
    issues.push(...checkStyleSyntax(text, b.content_start, b.content_end, b.lang));
  }

  const elements: SfcMarkupElement[] = scanner.elements
    .filter((e) => !e.name.startsWith("#"))
    .map((e) => ({ name: e.name, start: e.start, name_start: e.name_start, attrs: e.attrs, scope: e.scope, snippets: e.snippets, depth: e.depth }));
  issues.sort((a, b) => a.start - b.start);
  return { dialect, blocks, elements, issues };
}

/** Structural template issues of one SFC source (also includes style issues). */
export function checkTemplateSyntax(text: string, dialect: SfcDialectId): SfcIssue[] {
  return scanSfc(text, dialect).issues;
}

// ── Style checker ───────────────────────────────────────────────────────────────────────────────

/**
 * Structural CSS / SCSS / Less checks over `text[start, end)`: unbalanced `{}` / `()` / `[]`,
 * unclosed comments and strings, and declarations missing their `:`. Indentation-based dialects
 * (`sass`, `stylus`) are skipped.
 */
export function checkStyleSyntax(text: string, start: number, end: number, lang: string | null): SfcIssue[] {
  const l = (lang ?? "css").toLowerCase();
  if (l === "sass" || l === "stylus" || l === "styl") return [];
  const lineComments = l === "scss" || l === "less";
  const issues: SfcIssue[] = [];
  const push = (at: number, message: string, suggestion: string | null): void => {
    issues.push({ start: at, message, suggestion, category: "style" });
  };
  const stack: Array<{ ch: string; pos: number }> = [];
  let stmtStart = start;
  const parens = (): number => stack.filter((s) => s.ch !== "{").length;
  const inBlock = (): boolean => stack.some((s) => s.ch === "{");
  const checkDecl = (at: number): void => {
    const rawStmt = text.slice(stmtStart, at);
    const stmt = rawStmt.replace(/\/\*[\s\S]*?\*\//g, "").trim();
    if (stmt === "" || !inBlock() || parens() > 0) return;
    if (stmt.includes(":") || stmt.startsWith("@") || stmt.startsWith("--")) return;
    if (/^[.#&%+~>]/.test(stmt) || ((l === "scss" || l === "less") && /^[$@]/.test(stmt))) return;
    const lead = rawStmt.length - rawStmt.trimStart().length;
    push(stmtStart + lead, `Malformed declaration '${stmt.split("\n")[0]}': expected 'property: value'`, "Add ':' between the property and its value");
  };
  let i = start;
  while (i < end) {
    const c = text.charAt(i);
    if (c === "/" && text.charAt(i + 1) === "*") {
      const e = text.indexOf("*/", i + 2);
      if (e < 0 || e + 2 > end) {
        push(i, "Unclosed comment '/*' in style", "Close the comment with '*/'");
        return issues;
      }
      i = e + 2;
      continue;
    }
    if (lineComments && c === "/" && text.charAt(i + 1) === "/" && parens() === 0) {
      const e = text.indexOf("\n", i);
      i = e < 0 || e > end ? end : e;
      continue;
    }
    if (c === '"' || c === "'") {
      let j = i + 1;
      while (j < end && text.charAt(j) !== c && text.charAt(j) !== "\n") j += text.charAt(j) === "\\" ? 2 : 1;
      if (j >= end || text.charAt(j) !== c) {
        push(i, "Unterminated string in style", `Close the string with ${c}`);
        i = j;
        continue;
      }
      i = j + 1;
      continue;
    }
    if (c === "{") {
      stack.push({ ch: "{", pos: i });
      stmtStart = i + 1;
    } else if (c === "(" || c === "[") {
      stack.push({ ch: c, pos: i });
    } else if (c === "}") {
      checkDecl(i);
      let idx = stack.length - 1;
      while (idx >= 0 && stack[idx]?.ch !== "{") idx--;
      if (idx < 0) push(i, "Unexpected '}' in style: no matching '{'", "Remove it or add the missing '{'");
      else {
        for (let p = stack.length - 1; p > idx; p--) {
          const open = stack[p];
          if (open) push(open.pos, `Unclosed '${open.ch}' in style`, `Add '${open.ch === "(" ? ")" : "]"}'`);
        }
        stack.length = idx;
      }
      stmtStart = i + 1;
    } else if (c === ")" || c === "]") {
      const want = c === ")" ? "(" : "[";
      const top = stack[stack.length - 1];
      if (top && top.ch === want) stack.pop();
      else push(i, `Unexpected '${c}' in style`, `Remove it or add the missing '${want}'`);
    } else if (c === ";") {
      checkDecl(i);
      stmtStart = i + 1;
    }
    i++;
  }
  for (const open of stack) {
    push(open.pos, open.ch === "{" ? "Unclosed block '{' in style" : `Unclosed '${open.ch}' in style`, `Add a matching '${open.ch === "{" ? "}" : open.ch === "(" ? ")" : "]"}'`);
  }
  return issues;
}

// ── Virtual TypeScript projection ───────────────────────────────────────────────────────────────

class VBuilder {
  code = "";
  readonly segments: VirtualSegment[] = [];

  gen(text: string): void {
    this.code += text;
  }

  copy(src: string, s: number, e: number, region: VirtualSegment["region"], js: boolean, extra?: Partial<VirtualSegment>): void {
    if (e <= s) return;
    this.segments.push({ v_start: this.code.length, v_end: this.code.length + (e - s), mode: "copy", s_start: s, region, js, ...extra });
    this.code += src.slice(s, e);
  }

  anchor(text: string, at: number, region: VirtualSegment["region"], extra?: Partial<VirtualSegment>): void {
    this.segments.push({ v_start: this.code.length, v_end: this.code.length + text.length, mode: "anchor", s_start: at, region, js: false, ...extra });
    this.code += text;
  }
}

const SHARED_PRELUDE = `type __SfcPropsOf<C> = 0 extends (1 & C) ? any : C extends { readonly __sfcProps: infer P } ? P : any;
type __SfcRequired<P> = 0 extends (1 & P) ? { [k: string]: unknown } : { [K in keyof P as {} extends Pick<P, K> ? never : K]-?: unknown } & { [k: string]: unknown };
type __SfcLoose<P> = 0 extends (1 & P) ? any : Partial<P> & { [k: string]: unknown };
type __SfcFlat<T> = { [K in keyof T]: T[K] } & {};
declare const __sfc_any: any;
declare function __sfc_const<const T>(value: T): T;
`;

const VUE_PRELUDE = `type __VueCtor<C> = C extends DateConstructor ? Date : C extends readonly (infer E)[] ? __VueCtor<E> : C extends { (): infer R } ? R : C extends abstract new (...a: any) => infer R ? R : any;
type __VuePropDef<D> = D extends null | undefined | true ? any : D extends { type: infer C } ? (C extends null | undefined ? any : __VueCtor<C>) : __VueCtor<D>;
type __VueRuntimeProps<O> = O extends readonly string[] ? { [K in O[number]]?: any } : __SfcFlat<{ -readonly [K in keyof O as O[K] extends { required: true } ? K : never]: __VuePropDef<O[K]> } & { -readonly [K in keyof O as O[K] extends { required: true } ? never : K]?: __VuePropDef<O[K]> }>;
type __VueUnwrapRef<T> = T extends { readonly value: infer V } ? ([Exclude<keyof T, symbol | "value" | "effect" | "dep" | "__v_isRef" | "__v_isReadonly" | "__v_isShallow" | "_value" | "_rawValue" | "_shallow">] extends [never] ? V : T) : T;
declare function __sfc_unwrap<T>(ctx: T): { [K in keyof T]: __VueUnwrapRef<T[K]> };
declare function __sfc_options_api<T>(options: T & ThisType<any>): T;
declare function defineProps<T>(): Readonly<T>;
declare function defineProps<const O extends Record<string, any> | readonly string[]>(options: O): Readonly<__VueRuntimeProps<O>>;
declare function withDefaults<T, D>(props: T, defaults?: D): T;
declare function defineEmits<T = never>(events?: any): [T] extends [never] ? (event: string, ...args: any[]) => void : T extends (...a: any[]) => any ? T : (event: keyof T & string, ...args: any[]) => void;
declare function defineExpose(exposed?: Record<string, any>): void;
declare function defineOptions(options?: Record<string, any>): void;
declare function defineSlots<T = Record<string, any>>(): T;
declare function defineModel<T = any>(nameOrOptions?: string | Record<string, any>, options?: Record<string, any>): { value: T };
`;

const SVELTE_PRELUDE = `type __SvelteStoreValue<S> = S extends { subscribe(run: (value: infer V) => any, ...args: any[]): any } ? V : any;
declare function $state<T>(initial: T): T;
declare function $state<T>(): T | undefined;
declare namespace $state { function raw<T>(initial: T): T; function raw<T>(): T | undefined; function snapshot<T>(value: T): T; }
declare function $derived<T>(expression: T): T;
declare namespace $derived { function by<T>(fn: () => T): T; }
declare function $effect(fn: () => void | (() => void)): void;
declare namespace $effect { function pre(fn: () => void | (() => void)): void; function tracking(): boolean; function root(fn: () => void | (() => void)): () => void; }
declare function $props<T = any>(): T;
declare namespace $props { function id(): string; }
declare function $bindable<T>(fallback?: T): T;
declare function $inspect<T extends any[]>(...values: T): { with(fn: (type: "init" | "update", ...values: T) => void): void };
declare function $host<T = HTMLElement>(): T;
declare const $$props: Record<string, any>;
declare const $$restProps: Record<string, any>;
declare const $$slots: Record<string, any>;
`;

const ASTRO_PRELUDE = `declare const Astro: {
  props: __SfcProps; params: Record<string, string | undefined>; url: URL; site: URL | undefined; request: Request;
  generator: string; cookies: any; locals: any; response: ResponseInit & { headers: Headers }; self: any;
  slots: { has(name: string): boolean; render(name: string, args?: any[]): Promise<string> };
  redirect(path: string, status?: number): Response; rewrite(path: string | URL | Request): Promise<Response>;
  [key: string]: any;
};
`;

const AMBIENT_FILE = "__sace_sfc_ambient.d.ts";
const AMBIENT_TEXT = `interface ImportMeta { readonly env: Record<string, any>; glob(...args: any[]): any; readonly hot?: any }
`;

interface ScriptInfo {
  block: SfcScanBlock;
  sf: ts.SourceFile;
  isTs: boolean;
}

interface ScriptFacts {
  valueBindings: string[];
  declared: Set<string>;
  imports: Map<string, string>;
  definePropsType: string | null;
  definePropsArg: string | null;
  models: Array<{ name: string; type: string; required: boolean }>;
  optionsExport: { start: number; exprStart: number; exprEnd: number; wrap: boolean; propsText: string | null } | null;
  svelteRunesProps: { type: string | null; names: Array<{ name: string; optional: boolean }>; rest: boolean } | null;
  svelteExportLets: Array<{ name: string; optional: boolean }>;
  svelteReactive: string[];
  hasPropsType: boolean;
  hasDollarDollarProps: boolean;
  usesDollarRefs: Set<string>;
}

function bindingNamesOf(name: ts.BindingName, out: string[]): void {
  if (ts.isIdentifier(name)) out.push(name.text);
  else {
    for (const el of name.elements) {
      if (ts.isBindingElement(el)) bindingNamesOf(el.name, out);
    }
  }
}

function hasModifier(node: ts.Node, kind: ts.SyntaxKind): boolean {
  return ts.canHaveModifiers(node) && (ts.getModifiers(node) ?? []).some((m) => m.kind === kind);
}

function emptyFacts(): ScriptFacts {
  return {
    valueBindings: [],
    declared: new Set(),
    imports: new Map(),
    definePropsType: null,
    definePropsArg: null,
    models: [],
    optionsExport: null,
    svelteRunesProps: null,
    svelteExportLets: [],
    svelteReactive: [],
    hasPropsType: false,
    hasDollarDollarProps: false,
    usesDollarRefs: new Set(),
  };
}

function analyzeScript(info: ScriptInfo, fw: SfcDialectId, facts: ScriptFacts): void {
  const sf = info.sf;
  const base = info.block.content_start;
  const textOf = (n: ts.Node): string => n.getText(sf);
  for (const stmt of sf.statements) {
    if (ts.isImportDeclaration(stmt) && ts.isStringLiteral(stmt.moduleSpecifier)) {
      const spec = stmt.moduleSpecifier.text;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly) continue;
      if (clause.name) {
        facts.valueBindings.push(clause.name.text);
        facts.declared.add(clause.name.text);
        facts.imports.set(clause.name.text, spec);
      }
      const nb = clause.namedBindings;
      if (nb && ts.isNamespaceImport(nb)) {
        facts.valueBindings.push(nb.name.text);
        facts.declared.add(nb.name.text);
      } else if (nb) {
        for (const el of nb.elements) {
          if (el.isTypeOnly) continue;
          facts.valueBindings.push(el.name.text);
          facts.declared.add(el.name.text);
          if ((el.propertyName?.text ?? el.name.text) === "default") facts.imports.set(el.name.text, spec);
        }
      }
    } else if (ts.isVariableStatement(stmt)) {
      const names: string[] = [];
      for (const d of stmt.declarationList.declarations) bindingNamesOf(d.name, names);
      if (!hasModifier(stmt, ts.SyntaxKind.DeclareKeyword)) facts.valueBindings.push(...names);
      for (const n of names) facts.declared.add(n);
      if (fw === "svelte" && hasModifier(stmt, ts.SyntaxKind.ExportKeyword) && !(stmt.declarationList.flags & ts.NodeFlags.Const)) {
        for (const d of stmt.declarationList.declarations) {
          if (ts.isIdentifier(d.name)) facts.svelteExportLets.push({ name: d.name.text, optional: d.initializer !== undefined });
        }
      }
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      facts.valueBindings.push(stmt.name.text);
      facts.declared.add(stmt.name.text);
    } else if (ts.isEnumDeclaration(stmt)) {
      if (!hasModifier(stmt, ts.SyntaxKind.ConstKeyword)) facts.valueBindings.push(stmt.name.text);
      facts.declared.add(stmt.name.text);
    } else if (ts.isInterfaceDeclaration(stmt) || ts.isTypeAliasDeclaration(stmt)) {
      facts.declared.add(stmt.name.text);
      if (fw === "astro" && stmt.name.text === "Props") facts.hasPropsType = true;
      if (fw === "svelte" && stmt.name.text === "$$Props") facts.hasPropsType = true;
    } else if (ts.isExportAssignment(stmt) && !stmt.isExportEquals && fw === "vue") {
      const expr = stmt.expression;
      let obj: ts.ObjectLiteralExpression | null = ts.isObjectLiteralExpression(expr) ? expr : null;
      if (!obj && ts.isCallExpression(expr) && expr.arguments[0] && ts.isObjectLiteralExpression(expr.arguments[0])) obj = expr.arguments[0];
      let propsText: string | null = null;
      for (const p of obj?.properties ?? []) {
        if (ts.isPropertyAssignment(p) && p.name.getText(sf) === "props") propsText = textOf(p.initializer);
      }
      facts.optionsExport = {
        start: base + stmt.getStart(sf),
        exprStart: base + expr.getStart(sf),
        exprEnd: base + expr.getEnd(),
        wrap: ts.isObjectLiteralExpression(expr),
        propsText,
      };
    } else if (fw === "svelte" && ts.isLabeledStatement(stmt) && stmt.label.text === "$") {
      const body = stmt.statement;
      if (ts.isExpressionStatement(body) && ts.isBinaryExpression(body.expression) && body.expression.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
        const left = body.expression.left;
        if (ts.isIdentifier(left)) facts.svelteReactive.push(left.text);
      }
    }
  }
  const visit = (node: ts.Node): void => {
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression)) {
      const callee = node.expression.text;
      if (fw === "vue" && callee === "defineProps") {
        const ta = node.typeArguments?.[0];
        const arg = node.arguments[0];
        if (ta) facts.definePropsType = textOf(ta);
        else if (arg) facts.definePropsArg = textOf(arg);
      } else if (fw === "vue" && callee === "defineModel") {
        const first = node.arguments[0];
        const name = first && ts.isStringLiteralLike(first) ? first.text : "modelValue";
        const opts = node.arguments.find((a) => ts.isObjectLiteralExpression(a));
        const required = opts !== undefined && /\brequired\s*:\s*true\b/.test(textOf(opts));
        const ta = node.typeArguments?.[0];
        facts.models.push({ name, type: ta ? textOf(ta) : "any", required });
      }
    }
    if (fw === "svelte" && ts.isVariableDeclaration(node) && node.initializer && ts.isCallExpression(node.initializer)) {
      const callee = node.initializer.expression;
      if (ts.isIdentifier(callee) && callee.text === "$props") {
        const typeText = node.type ? textOf(node.type) : node.initializer.typeArguments?.[0] ? textOf(node.initializer.typeArguments[0]) : null;
        const names: Array<{ name: string; optional: boolean }> = [];
        let rest = !ts.isObjectBindingPattern(node.name);
        if (ts.isObjectBindingPattern(node.name)) {
          for (const el of node.name.elements) {
            if (el.dotDotDotToken) rest = true;
            else {
              const key = el.propertyName ? el.propertyName.getText(sf) : ts.isIdentifier(el.name) ? el.name.text : null;
              if (key) names.push({ name: key, optional: true });
            }
          }
        }
        facts.svelteRunesProps = { type: typeText, names, rest };
      }
    }
    if (fw === "svelte" && ts.isIdentifier(node)) {
      if (node.text === "$$props" || node.text === "$$restProps") facts.hasDollarDollarProps = true;
      else if (/^\$[A-Za-z_]/.test(node.text)) facts.usesDollarRefs.add(node.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}

/** Resolves a component import specifier from one SFC to the target's virtual file, if known. */
export type ComponentResolver = (specifier: string, fromAbsPath: string) => string | null;

function scriptKindFor(lang: string | null): { isTs: boolean; tsx: boolean } {
  const l = (lang ?? "").toLowerCase();
  return { isTs: l === "ts" || l === "tsx" || l === "typescript", tsx: l === "tsx" || l === "jsx" };
}

/**
 * Build the virtual TypeScript module for one SFC: its script blocks verbatim, framework ambients,
 * the `__SfcProps` contract + typed default export, and one prop-contract check per child-component
 * usage in the template. `absPath` is the SFC's absolute path (the module is `absPath + ".ts"`).
 */
export function projectVirtualTs(absPath: string, text: string, dialect: SfcDialectId, scan?: SfcScan, options: { strictTemplates?: boolean } = {}): VirtualTsModule {
  const sc = scan ?? scanSfc(text, dialect);
  const scripts: ScriptInfo[] = [];
  let tsx = false;
  for (const b of sc.blocks) {
    const isScript = b.kind === "script" || b.kind === "script_setup" || b.kind === "script_module" || b.kind === "frontmatter";
    if (!isScript || !b.closed) continue;
    // Astro `<script>` blocks inside the markup are client code: not part of the component module.
    if (dialect === "astro" && b.kind !== "frontmatter") continue;
    const k = b.kind === "frontmatter" ? { isTs: true, tsx: false } : scriptKindFor(b.lang);
    tsx ||= k.tsx;
    const content = text.slice(b.content_start, b.content_end);
    const sf = ts.createSourceFile(`${absPath}.${k.tsx ? "tsx" : "ts"}`, content, ts.ScriptTarget.Latest, true, k.tsx ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
    scripts.push({ block: b, sf, isTs: k.isTs });
  }
  if (dialect === "svelte") scripts.sort((a, b) => (a.block.kind === "script_module" ? 0 : 1) - (b.block.kind === "script_module" ? 0 : 1));

  const facts = emptyFacts();
  for (const s of scripts) analyzeScript(s, dialect, facts);

  const vb = new VBuilder();
  vb.gen(`// SACE virtual module for ${path.basename(absPath)}\n`);
  vb.gen(SHARED_PRELUDE);
  if (dialect === "vue") vb.gen(VUE_PRELUDE);
  if (dialect === "svelte") {
    vb.gen(SVELTE_PRELUDE);
    for (const name of facts.svelteReactive) {
      if (!facts.declared.has(name)) {
        vb.gen(`let ${name}: any;\n`);
        facts.declared.add(name);
      }
    }
    for (const ref of facts.usesDollarRefs) {
      const store = ref.slice(1);
      if (facts.declared.has(store) && !facts.declared.has(ref)) vb.gen(`declare let ${ref}: __SvelteStoreValue<typeof ${store}>;\n`);
    }
  }
  if (dialect === "astro") vb.gen(ASTRO_PRELUDE);

  for (const s of scripts) {
    const b = s.block;
    vb.gen("\n");
    const oe = facts.optionsExport;
    if (dialect === "vue" && oe && oe.start >= b.content_start && oe.exprEnd <= b.content_end) {
      vb.copy(text, b.content_start, oe.start, "script", !s.isTs);
      vb.anchor(oe.wrap ? "const __sfc_options = __sfc_options_api(" : "const __sfc_options = ", oe.start, "script");
      vb.copy(text, oe.exprStart, oe.exprEnd, "script", !s.isTs);
      if (oe.wrap) vb.gen(")");
      vb.copy(text, oe.exprEnd, b.content_end, "script", !s.isTs);
    } else {
      vb.copy(text, b.content_start, b.content_end, "script", !s.isTs);
    }
    vb.gen("\n;\n");
  }

  // Props contract.
  let propsExpr = "{}";
  if (dialect === "vue") {
    if (facts.definePropsType !== null) propsExpr = `(${facts.definePropsType})`;
    else if (facts.definePropsArg !== null || facts.optionsExport?.propsText) {
      vb.gen(`const __sfc_props_rt = __sfc_const(${facts.definePropsArg ?? facts.optionsExport?.propsText ?? "{}"});\n`);
      propsExpr = "__VueRuntimeProps<typeof __sfc_props_rt>";
    }
    if (facts.models.length > 0) {
      const members = facts.models.map((m) => `${JSON.stringify(m.name)}${m.required ? "" : "?"}: ${m.type}`).join("; ");
      propsExpr = `__SfcFlat<${propsExpr} & { ${members} }>`;
    }
  } else if (dialect === "svelte") {
    const rp = facts.svelteRunesProps;
    if (rp?.type) propsExpr = `(${rp.type})`;
    else if (facts.hasPropsType) propsExpr = "$$Props";
    else if (rp) {
      const members = rp.names.map((n) => `${JSON.stringify(n.name)}?: any`);
      if (rp.rest) members.push("[key: string]: any");
      propsExpr = `{ ${members.join("; ")} }`;
    } else if (facts.svelteExportLets.length > 0 || facts.hasDollarDollarProps) {
      const members = facts.svelteExportLets.map((p) => `${JSON.stringify(p.name)}${p.optional ? "?" : ""}: typeof ${p.name}`);
      if (facts.hasDollarDollarProps) members.push("[key: string]: any");
      propsExpr = `{ ${members.join("; ")} }`;
    }
  } else if (dialect === "astro") {
    propsExpr = facts.hasPropsType ? "Props" : "Record<string, any>";
  }

  // Template: one prop-contract check per child-component usage.
  const componentImports: Record<string, string> = {};
  for (const [local, spec] of facts.imports) {
    if (SFC_EXT_RE.test(spec.split("?")[0] ?? spec)) componentImports[local] = spec;
  }
  const knownComponents = new Set(Object.keys(componentImports));
  for (const local of facts.imports.keys()) knownComponents.add(local);

  const usages = sc.elements.filter((el) => componentLocal(el.name, dialect, knownComponents) !== null);
  if (usages.length > 0) {
    let ctxNames: string[] = [];
    if (dialect === "vue") {
      const used = new Set<string>();
      for (const el of usages) for (const a of el.attrs) if (a.value !== null) for (const id of identifiersIn(a.value)) used.add(id);
      ctxNames = [...new Set(facts.valueBindings)].filter((n) => used.has(n));
      vb.gen(`const __sfc_ctx = { ${ctxNames.join(", ")} };\n`);
    }
    let n = 0;
    for (const el of usages) {
      const local = componentLocal(el.name, dialect, knownComponents) ?? el.name;
      n++;
      const scopeVars = [...new Set(el.scope)].filter((v) => /^[A-Za-z_$][\w$]*$/.test(v) && !RESERVED.has(v));
      vb.gen(`function __sfc_tpl_${n}() {\n`);
      if (dialect === "vue") {
        const fromCtx = ctxNames.filter((c) => !scopeVars.includes(c));
        if (fromCtx.length > 0) vb.gen(`  const { ${fromCtx.join(", ")} } = __sfc_unwrap(__sfc_ctx);\n`);
      }
      for (const v of scopeVars) {
        if (v === local) continue;
        vb.gen(`  const ${v}: any = __sfc_any;\n`);
      }
      const entries = propEntries(el, dialect);
      const label = `<${el.name}>`;
      const strict = dialect !== "vue" || options.strictTemplates === true;
      const emitObject = (requiredOnly: boolean): void => {
        vb.anchor("{", el.name_start, "prop", { component: label });
        for (const e of entries) {
          if (e.kind === "spread") {
            vb.gen(" ...(");
            vb.copy(text, e.valueStart, e.valueStart + e.value.length, "prop", false, { component: label });
            vb.gen("),");
            continue;
          }
          vb.gen(" ");
          vb.anchor(/^[A-Za-z_$][\w$]*$/.test(e.prop) ? e.prop : JSON.stringify(e.prop), e.nameStart, "prop", { component: label, prop: e.prop });
          vb.gen(": ");
          if (requiredOnly) vb.gen("__sfc_any");
          else if (e.kind === "expr") {
            vb.gen("(");
            vb.copy(text, e.valueStart, e.valueStart + e.value.length, "prop", false, { component: label, prop: e.prop });
            vb.gen(")");
          } else vb.anchor(e.kind === "any" ? "__sfc_any" : e.kind === "string" ? "(\"\" as string)" : e.kind === "true" ? "true" : JSON.stringify(e.value), e.valueStart, "prop", { component: label, prop: e.prop });
          vb.gen(",");
        }
        vb.gen(" }");
      };
      vb.gen("  const ");
      vb.anchor("__sfc_p", el.name_start, "prop", { component: label });
      vb.gen(`: ${strict ? "Partial" : "__SfcLoose"}<__SfcPropsOf<typeof `);
      vb.anchor(local, el.name_start, "prop", { component: label });
      vb.gen(">> = ");
      emitObject(false);
      vb.gen(";\n  const ");
      vb.anchor("__sfc_r", el.name_start, "prop", { component: label });
      vb.gen(": __SfcRequired<__SfcPropsOf<typeof ");
      vb.anchor(local, el.name_start, "prop", { component: label });
      vb.gen(">> = ");
      emitObject(true);
      vb.gen(";\n  void __sfc_p; void __sfc_r;\n}\n");
    }
  }

  vb.gen(`export type __SfcProps = ${propsExpr};\n`);
  vb.gen("declare const __sfc_component: { readonly __sfcProps: __SfcProps };\nexport default __sfc_component;\n");
  return { fileName: `${absPath}.${tsx ? "tsx" : "ts"}`, code: vb.code, segments: vb.segments, componentImports };
}

/** Local binding a tag refers to (`<Child>`, Vue `<my-child>` -> `MyChild`), if it is a known import. */
function componentLocal(tag: string, dialect: SfcDialectId, known: ReadonlySet<string>): string | null {
  if (tag.includes(".") || tag.includes(":") || tag === "") return null;
  if (known.has(tag) && /^[A-Z]/.test(tag)) return tag;
  if (dialect === "vue" && tag.includes("-")) {
    const p = pascalize(tag);
    if (known.has(p)) return p;
  }
  return null;
}

interface PropEntry {
  prop: string;
  nameStart: number;
  kind: "expr" | "static" | "string" | "true" | "any" | "spread";
  value: string;
  valueStart: number;
}

const SKIP_STATIC: ReadonlySet<string> = new Set(["class", "style", "key", "ref", "is", "slot"]);

function propEntries(el: SfcMarkupElement, dialect: SfcDialectId): PropEntry[] {
  const out: PropEntry[] = [];
  for (const a of el.attrs) {
    const n = a.name;
    if (a.kind === "spread") {
      if (a.value !== null) out.push({ prop: "...", nameStart: a.name_start, kind: "spread", value: a.value, valueStart: a.value_start });
      continue;
    }
    if (n.startsWith("data-") || n.startsWith("aria-") || n.startsWith("--")) continue;
    if (dialect === "vue") {
      if (n === "v-bind" && a.value !== null) {
        out.push({ prop: "...", nameStart: a.name_start, kind: "spread", value: a.value, valueStart: a.value_start });
        continue;
      }
      const bind = /^(?::|v-bind:)([A-Za-z_][\w-]*)/.exec(n);
      if (bind) {
        const prop = camelize(bind[1] ?? "");
        if (SKIP_STATIC.has(prop)) continue;
        if (a.value === null) {
          // Vue 3.4 same-name shorthand `:foo` == `:foo="foo"`.
          out.push({ prop, nameStart: a.name_start + n.indexOf(bind[1] ?? ""), kind: "expr", value: bind[1] ?? "", valueStart: a.name_start + n.indexOf(bind[1] ?? "") });
        } else out.push({ prop, nameStart: a.name_start + n.indexOf(bind[1] ?? ""), kind: "expr", value: a.value, valueStart: a.value_start });
        continue;
      }
      const model = /^v-model(?::([A-Za-z_][\w-]*))?/.exec(n);
      if (model && a.value !== null) {
        out.push({ prop: model[1] ? camelize(model[1]) : "modelValue", nameStart: a.name_start, kind: "expr", value: a.value, valueStart: a.value_start });
        continue;
      }
      if (/^[@#:]|^v-/.test(n) || SKIP_STATIC.has(n)) continue;
      out.push({ prop: camelize(n), nameStart: a.name_start, kind: a.value === null ? "any" : "static", value: a.value ?? "", valueStart: a.value === null ? a.name_start : a.value_start });
      continue;
    }
    if (dialect === "svelte") {
      if (a.kind === "shorthand") {
        out.push({ prop: n, nameStart: a.name_start, kind: "expr", value: n, valueStart: a.name_start });
        continue;
      }
      const bind = /^bind:([A-Za-z_$][\w$]*)$/.exec(n);
      if (bind) {
        const prop = bind[1] ?? "";
        if (prop === "this") continue;
        const nameStart = a.name_start + 5;
        if (a.value === null) out.push({ prop, nameStart, kind: "expr", value: prop, valueStart: nameStart });
        else out.push({ prop, nameStart, kind: a.kind === "expr" ? "expr" : "string", value: a.value, valueStart: a.value_start });
        continue;
      }
      if (n.includes(":") || n === "slot") continue;
    } else if (dialect === "astro") {
      if (a.kind === "shorthand") {
        out.push({ prop: n, nameStart: a.name_start, kind: "expr", value: n, valueStart: a.name_start });
        continue;
      }
      if (n.includes(":") || SKIP_STATIC.has(n)) continue;
    }
    if (a.kind === "expr" && a.value !== null) out.push({ prop: n, nameStart: a.name_start, kind: "expr", value: a.value, valueStart: a.value_start });
    else if (a.kind === "mixed") out.push({ prop: n, nameStart: a.name_start, kind: "string", value: a.value ?? "", valueStart: a.value_start });
    else if (a.kind === "bool") out.push({ prop: n, nameStart: a.name_start, kind: "true", value: "", valueStart: a.name_start });
    else out.push({ prop: n, nameStart: a.name_start, kind: "static", value: a.value ?? "", valueStart: a.value_start });
  }
  for (const s of el.snippets) out.push({ prop: s.name, nameStart: s.start, kind: "any", value: "", valueStart: s.start });
  return out;
}

/** Source offset of virtual offset `pos`, with the segment it falls in (or null if generated). */
export function mapVirtualOffset(mod: VirtualTsModule, pos: number): { offset: number; segment: VirtualSegment } | null {
  let lo = 0;
  let hi = mod.segments.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const seg = mod.segments[mid];
    if (!seg) break;
    if (pos < seg.v_start) hi = mid - 1;
    else if (pos >= seg.v_end) lo = mid + 1;
    else return { offset: seg.mode === "copy" ? seg.s_start + (pos - seg.v_start) : seg.s_start, segment: seg };
  }
  return null;
}

/** A syntax error in generated glue (e.g. EOF of an unfinished script): pin it to the last copied char before it. */
function nearestPreceding(mod: VirtualTsModule, pos: number): { offset: number; segment: VirtualSegment } | null {
  let best: VirtualSegment | null = null;
  for (const seg of mod.segments) {
    if (seg.v_start <= pos && seg.mode === "copy" && seg.region === "script") best = seg;
  }
  if (!best) return null;
  return { offset: best.s_start + Math.max(best.v_end - best.v_start - 1, 0), segment: best };
}

// ── TypeScript LanguageService ──────────────────────────────────────────────────────────────────

const DEFAULT_OPTIONS: ts.CompilerOptions = {
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  lib: ["lib.es2022.d.ts", "lib.dom.d.ts", "lib.dom.iterable.d.ts"],
  strict: true,
  jsx: ts.JsxEmit.Preserve,
  esModuleInterop: true,
  resolveJsonModule: true,
  skipLibCheck: true,
  types: [],
};

function effectiveOptions(root: string, opts: SfcCheckOptions): ts.CompilerOptions {
  let base: ts.CompilerOptions = { ...DEFAULT_OPTIONS };
  if (opts.compilerOptions) base = { ...base, ...opts.compilerOptions };
  else if (opts.useTsconfig !== false) {
    const cfgPath = path.join(root, "tsconfig.json");
    if (fs.existsSync(cfgPath)) {
      const read = ts.readConfigFile(cfgPath, (p) => ts.sys.readFile(p));
      if (!read.error) {
        const parsed = ts.parseJsonConfigFileContent(read.config, ts.sys, root, undefined, cfgPath);
        base = { ...base, ...parsed.options };
      }
    }
  }
  return {
    ...base,
    noEmit: true,
    allowImportingTsExtensions: true,
    allowArbitraryExtensions: true,
    skipLibCheck: true,
    declaration: false,
    composite: false,
    incremental: false,
    isolatedDeclarations: false,
    allowJs: true,
  };
}

interface ServiceState {
  key: string;
  root: string;
  options: ts.CompilerOptions;
  files: Map<string, { text: string; version: number }>;
  sfcByAbs: Map<string, string>;
  edges: Map<string, Set<string>>;
  ls: ts.LanguageService;
  diskCache: Map<string, string | undefined>;
}

let service: ServiceState | null = null;
const registry = ts.createDocumentRegistry();

function normalize(p: string): string {
  return path.resolve(p).split(path.sep).join("/");
}

function getService(root: string, options: ts.CompilerOptions): ServiceState {
  const key = `${root}\u0000${JSON.stringify(options)}`;
  if (service && service.key === key) return service;
  service?.ls.dispose();
  const st: ServiceState = {
    key,
    root,
    options,
    files: new Map(),
    sfcByAbs: new Map(),
    edges: new Map(),
    diskCache: new Map(),
    ls: undefined as unknown as ts.LanguageService,
  };
  const readDisk = (p: string): string | undefined => {
    if (!st.diskCache.has(p)) st.diskCache.set(p, ts.sys.readFile(p));
    return st.diskCache.get(p);
  };
  const fileExists = (p: string): boolean => {
    const n = normalize(p);
    if (st.files.has(n)) return true;
    // `X.d.vue.ts` "exists" when `X.vue` is a loaded SFC: lets TS resolve SFC imports (incl. aliases).
    const dm = /^(.*)\.d\.(vue|svelte|astro)\.ts$/.exec(n);
    if (dm && st.sfcByAbs.has(`${dm[1]}.${dm[2]}`)) return true;
    return ts.sys.fileExists(p);
  };
  const moduleHost: ts.ModuleResolutionHost = {
    fileExists,
    readFile: (p) => st.files.get(normalize(p))?.text ?? readDisk(p),
    directoryExists: (d) => ts.sys.directoryExists?.(d) ?? true,
    realpath: (p) => p,
    getCurrentDirectory: () => root,
  };
  const cache = ts.createModuleResolutionCache(root, (s) => s, options);
  const host: ts.LanguageServiceHost = {
    getCompilationSettings: () => st.options,
    getScriptFileNames: () => [...st.files.keys()],
    getScriptVersion: (f) => String(st.files.get(normalize(f))?.version ?? 0),
    getScriptSnapshot: (f) => {
      const v = st.files.get(normalize(f));
      const t = v ? v.text : readDisk(f);
      return t === undefined ? undefined : ts.ScriptSnapshot.fromString(t);
    },
    getCurrentDirectory: () => root,
    getDefaultLibFileName: (o) => ts.getDefaultLibFilePath(o),
    fileExists,
    readFile: moduleHost.readFile,
    directoryExists: moduleHost.directoryExists,
    getDirectories: (d) => ts.sys.getDirectories(d),
    realpath: (p) => p,
    resolveModuleNameLiterals: (literals, containingFile, redirected, opts) => {
      return literals.map((lit) => {
        const spec = lit.text;
        const bare = spec.split("?")[0] ?? spec;
        if (SFC_EXT_RE.test(bare)) {
          let target: string | null = null;
          if (bare.startsWith(".") || path.isAbsolute(bare)) {
            const abs = normalize(path.resolve(path.dirname(containingFile), bare));
            if (st.sfcByAbs.has(abs)) target = abs;
          } else {
            const r = ts.resolveModuleName(bare, containingFile, opts, moduleHost, cache, redirected);
            const f = r.resolvedModule?.resolvedFileName;
            const dm = f ? /^(.*)\.d\.(vue|svelte|astro)\.ts$/.exec(normalize(f)) : null;
            if (dm) target = `${dm[1]}.${dm[2]}`;
          }
          const virt = target ? st.sfcByAbs.get(target) : undefined;
          if (target && virt) {
            const from = normalize(containingFile);
            const set = st.edges.get(from) ?? new Set<string>();
            set.add(virt);
            st.edges.set(from, set);
            return {
              resolvedModule: { resolvedFileName: virt, extension: virt.endsWith(".tsx") ? ts.Extension.Tsx : ts.Extension.Ts, isExternalLibraryImport: false },
            };
          }
          return { resolvedModule: undefined };
        }
        return ts.resolveModuleName(spec, containingFile, opts, moduleHost, cache, redirected);
      });
    },
  };
  st.ls = ts.createLanguageService(host, registry);
  service = st;
  return st;
}

// ── Mapping to symbols ──────────────────────────────────────────────────────────────────────────

class SourceLocator {
  private readonly text: string;
  private readonly map: readonly SymbolMapEntry[];
  private readonly fallback: string;
  private readonly lineStarts: number[];
  private readonly charOfByte = new Map<number, number>();
  private readonly buf: Buffer;

  constructor(text: string, map: readonly SymbolMapEntry[] | undefined, fallback: string) {
    this.text = text;
    this.map = (map ?? []).filter((e) => e.symbol_id !== null);
    this.fallback = fallback;
    this.buf = Buffer.from(text, "utf8");
    this.lineStarts = [0];
    for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) this.lineStarts.push(i + 1);
  }

  /** 1-based line of a char offset in the whole file. */
  lineOf(off: number): number {
    let lo = 0;
    let hi = this.lineStarts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((this.lineStarts[mid] ?? 0) <= off) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }

  private byteToChar(b: number): number {
    let c = this.charOfByte.get(b);
    if (c === undefined) {
      c = this.buf.subarray(0, b).toString("utf8").length;
      this.charOfByte.set(b, c);
    }
    return c;
  }

  locate(offIn: number): { symbol_id: string; line: number; source_line: number; column: number } {
    const off = Math.max(0, Math.min(offIn, this.text.length));
    const sourceLine = this.lineOf(off);
    const column = off - (this.lineStarts[sourceLine - 1] ?? 0) + 1;
    if (this.map.length === 0) return { symbol_id: this.fallback, line: sourceLine, source_line: sourceLine, column };
    const byte = Buffer.byteLength(this.text.slice(0, off), "utf8");
    let hit = this.map.find((e) => byte >= e.start_byte && byte < e.end_byte);
    if (!hit) {
      let best: SymbolMapEntry | undefined;
      let bestDist = Infinity;
      for (const e of this.map) {
        const d = byte < e.start_byte ? e.start_byte - byte : byte - e.end_byte + 1;
        if (d < bestDist) {
          best = e;
          bestDist = d;
        }
      }
      hit = best;
    }
    if (!hit) return { symbol_id: this.fallback, line: sourceLine, source_line: sourceLine, column };
    const symStart = this.byteToChar(hit.start_byte);
    const symLine = this.lineOf(Math.min(symStart, this.text.length));
    const clampedLine = off < symStart ? 1 : sourceLine - symLine + 1;
    return { symbol_id: hit.symbol_id ?? this.fallback, line: clampedLine, source_line: sourceLine, column };
  }
}

// ── Diagnostic filtering ────────────────────────────────────────────────────────────────────────

const UNUSED_CODES: ReadonlySet<number> = new Set([6133, 6138, 6192, 6196, 6198, 6199, 6205, 7028]);
const MISSING_MODULE_CODES: ReadonlySet<number> = new Set([2307, 2792, 7016]);
const TEMPLATE_SCOPE_CODES: ReadonlySet<number> = new Set([2304, 2552, 2582, 2580, 2591, 7005, 7006, 7031, 2448, 2454]);
const CODE_EXT_RE = /\.(?:[cm]?[jt]sx?|d\.[cm]?ts)$/i;
const FRAMEWORK_MODULE_RE = /^(?:vue|svelte|astro|@vue\/|@sveltejs\/|@astrojs\/|astro:|\$app\/|\$env\/|\$lib\b|virtual:|~icons\/)/;

function missingModuleSpecifier(message: string): string | null {
  return /['"]([^'"]+)['"]/.exec(message)?.[1] ?? null;
}

function shouldDropTs(code: number, message: string, seg: VirtualSegment, dialect: SfcDialectId, semantic: boolean, opts: SfcCheckOptions): boolean {
  if (UNUSED_CODES.has(code)) return true;
  if (seg.js && semantic) return true;
  if (dialect === "astro" && code === 1108) return true; // top-level `return Astro.redirect(...)`.
  if (MISSING_MODULE_CODES.has(code)) {
    const spec = missingModuleSpecifier(message);
    if (spec === null) return false;
    const bare = spec.split("?")[0] ?? spec;
    if (SFC_EXT_RE.test(bare)) return true; // SFC outside the loaded set: typed `any`.
    if (FRAMEWORK_MODULE_RE.test(bare)) return true;
    const relative = bare.startsWith(".") || bare.startsWith("/");
    if (!relative) return opts.reportMissingPackages !== true;
    // Assets (`./a.css`, `./logo.svg`, `?raw`) are bundler-resolved.
    const ext = path.posix.extname(bare);
    if (ext !== "" && !CODE_EXT_RE.test(bare) || spec.includes("?")) return true;
    return false;
  }
  if (seg.region !== "script" && TEMPLATE_SCOPE_CODES.has(code)) return true;
  if (dialect === "svelte" && (code === 2304 || code === 2552) && /'\$/.test(message)) return true;
  return false;
}

function unquote(name: string): string {
  return /^"[^"]*"$/.test(name) ? name.slice(1, -1) : name;
}

function rewritePropMessage(code: number, message: string, seg: VirtualSegment): string {
  const comp = seg.component ?? "component";
  const missing = /Property '([^']+)' is missing in type/.exec(message);
  if (missing) return `TS2741: ${comp} is missing required prop '${unquote(missing[1] ?? "")}'`;
  const many = /is missing the following properties from type '[^']*': ([^.]+)/.exec(message);
  if (many) return `TS2739: ${comp} is missing required props: ${(many[1] ?? "").split(",").map((p) => unquote(p.trim())).join(", ")}`;
  const unknown = /Object literal may only specify known properties, and '([^']+)' does not exist/.exec(message);
  if (unknown) return `TS${code}: ${comp} has no prop '${unquote(unknown[1] ?? "")}'`;
  const prop = seg.prop ? ` prop '${seg.prop}'` : "";
  return `TS${code}: ${comp}${prop}: ${message}`;
}

// ── checkSfcFiles ───────────────────────────────────────────────────────────────────────────────

interface LoadedFile {
  src: SfcSourceFile;
  dialect: SfcDialectId;
  abs: string;
  scan: SfcScan;
  mod: VirtualTsModule | null;
  locator: SourceLocator;
}

/**
 * Check SFC files: structural template / style issues plus TypeScript (scripts and parent -> child
 * prop contracts). Returns diagnostics sorted by file, then source position.
 */
export function checkSfcFiles(files: readonly SfcSourceFile[], options: SfcCheckOptions = {}): SfcCheckDiagnostic[] {
  const root = path.resolve(options.root ?? process.cwd());
  const loaded: LoadedFile[] = [];
  for (const f of files) {
    const dialect = f.dialect ?? dialectOfPath(f.path);
    if (!dialect) continue;
    const abs = normalize(path.resolve(root, f.path));
    const scan = scanSfc(f.text, dialect);
    loaded.push({ src: f, dialect, abs, scan, mod: null, locator: new SourceLocator(f.text, f.map, f.path) });
  }
  const reportSet = options.reportFiles ? new Set(options.reportFiles.map((p) => normalize(path.resolve(root, p)))) : null;
  const out: Array<SfcCheckDiagnostic & { _off: number }> = [];
  const push = (lf: LoadedFile, off: number, message: string, suggestion: string | null, category: SfcIssueCategory, code: number | null): void => {
    const loc = lf.locator.locate(off);
    out.push({ symbol_id: loc.symbol_id, line: loc.line, message, suggestion, file: lf.src.path, source_line: loc.source_line, column: loc.column, category, code, _off: off });
  };

  for (const lf of loaded) {
    if (reportSet && !reportSet.has(lf.abs)) continue;
    for (const issue of lf.scan.issues) push(lf, issue.start, issue.message, issue.suggestion, issue.category, null);
  }

  if (options.typeCheck !== false && loaded.length > 0) {
    const tsOptions = effectiveOptions(root, options);
    const st = getService(root, tsOptions);
    const nextFiles = new Map<string, string>();
    st.sfcByAbs.clear();
    st.edges.clear();
    for (const lf of loaded) {
      lf.mod = projectVirtualTs(lf.abs, lf.src.text, lf.dialect, lf.scan, { strictTemplates: options.strictTemplates });
      const vName = normalize(lf.mod.fileName);
      st.sfcByAbs.set(lf.abs, vName);
      nextFiles.set(vName, lf.mod.code);
    }
    nextFiles.set(normalize(path.join(root, AMBIENT_FILE)), AMBIENT_TEXT);
    for (const name of [...st.files.keys()]) if (!nextFiles.has(name)) st.files.delete(name);
    for (const [name, text] of nextFiles) {
      const prev = st.files.get(name);
      if (!prev || prev.text !== text) st.files.set(name, { text, version: (prev?.version ?? 0) + 1 });
    }
    // Build the program first so every import edge is known before choosing what to report.
    st.ls.getProgram();
    const virtToFile = new Map<string, LoadedFile>();
    for (const lf of loaded) if (lf.mod) virtToFile.set(normalize(lf.mod.fileName), lf);
    const reportedVirt = new Set<string>();
    const dependents = new Set<string>();
    for (const lf of loaded) {
      if (!lf.mod) continue;
      const v = normalize(lf.mod.fileName);
      if (!reportSet || reportSet.has(lf.abs)) reportedVirt.add(v);
    }
    if (reportSet && options.reportDependents !== false) {
      for (const [from, tos] of st.edges) {
        if (reportedVirt.has(from)) continue;
        for (const t of tos) if (reportedVirt.has(t)) dependents.add(from);
      }
    }
    for (const v of [...reportedVirt, ...dependents]) {
      const lf = virtToFile.get(v);
      if (!lf?.mod) continue;
      const onlyProps = dependents.has(v);
      const syntactic = st.ls.getSyntacticDiagnostics(v);
      const semantic = syntactic.length > 0 ? [] : st.ls.getSemanticDiagnostics(v);
      for (const [list, isSemantic] of [[syntactic, false], [semantic, true]] as const) {
        for (const d of list) {
          if (d.start === undefined || d.category !== ts.DiagnosticCategory.Error) continue;
          const hit = mapVirtualOffset(lf.mod, d.start) ?? (isSemantic ? null : nearestPreceding(lf.mod, d.start));
          if (!hit) continue;
          const text = ts.flattenDiagnosticMessageText(d.messageText, " ");
          if (shouldDropTs(d.code, text, hit.segment, lf.dialect, isSemantic, options)) continue;
          const isProp = hit.segment.region === "prop";
          if (onlyProps && !isProp) continue;
          const message = isProp ? rewritePropMessage(d.code, text, hit.segment) : `TS${d.code}: ${text}`;
          const childSpec = isProp && hit.segment.component ? lf.mod.componentImports[hit.segment.component.slice(1, -1)] ?? lf.mod.componentImports[pascalize(hit.segment.component.slice(1, -1))] : undefined;
          const suggestion = isProp
            ? `Match the props declared by ${childSpec ?? hit.segment.component ?? "the child component"}`
            : null;
          push(lf, hit.offset, message, suggestion, isProp ? "prop" : "type", Number(/^TS(\d+):/.exec(message)?.[1] ?? d.code));
        }
      }
    }
  }

  const seen = new Set<string>();
  const result: SfcCheckDiagnostic[] = [];
  out.sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : a._off - b._off));
  for (const d of out) {
    const key = `${d.file}\u0000${d.symbol_id}\u0000${d.line}\u0000${d.message}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const { _off: _unused, ...rest } = d;
    void _unused;
    result.push(rest);
  }
  return result;
}

// ── External checkers (opt-in) ──────────────────────────────────────────────────────────────────

const ANSI_RE = /\u001b\[[0-9;]*m/g;

/** Parse `vue-tsc --pretty false`, `svelte-check --output machine` or `astro check` output. */
export function parseExternalOutput(tool: ExternalTool, output: string): ExternalIssue[] {
  const issues: ExternalIssue[] = [];
  for (const rawLine of output.replace(ANSI_RE, "").split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line === "") continue;
    if (tool === "vue-tsc") {
      const m = /^(.+?)\((\d+),(\d+)\): error (TS\d+): (.*)$/.exec(line);
      if (m) issues.push({ file: m[1] ?? "", line: Number(m[2]), column: Number(m[3]), code: m[4] ?? null, message: m[5] ?? "" });
    } else if (tool === "svelte-check") {
      const m = /^\d+\s+ERROR\s+"([^"]+)"\s+(\d+):(\d+)\s+"((?:[^"\\]|\\.)*)"/.exec(line);
      if (m) {
        let message = m[4] ?? "";
        try {
          message = JSON.parse(`"${message}"`) as string;
        } catch {
          // keep raw
        }
        issues.push({ file: m[1] ?? "", line: Number(m[2]), column: Number(m[3]), code: null, message });
      }
    } else {
      const m = /^(.+?):(\d+):(\d+)\s+-\s+error(?:\s+ts\((\d+)\))?:?\s*(.*)$/.exec(line);
      if (m) issues.push({ file: m[1] ?? "", line: Number(m[2]), column: Number(m[3]), code: m[4] ? `TS${m[4]}` : null, message: m[5] ?? "" });
    }
  }
  return issues;
}

const scratchDirs: string[] = [];

function findBin(root: string, name: string): string | null {
  let dir = root;
  for (;;) {
    const p = path.join(dir, "node_modules", ".bin", name);
    if (fs.existsSync(p)) return p;
    const parent = path.dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

/** Mirror `root` into `dest` with symlinks, writing `overrides` (rel path -> text) as real files. */
function mirrorTree(root: string, dest: string, overrides: Map<string, string>): void {
  const dirsWithOverrides = new Set<string>();
  for (const rel of overrides.keys()) {
    let d = path.posix.dirname(rel);
    while (d !== "." && d !== "/" && d !== "") {
      dirsWithOverrides.add(d);
      d = path.posix.dirname(d);
    }
  }
  const walk = (rel: string): void => {
    const srcDir = path.join(root, rel);
    const outDir = path.join(dest, rel);
    fs.mkdirSync(outDir, { recursive: true });
    const entries = fs.existsSync(srcDir) ? fs.readdirSync(srcDir) : [];
    const names = new Set(entries);
    for (const o of overrides.keys()) if (path.posix.dirname(o) === (rel === "" ? "." : rel)) names.add(path.posix.basename(o));
    for (const d of dirsWithOverrides) if (path.posix.dirname(d) === (rel === "" ? "." : rel)) names.add(path.posix.basename(d));
    for (const name of names) {
      const childRel = rel === "" ? name : `${rel}/${name}`;
      if (overrides.has(childRel)) fs.writeFileSync(path.join(dest, childRel), overrides.get(childRel) ?? "");
      else if (dirsWithOverrides.has(childRel)) walk(childRel);
      else if (name !== ".git") fs.symlinkSync(path.join(root, childRel), path.join(dest, childRel));
    }
  };
  walk("");
}

/** Run the framework checkers found in `root/node_modules/.bin` on the proposed file texts. */
function runExternalCheckers(root: string, files: readonly SfcSourceFile[], dialects: ReadonlySet<SfcDialectId>, timeoutMs: number): Array<{ file: SfcSourceFile; issue: ExternalIssue }> {
  const tools: Array<[SfcDialectId, ExternalTool, string[]]> = [
    ["vue", "vue-tsc", ["--noEmit", "--pretty", "false"]],
    ["svelte", "svelte-check", ["--output", "machine", "--workspace", "."]],
    ["astro", "astro", ["check"]],
  ];
  const results: Array<{ file: SfcSourceFile; issue: ExternalIssue }> = [];
  const active = tools.filter(([d]) => dialects.has(d)).map(([d, tool, args]) => [d, tool, args, findBin(root, tool)] as const).filter((t) => t[3] !== null);
  if (active.length === 0) return results;
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "sace-sfc-check-"));
  scratchDirs.push(scratch);
  const overrides = new Map<string, string>();
  const byRel = new Map<string, SfcSourceFile>();
  for (const f of files) {
    const rel = path.relative(root, path.resolve(root, f.path)).split(path.sep).join("/");
    if (rel.startsWith("..")) continue;
    overrides.set(rel, f.text);
    byRel.set(rel, f);
  }
  try {
    mirrorTree(root, scratch, overrides);
    for (const [, tool, args, bin] of active) {
      if (!bin) continue;
      const r = spawnSync(bin, args, { cwd: scratch, encoding: "utf8", timeout: timeoutMs, env: { ...process.env, NO_COLOR: "1", FORCE_COLOR: "0" } });
      for (const issue of parseExternalOutput(tool, `${r.stdout ?? ""}\n${r.stderr ?? ""}`)) {
        const abs = path.isAbsolute(issue.file) ? issue.file : path.resolve(scratch, issue.file);
        const rel = path.relative(scratch, abs).split(path.sep).join("/");
        const file = byRel.get(rel);
        if (file) results.push({ file, issue });
      }
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
    const idx = scratchDirs.indexOf(scratch);
    if (idx >= 0) scratchDirs.splice(idx, 1);
  }
  return results;
}

function offsetOfLineCol(text: string, line: number, column: number): number {
  let off = 0;
  for (let l = 1; l < line; l++) {
    const nl = text.indexOf("\n", off);
    if (nl < 0) return text.length;
    off = nl + 1;
  }
  return Math.min(off + Math.max(column - 1, 0), text.length);
}

// ── validate_scoped ─────────────────────────────────────────────────────────────────────────────

function containerText(snapshot: Snapshot, containerId: string, ctx: SfcContext): { text: string; map: SymbolMapEntry[] } | null {
  const ctr = snapshot.containers[containerId];
  if (!ctr) return null;
  try {
    const proj = projectContainer(snapshot, containerId, ctx);
    const text = proj.files[ctr.path_meta] ?? Object.values(proj.files)[0];
    const map = proj.maps[ctr.path_meta] ?? Object.values(proj.maps)[0] ?? [];
    if (text !== undefined) return { text, map };
  } catch {
    // Fall through to plain concatenation (the SFC partition is lossless).
  }
  const members = Object.values(snapshot.symbols)
    .filter((sv) => sv.alive && sv.container_id === containerId)
    .sort((a, b) => a.order_rank - b.order_rank || ctr.members.indexOf(a.symbol_id) - ctr.members.indexOf(b.symbol_id));
  // Same 1-based `line_offset` convention as `projectContainer`.
  const proj = projectParts(members.map((sv) => ({ symbol_id: sv.symbol_id, text: sv.body })));
  return { text: proj.text, map: proj.maps };
}

/**
 * `validate_scoped`: check every SFC container holding a `toCheck` symbol (plus `prop`
 * diagnostics of components that use them). Diagnostics are limited to `toCheck` symbols, except
 * prop-contract violations, which are always reported for checked components and their parents.
 */
export const validateScoped: ValidateScopedFn = (snapshot: Snapshot, toCheck: readonly string[], ctx: SfcContext): Diagnostic[] => {
  const wanted = new Set(toCheck);
  if (wanted.size === 0) return [];
  const active = new Set(ctx.active);
  const files: SfcSourceFile[] = [];
  const checked: string[] = [];
  const checkedDialects = new Set<SfcDialectId>();
  const containerOf = new Map<string, string>();
  for (const id of wanted) {
    const sv = snapshot.symbols[id];
    if (sv) containerOf.set(sv.container_id, id);
  }
  for (const [cid, ctr] of Object.entries(snapshot.containers)) {
    const dialect = dialectOfLanguage(ctr.language) ?? dialectOfPath(ctr.path_meta);
    if (!dialect || (active.size > 0 && !active.has(dialect))) continue;
    const proj = containerText(snapshot, cid, ctx);
    if (!proj) continue;
    files.push({ path: ctr.path_meta, text: proj.text, map: proj.map, dialect });
    if (containerOf.has(cid) || ctr.members.some((m) => wanted.has(m))) {
      checked.push(ctr.path_meta);
      checkedDialects.add(dialect);
    }
  }
  if (checked.length === 0) return [];
  const root = ctx.repoRoot ?? process.cwd();
  const diags = checkSfcFiles(files, {
    root,
    reportFiles: checked,
    reportDependents: true,
    useTsconfig: ctx.repoRoot !== null,
  });
  const result: Diagnostic[] = [];
  const seen = new Set<string>();
  const add = (d: Diagnostic): void => {
    const key = `${d.symbol_id}\u0000${d.line}\u0000${d.message}`;
    if (seen.has(key)) return;
    seen.add(key);
    result.push(d);
  };
  for (const d of diags) {
    if (d.category !== "prop" && !wanted.has(d.symbol_id)) continue;
    add({ symbol_id: d.symbol_id, line: d.line, message: d.message, suggestion: d.suggestion });
  }

  if (ctx.repoRoot !== null && /^(1|true|yes)$/i.test(process.env["SACE_SFC_EXTERNAL_CHECK"] ?? "")) {
    const timeout = Number(process.env["SACE_SFC_EXTERNAL_TIMEOUT_MS"] ?? "120000") || 120000;
    const checkedSet = new Set(checked);
    for (const { file, issue } of runExternalCheckers(ctx.repoRoot, files, checkedDialects, timeout)) {
      if (!checkedSet.has(file.path)) continue;
      const loc = new SourceLocator(file.text, file.map, file.path).locate(offsetOfLineCol(file.text, issue.line, issue.column));
      if (!wanted.has(loc.symbol_id)) continue;
      const tool = (file.dialect ?? dialectOfPath(file.path)) === "astro" ? "astro check" : (file.dialect ?? dialectOfPath(file.path)) === "svelte" ? "svelte-check" : "vue-tsc";
      add({ symbol_id: loc.symbol_id, line: loc.line, message: `[${tool}] ${issue.code ? `${issue.code}: ` : ""}${issue.message}`, suggestion: null });
    }
  }
  return result;
};

/** Release the TypeScript service and any scratch directories (called on stdin EOF). */
export function dispose(): void {
  service?.ls.dispose();
  service = null;
  for (const dir of scratchDirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true });
}
