/**
 * Vue Single-File Component (`.vue`) dialect for the SACE SFC adapter (issue #13).
 *
 * ## Symbol model (lossless partition)
 *
 * A `.vue` file is cut into an ordered, gap-free, overlap-free sequence of *partition* symbols whose
 * bodies concatenate (joined with `""`) back to the exact original source, byte for byte:
 *
 * - `<template>`                -> one `vue_template` symbol (whole block).
 * - `<style>` / `<style scoped>` -> one `vue_style` symbol per block.
 * - `<script>` / `<script setup>` -> a `vue_script_open` symbol (the opening tag with all its
 *   attributes: `setup`, `lang="ts"`, `generic`, ...), one symbol per top-level TS/JS statement
 *   (`import`, `function`, `const`, `type`, `interface`, `class`, `enum`, Vue macros, composable
 *   calls, ...), and a `vue_script_close` symbol (`</script>`). Two agents editing two functions of
 *   the same `<script setup>` therefore touch two different symbols: zero conflicts.
 * - custom blocks (`<i18n>`, `<docs>`) -> one `vue_custom` symbol each.
 *
 * Text between blocks (blank lines, top-level HTML comments) belongs to the *following* symbol; the
 * rest of a line after a block / statement (trailing comment + line break) belongs to that symbol;
 * text after the last block belongs to the last symbol.
 *
 * Named slots (`<slot name="x">`) additionally get a non-partition `vue_slot` child symbol
 * (`parent_id` = the template symbol). Its body is the `<slot ...>` tag for reference only:
 * projection skips it (see {@link isVuePartitionKind} / {@link projectVueContainer}).
 *
 * ## Contracts
 *
 * The component contract (`defineProps`, `withDefaults`, `defineEmits`, `defineModel`,
 * `defineSlots`, `defineExpose`, options-API `props` / `emits`, and template `<slot>`s) is
 * extracted by {@link extractVueContract}; each contract-bearing symbol carries its share of it as
 * its SACE contract (`language: "vue"`). Cross-component references (`import X from './X.vue'`
 * plus `<X>` / `<x-kebab>` template tags) become `Instantiates` edges from the template to the child
 * component's contract symbols.
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import ts from "typescript";

import { projectParts } from "./project.js";
import type {
  Container,
  Contract,
  DependencyEdge,
  EdgeKind,
  ParsedSymbol,
  ProjectedContainer,
  SfcBlock,
  SfcBlockKind,
  SfcContext,
  SfcDialect,
  Snapshot,
  SymbolAnalysis,
  SymbolVersion,
} from "./protocol.js";

// ── Public types ────────────────────────────────────────────────────────────────────────────────

/** One top-level block of a `.vue` file (extends the shared {@link SfcBlock}). */
export interface VueBlock extends SfcBlock {
  /** Exact opening tag text, e.g. `<script setup lang="ts">`. */
  open_tag: string;
  /** 1-based line of the opening `<`. */
  line: number;
  /** 1-based line of the block's last character. */
  end_line: number;
  /** `setup` attribute present (`<script setup>`). */
  setup: boolean;
  /** `scoped` attribute present (`<style scoped>`). */
  scoped: boolean;
  /** CSS-modules binding: `module` -> `"$style"`, `module="classes"` -> `"classes"`, else `null`. */
  module: string | null;
  /** `false` when the closing tag is missing (the block then runs to end of file). */
  closed: boolean;
}

/** Symbol kinds produced by this dialect. Script statements use TypeScript-like kinds. */
export type VueSymbolKind =
  | "vue_template"
  | "vue_style"
  | "vue_custom"
  | "vue_script_open"
  | "vue_script_close"
  | "vue_slot"
  | "vue_trivia"
  | "vue_props"
  | "vue_emits"
  | "vue_model"
  | "vue_slots"
  | "vue_expose"
  | "vue_options"
  | "import"
  | "export"
  | "export_default"
  | "function"
  | "class"
  | "interface"
  | "type"
  | "enum"
  | "namespace"
  | "const"
  | "let"
  | "var"
  | "statement";

/** One extracted symbol (a partition part or a slot child). Offsets are UTF-16 indices. */
export interface VueSymbolInfo {
  /** Stable per-file key, e.g. `script_setup:value:formatLabel`, `template`, `style:scoped`. */
  key: string;
  /** `sym_<sha256(path:key)[0..12]>`. */
  symbol_id: string;
  kind: VueSymbolKind;
  display_name: string;
  namespace: string;
  visibility: "exported" | "private";
  block_kind: SfcBlockKind | null;
  /** Index into {@link VueExtraction.blocks}, or `null` for file trivia. */
  block_index: number | null;
  /** Partition range `[start, end)` (slots: the `<slot>` tag range). */
  start: number;
  end: number;
  /** Exact source text of the range; for partition parts this is the SACE body. */
  text: string;
  /** Exact 1-based line of the first meaningful token (tag `<`, declaration start after JSDoc). */
  source_line: number;
  /** 1-based line of the last meaningful character. */
  end_line: number;
  /** Names the symbol declares (functions, bindings, import locals, ...). */
  names: string[];
  /** Cleaned closest leading JSDoc (script statements), else `""`. */
  doc: string;
  /** Canonical contract surface (hashed into the SACE contract). */
  contract_surface: string;
  /** Partition parts: `null`; slots: key of their template. */
  parent_key: string | null;
  /** Vue compiler macro of a script statement (`defineProps`, ...), else `null`. */
  macro: string | null;
  /** Composable: the `useX` a statement calls, or the name of a `function useX` it defines. */
  composable: string | null;
  /** Block symbols: opening-tag attributes. */
  attrs: Record<string, string | true> | null;
  /** `true` for lossless-partition parts, `false` for child symbols (slots). */
  partition: boolean;
}

export interface VueProp {
  name: string;
  /** TypeScript type text (runtime constructors are mapped: `String` -> `string`). */
  type: string;
  required: boolean;
  default: string | null;
}

export interface VueEmit {
  name: string;
  /** Payload parameter list text, e.g. `id: number`; `null` when unknown (runtime array form). */
  payload: string | null;
}

export interface VueModel {
  /** `modelValue` unless named (`defineModel('count')`). */
  name: string;
  type: string;
  required: boolean;
  default: string | null;
}

export interface VueSlot {
  name: string;
  /** Slot prop names bound on `<slot>` (`:item="x"` -> `item`), or the `defineSlots` type text. */
  props: string[];
  /** 1-based line of the `<slot>` tag (or of the `defineSlots` member). */
  line: number;
}

export interface VueComponentContract {
  props: VueProp[];
  /** How props were declared, or `null` when the component declares none. */
  props_source: "type" | "runtime" | "options" | null;
  /** Type-argument references that could not be resolved locally (e.g. imported `Props`). */
  unresolved_types: string[];
  emits: VueEmit[];
  models: VueModel[];
  slots: VueSlot[];
  exposes: string[];
  /** Deterministic canonical text of the whole contract (sorted, one entry per line). */
  surface: string;
  contract_hash: string;
}

export interface VueImportSpecifier {
  imported: string;
  local: string;
  type_only: boolean;
}

export interface VueImport {
  source: string;
  specifiers: VueImportSpecifier[];
  type_only: boolean;
  line: number;
  /** Key of the import statement symbol. */
  symbol_key: string;
  /** `source` ends with `.vue`. */
  is_component: boolean;
}

export interface VueTemplateRef {
  /** Tag as written (`Child`, `my-child`, `Foo.Bar`). */
  tag: string;
  /** PascalCase component name (`MyChild`). */
  component: string;
  line: number;
  /** Absolute offset of the tag's `<`. */
  start: number;
  /** The import binding the tag resolves to, or `null` (global / unresolved component). */
  import: { source: string; local: string; symbol_key: string } | null;
}

export interface VueDiagnostic {
  line: number;
  message: string;
}

export interface VueExtraction {
  path: string;
  /** Script language of the component's scripts (`ts` when any block uses `lang="ts"`/`tsx`). */
  script_lang: "ts" | "js";
  blocks: VueBlock[];
  /** Lossless partition, in source order: `parts.map(p => p.text).join("") === source`. */
  parts: VueSymbolInfo[];
  /** `vue_slot` child symbols. */
  slots: VueSymbolInfo[];
  contract: VueComponentContract;
  imports: VueImport[];
  templateRefs: VueTemplateRef[];
  diagnostics: VueDiagnostic[];
}

// ── Small utilities ─────────────────────────────────────────────────────────────────────────────

function sha256Hex(input: string): string {
  return crypto.createHash("sha256").update(input, "utf8").digest("hex");
}

/** SACE symbol id of `key` in the `.vue` file at repo-relative `relPath`. */
export function vueSymbolId(relPath: string, key: string): string {
  return `sym_${sha256Hex(`${relPath}:${key}`).slice(0, 12)}`;
}

/** SACE container id of a repo-relative path (same scheme as `adapters/ts`). */
export function vueContainerId(relPath: string): string {
  return `ctr_${sha256Hex(relPath).slice(0, 12)}`;
}

/** SACE contract of a surface (`language: "vue"`). */
export function vueContract(surface: string): Contract {
  return { contract_hash: sha256Hex(`vue\0${surface}`), language: "vue", surface };
}

function lineStartsOf(text: string): number[] {
  const starts = [0];
  for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) starts.push(i + 1);
  return starts;
}

/** 1-based line of `offset` given `lineStartsOf(text)`. */
function lineAt(starts: number[], offset: number): number {
  let lo = 0;
  let hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid]! <= offset) lo = mid;
    else hi = mid - 1;
  }
  return lo + 1;
}

function collapse(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function isAlpha(ch: string | undefined): boolean {
  return ch !== undefined && /[A-Za-z]/.test(ch);
}

/** Position after `pos`'s line break when only spaces / tabs follow on the line, else `pos`. */
function markupLineTail(text: string, pos: number): number {
  let p = pos;
  while (p < text.length && (text[p] === " " || text[p] === "\t")) p++;
  if (text[p] === "\r" && text[p + 1] === "\n") return p + 2;
  if (text[p] === "\n") return p + 1;
  return pos;
}

/** Like {@link markupLineTail} but also swallows same-line trailing comments (script content). */
function scriptLineTail(text: string, pos: number): number {
  let p = pos;
  const trailing = ts.getTrailingCommentRanges(text, pos);
  if (trailing && trailing.length > 0) p = trailing[trailing.length - 1]!.end;
  while (p < text.length && (text[p] === " " || text[p] === "\t")) p++;
  if (p >= text.length) return text.length;
  if (text[p] === "\r" && text[p + 1] === "\n") return p + 2;
  if (text[p] === "\n") return p + 1;
  return pos;
}

function pascalCase(tag: string): string {
  return tag
    .split(/[-_]/)
    .filter((s) => s.length > 0)
    .map((s) => s[0]!.toUpperCase() + s.slice(1))
    .join("");
}

function cleanJsDoc(raw: string): string {
  return raw
    .replace(/^\/\*\*/, "")
    .replace(/\*\/$/, "")
    .split(/\r?\n/)
    .map((l) => l.replace(/^\s*\* ?/, "").trimEnd())
    .join("\n")
    .trim();
}

// ── Tag reading ─────────────────────────────────────────────────────────────────────────────────

interface VueAttr {
  name: string;
  value: string | null;
  /** Offset (relative to the scanned text) of the value's first character, or -1. */
  value_start: number;
}

interface RawTag {
  name: string;
  attrs: VueAttr[];
  start: number;
  /** Offset right after `>`. */
  end: number;
  self_closing: boolean;
}

const ATTR_RE = /([^\s"'<>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;

function parseAttrs(text: string, base: number): VueAttr[] {
  const out: VueAttr[] = [];
  ATTR_RE.lastIndex = 0;
  for (let m = ATTR_RE.exec(text); m; m = ATTR_RE.exec(text)) {
    const value = m[2] ?? m[3] ?? m[4] ?? null;
    let valueStart = -1;
    if (value !== null) {
      const quoted = m[2] !== undefined || m[3] !== undefined;
      valueStart = base + m.index + m[0].length - value.length - (quoted ? 1 : 0);
    }
    out.push({ name: m[1]!, value, value_start: valueStart });
  }
  return out;
}

/** Read an opening tag `<name ...>` at `i` (quote-aware). `null` when there is no closing `>`. */
function readTag(s: string, i: number): RawTag | null {
  const m = /^<([A-Za-z][^\s/>]*)/.exec(s.slice(i, i + 256));
  if (!m) return null;
  const nameEnd = i + m[0].length;
  let j = nameEnd;
  let quote: string | null = null;
  while (j < s.length) {
    const c = s[j]!;
    if (quote) {
      if (c === quote) quote = null;
    } else if (c === '"' || c === "'") {
      quote = c;
    } else if (c === ">") {
      break;
    }
    j++;
  }
  if (j >= s.length) return null;
  let attrText = s.slice(nameEnd, j);
  const selfClosing = /\/\s*$/.test(attrText);
  if (selfClosing) attrText = attrText.replace(/\/\s*$/, "");
  return {
    name: m[1]!,
    attrs: parseAttrs(attrText, nameEnd),
    start: i,
    end: j + 1,
    self_closing: selfClosing,
  };
}

function attrsRecord(attrs: VueAttr[]): Record<string, string | true> {
  const rec: Record<string, string | true> = {};
  for (const a of attrs) if (!(a.name in rec)) rec[a.name] = a.value ?? true;
  return rec;
}

/** End of the closing tag `</tag>` matching an opened raw-text block, or `null`. */
function findRawClose(s: string, tag: string, from: number): { contentEnd: number; end: number } | null {
  const re = new RegExp(`</${tag.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*>`, "ig");
  re.lastIndex = from;
  const m = re.exec(s);
  return m ? { contentEnd: m.index, end: m.index + m[0].length } : null;
}

/** Matching `</template>` for a top-level `<template>` (nested `<template>`s counted). */
function findTemplateClose(s: string, from: number): { contentEnd: number; end: number } | null {
  let depth = 1;
  let i = from;
  while (i < s.length) {
    if (s.startsWith("<!--", i)) {
      const e = s.indexOf("-->", i + 4);
      i = e < 0 ? s.length : e + 3;
      continue;
    }
    if (s.startsWith("{{", i)) {
      const e = s.indexOf("}}", i + 2);
      i = e < 0 ? s.length : e + 2;
      continue;
    }
    if (s[i] === "<" && s[i + 1] === "/") {
      const m = /^<\/([A-Za-z][^\s/>]*)\s*>/.exec(s.slice(i, i + 256));
      const gt = s.indexOf(">", i);
      if (m && m[1]!.toLowerCase() === "template") {
        depth--;
        if (depth === 0) return { contentEnd: i, end: i + m[0].length };
      }
      i = gt < 0 ? s.length : gt + 1;
      continue;
    }
    if (s[i] === "<" && isAlpha(s[i + 1])) {
      const t = readTag(s, i);
      if (!t) {
        i++;
        continue;
      }
      if (t.name.toLowerCase() === "template" && !t.self_closing) depth++;
      i = t.end;
      continue;
    }
    i++;
  }
  return null;
}

// ── Block splitting ─────────────────────────────────────────────────────────────────────────────

interface SplitResult {
  blocks: VueBlock[];
  diagnostics: VueDiagnostic[];
}

function splitVue(source: string): SplitResult {
  const starts = lineStartsOf(source);
  const blocks: VueBlock[] = [];
  const diagnostics: VueDiagnostic[] = [];
  let i = 0;
  while (i < source.length) {
    if (source.startsWith("<!--", i)) {
      const e = source.indexOf("-->", i + 4);
      i = e < 0 ? source.length : e + 3;
      continue;
    }
    if (source[i] === "<" && isAlpha(source[i + 1])) {
      const tag = readTag(source, i);
      if (!tag) {
        diagnostics.push({ line: lineAt(starts, i), message: "unterminated opening tag" });
        break;
      }
      const lower = tag.name.toLowerCase();
      const attrs = attrsRecord(tag.attrs);
      let contentStart = tag.end;
      let contentEnd = tag.end;
      let end = tag.end;
      let closed = true;
      if (!tag.self_closing) {
        const close = lower === "template" ? findTemplateClose(source, tag.end) : findRawClose(source, lower, tag.end);
        if (close) {
          contentEnd = close.contentEnd;
          end = close.end;
        } else {
          closed = false;
          contentEnd = source.length;
          end = source.length;
          diagnostics.push({ line: lineAt(starts, i), message: `unclosed <${tag.name}> block (missing </${tag.name}>)` });
        }
      } else {
        contentStart = tag.end;
      }
      let kind: SfcBlockKind;
      if (lower === "script") kind = "setup" in attrs ? "script_setup" : "script";
      else if (lower === "template") kind = "template";
      else if (lower === "style") kind = "style";
      else kind = "custom";
      const mod = attrs["module"];
      blocks.push({
        kind,
        tag: tag.name,
        lang: typeof attrs["lang"] === "string" ? attrs["lang"] : null,
        attrs,
        start: i,
        end,
        content_start: contentStart,
        content_end: contentEnd,
        content_line: lineAt(starts, contentStart),
        open_tag: source.slice(i, tag.end),
        line: lineAt(starts, i),
        end_line: lineAt(starts, Math.max(i, end - 1)),
        setup: "setup" in attrs,
        scoped: "scoped" in attrs,
        module: mod === undefined ? null : mod === true ? "$style" : mod,
        closed,
      });
      i = end;
      continue;
    }
    if (source[i] === "<" && source[i + 1] === "/") {
      const gt = source.indexOf(">", i);
      diagnostics.push({ line: lineAt(starts, i), message: "stray closing tag at top level" });
      i = gt < 0 ? source.length : gt + 1;
      continue;
    }
    i++;
  }
  const count = (k: SfcBlockKind): number => blocks.filter((b) => b.kind === k).length;
  if (count("template") > 1) diagnostics.push({ line: blocks.filter((b) => b.kind === "template")[1]!.line, message: "duplicate <template> block" });
  if (count("script") > 1) diagnostics.push({ line: blocks.filter((b) => b.kind === "script")[1]!.line, message: "duplicate <script> block" });
  if (count("script_setup") > 1) diagnostics.push({ line: blocks.filter((b) => b.kind === "script_setup")[1]!.line, message: "duplicate <script setup> block" });
  return { blocks, diagnostics };
}

/** Split a `.vue` source into its top-level blocks, in source order. Never throws. */
export function splitVueBlocks(source: string): VueBlock[] {
  return splitVue(source).blocks;
}

// ── Template scanning ───────────────────────────────────────────────────────────────────────────

interface TemplateExpr {
  text: string;
  /** Absolute offset of the expression text. */
  start: number;
  /** Event handler (`@x` / `v-on:x`). */
  handler: boolean;
}

interface TemplateScan {
  tags: RawTag[];
  exprs: TemplateExpr[];
}

function scanTemplate(source: string, from: number, to: number): TemplateScan {
  const s = source.slice(0, to);
  const tags: RawTag[] = [];
  const exprs: TemplateExpr[] = [];
  let i = from;
  while (i < to) {
    if (s.startsWith("<!--", i)) {
      const e = s.indexOf("-->", i + 4);
      i = e < 0 ? to : e + 3;
      continue;
    }
    if (s.startsWith("{{", i)) {
      const e = s.indexOf("}}", i + 2);
      const end = e < 0 ? to : e;
      exprs.push({ text: s.slice(i + 2, end), start: i + 2, handler: false });
      i = e < 0 ? to : e + 2;
      continue;
    }
    if (s[i] === "<" && s[i + 1] === "/") {
      const gt = s.indexOf(">", i);
      i = gt < 0 ? to : gt + 1;
      continue;
    }
    if (s[i] === "<" && isAlpha(s[i + 1])) {
      const t = readTag(s, i);
      if (!t) {
        i++;
        continue;
      }
      tags.push(t);
      for (const a of t.attrs) {
        if (a.value === null) continue;
        if (/^(:|@|#|v-)/.test(a.name)) {
          exprs.push({ text: a.value, start: a.value_start, handler: a.name.startsWith("@") || a.name.startsWith("v-on:") });
        }
      }
      i = t.end;
      continue;
    }
    i++;
  }
  return { tags, exprs };
}

const VUE_BUILTIN_TAGS = new Set([
  "template",
  "slot",
  "component",
  "transition",
  "transitiongroup",
  "keepalive",
  "teleport",
  "suspense",
]);

/** SVG elements whose names contain upper-case letters (they are not components). */
const SVG_CAMEL_TAGS = new Set([
  "animateMotion",
  "animateTransform",
  "clipPath",
  "feBlend",
  "feColorMatrix",
  "feComponentTransfer",
  "feComposite",
  "feConvolveMatrix",
  "feDiffuseLighting",
  "feDisplacementMap",
  "feDistantLight",
  "feDropShadow",
  "feFlood",
  "feFuncA",
  "feFuncB",
  "feFuncG",
  "feFuncR",
  "feGaussianBlur",
  "feImage",
  "feMerge",
  "feMergeNode",
  "feMorphology",
  "feOffset",
  "fePointLight",
  "feSpecularLighting",
  "feSpotLight",
  "feTile",
  "feTurbulence",
  "foreignObject",
  "linearGradient",
  "radialGradient",
  "textPath",
]);

function isComponentTag(tag: string): boolean {
  if (SVG_CAMEL_TAGS.has(tag)) return false;
  if (VUE_BUILTIN_TAGS.has(tag.replace(/-/g, "").toLowerCase())) return false;
  return /[A-Z]/.test(tag) || tag.includes("-") || tag.includes(".");
}

const IDENT_RE = /(?<![\w$.])(?<!\?\.)[A-Za-z_$][\w$]*/g;

function identifiersOf(expr: string): string[] {
  // Drop string literal contents so `'select'` does not look like an identifier.
  const stripped = expr.replace(/'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"/g, "''");
  return stripped.match(IDENT_RE) ?? [];
}

// ── Script decomposition ────────────────────────────────────────────────────────────────────────

const VUE_MACROS = new Set([
  "defineProps",
  "defineEmits",
  "defineModel",
  "defineSlots",
  "defineExpose",
  "defineOptions",
]);

const MACRO_KIND: Record<string, VueSymbolKind> = {
  defineProps: "vue_props",
  defineEmits: "vue_emits",
  defineModel: "vue_model",
  defineSlots: "vue_slots",
  defineExpose: "vue_expose",
  defineOptions: "vue_options",
};

interface MacroCall {
  macro: string;
  call: ts.CallExpression;
  /** `withDefaults(defineProps<T>(), defaults)` second argument. */
  defaults: ts.Expression | null;
}

function unwrapExpr(e: ts.Expression): ts.Expression {
  let cur = e;
  for (;;) {
    if (ts.isParenthesizedExpression(cur) || ts.isAsExpression(cur) || ts.isNonNullExpression(cur)) cur = cur.expression;
    else if (ts.isSatisfiesExpression(cur)) cur = cur.expression;
    else if (ts.isAwaitExpression(cur)) cur = cur.expression;
    else return cur;
  }
}

function macroCallOf(e: ts.Expression | undefined): MacroCall | null {
  if (!e) return null;
  const x = unwrapExpr(e);
  if (!ts.isCallExpression(x) || !ts.isIdentifier(x.expression)) return null;
  const callee = x.expression.text;
  if (VUE_MACROS.has(callee)) return { macro: callee, call: x, defaults: null };
  if (callee === "withDefaults" && x.arguments.length > 0) {
    const inner = macroCallOf(x.arguments[0]);
    if (inner && inner.macro === "defineProps") return { ...inner, defaults: x.arguments[1] ?? null };
  }
  return null;
}

function calleeName(e: ts.Expression | undefined): string | null {
  if (!e) return null;
  const x = unwrapExpr(e);
  if (ts.isCallExpression(x)) {
    const c = x.expression;
    if (ts.isIdentifier(c)) return c.text;
    if (ts.isPropertyAccessExpression(c)) return c.getText();
  }
  return null;
}

function bindingNames(name: ts.BindingName, out: string[]): void {
  if (ts.isIdentifier(name)) out.push(name.text);
  else
    for (const el of name.elements) {
      if (ts.isBindingElement(el)) bindingNames(el.name, out);
    }
}

function hasModifier(node: ts.Node, kind: ts.SyntaxKind): boolean {
  return ts.canHaveModifiers(node) ? (ts.getModifiers(node) ?? []).some((m) => m.kind === kind) : false;
}

function scriptKindFor(lang: string | null): ts.ScriptKind {
  switch ((lang ?? "").toLowerCase()) {
    case "ts":
      return ts.ScriptKind.TS;
    case "tsx":
      return ts.ScriptKind.TSX;
    case "jsx":
      return ts.ScriptKind.JSX;
    default:
      return ts.ScriptKind.JS;
  }
}

/** Classification of one top-level statement. */
interface StatementInfo {
  kind: VueSymbolKind;
  /** Key suffix (after the block prefix). */
  keyTail: string;
  display: string;
  namespace: string;
  names: string[];
  exported: boolean;
  macro: MacroCall | null;
  composable: string | null;
  surface: string;
}

function classifyStatement(stmt: ts.Statement, sf: ts.SourceFile): StatementInfo {
  const exported = hasModifier(stmt, ts.SyntaxKind.ExportKeyword);
  const isDefault = hasModifier(stmt, ts.SyntaxKind.DefaultKeyword);
  const text = stmt.getText(sf);
  const base = { exported, macro: null, composable: null } as const;

  if (ts.isImportDeclaration(stmt)) {
    const spec = ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : stmt.moduleSpecifier.getText(sf);
    const names: string[] = [];
    const clause = stmt.importClause;
    if (clause?.name) names.push(clause.name.text);
    const nb = clause?.namedBindings;
    if (nb && ts.isNamespaceImport(nb)) names.push(nb.name.text);
    if (nb && ts.isNamedImports(nb)) for (const el of nb.elements) names.push(el.name.text);
    return { ...base, kind: "import", keyTail: `import:${spec}`, display: spec, namespace: "value", names, surface: collapse(text) };
  }
  if (ts.isExportDeclaration(stmt)) {
    const spec = stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : null;
    const names: string[] = [];
    if (stmt.exportClause && ts.isNamedExports(stmt.exportClause)) for (const el of stmt.exportClause.elements) names.push(el.name.text);
    const tail = spec ?? names.join(",");
    return { ...base, exported: true, kind: "export", keyTail: `export:${tail}`, display: tail || "export", namespace: "value", names, surface: collapse(text) };
  }
  if (ts.isExportAssignment(stmt)) {
    return { ...base, exported: true, kind: "export_default", keyTail: "export:default", display: "default", namespace: "value", names: ["default"], surface: "export default" };
  }
  if (ts.isFunctionDeclaration(stmt)) {
    const name = stmt.name?.text ?? "default";
    const head = stmt.body ? text.slice(0, stmt.body.getStart(sf) - stmt.getStart(sf)) : text;
    return {
      ...base,
      exported: exported || isDefault,
      kind: "function",
      keyTail: `value:${name}`,
      display: name,
      namespace: "value",
      names: [name],
      composable: /^use[A-Z0-9_]/.test(name) ? name : null,
      surface: collapse(head),
    };
  }
  if (ts.isClassDeclaration(stmt)) {
    const name = stmt.name?.text ?? "default";
    const head = text.slice(0, Math.max(0, stmt.members.pos - stmt.getStart(sf)));
    return { ...base, exported: exported || isDefault, kind: "class", keyTail: `value:${name}`, display: name, namespace: "both", names: [name], surface: collapse(head) };
  }
  if (ts.isInterfaceDeclaration(stmt)) {
    const name = stmt.name.text;
    return { ...base, kind: "interface", keyTail: `type:${name}`, display: name, namespace: "type", names: [name], surface: collapse(text) };
  }
  if (ts.isTypeAliasDeclaration(stmt)) {
    const name = stmt.name.text;
    return { ...base, kind: "type", keyTail: `type:${name}`, display: name, namespace: "type", names: [name], surface: collapse(text) };
  }
  if (ts.isEnumDeclaration(stmt)) {
    const name = stmt.name.text;
    return { ...base, kind: "enum", keyTail: `value:${name}`, display: name, namespace: "both", names: [name], surface: collapse(text) };
  }
  if (ts.isModuleDeclaration(stmt)) {
    const name = stmt.name.getText(sf);
    return { ...base, kind: "namespace", keyTail: `value:${name}`, display: name, namespace: "both", names: [name], surface: `namespace ${name}` };
  }
  if (ts.isVariableStatement(stmt)) {
    const list = stmt.declarationList;
    const kw: VueSymbolKind = (list.flags & ts.NodeFlags.Const) !== 0 ? "const" : (list.flags & ts.NodeFlags.Let) !== 0 ? "let" : "var";
    const rawNames: string[] = [];
    for (const d of list.declarations) bindingNames(d.name, rawNames);
    const names = [...new Set(rawNames)];
    const first = list.declarations[0];
    const macro = list.declarations.length === 1 ? macroCallOf(first?.initializer) : null;
    const called = list.declarations.length === 1 ? calleeName(first?.initializer) : null;
    const composable = called && /^use[A-Z0-9_]/.test(called) ? called : null;
    const display = names.join(", ") || `${kw}`;
    if (macro) {
      const tail = macro.macro === "defineModel" ? `macro:defineModel:${modelNameOf(macro.call)}` : `macro:${macro.macro}`;
      return { ...base, exported, kind: MACRO_KIND[macro.macro]!, keyTail: tail, display, namespace: "value", names, macro, composable: null, surface: "" };
    }
    const sigs = list.declarations.map((d) => {
      const n = d.name.getText(sf);
      if (d.type) return `${kw} ${n}: ${collapse(d.type.getText(sf))}`;
      const init = d.initializer ? unwrapExpr(d.initializer) : undefined;
      if (init && (ts.isArrowFunction(init) || ts.isFunctionExpression(init))) {
        const params = init.parameters.map((p) => p.getText(sf)).join(", ");
        const ret = init.type ? `: ${init.type.getText(sf)}` : "";
        return `${kw} ${n}(${collapse(params)})${collapse(ret)}`;
      }
      if (composable) return `${kw} ${n} = ${composable}()`;
      return `${kw} ${n}`;
    });
    return { ...base, exported, kind: kw, keyTail: `value:${names.join(",")}`, display, namespace: "value", names, composable, surface: (exported ? "export " : "") + sigs.join("; ") };
  }
  if (ts.isExpressionStatement(stmt)) {
    const macro = macroCallOf(stmt.expression);
    if (macro) {
      const tail = macro.macro === "defineModel" ? `macro:defineModel:${modelNameOf(macro.call)}` : `macro:${macro.macro}`;
      return { ...base, kind: MACRO_KIND[macro.macro]!, keyTail: tail, display: macro.macro, namespace: "value", names: [], macro, surface: "" };
    }
    const called = calleeName(stmt.expression);
    if (called) {
      return {
        ...base,
        kind: "statement",
        keyTail: `stmt:${called}`,
        display: called,
        namespace: "value",
        names: [],
        composable: /^use[A-Z0-9_]/.test(called) ? called : null,
        surface: `${called}()`,
      };
    }
  }
  const sk = ts.SyntaxKind[stmt.kind];
  return { ...base, kind: "statement", keyTail: `stmt:${sk}`, display: sk, namespace: "value", names: [], surface: collapse(text) };
}

function modelNameOf(call: ts.CallExpression): string {
  const a0 = call.arguments[0];
  return a0 && ts.isStringLiteralLike(a0) ? a0.text : "modelValue";
}

function leadingDoc(sf: ts.SourceFile, stmt: ts.Node): string {
  const ranges = ts.getLeadingCommentRanges(sf.text, stmt.getFullStart()) ?? [];
  for (let i = ranges.length - 1; i >= 0; i--) {
    const raw = sf.text.slice(ranges[i]!.pos, ranges[i]!.end);
    if (raw.startsWith("/**") && raw !== "/**/") return cleanJsDoc(raw);
  }
  return "";
}

// ── Contract extraction ─────────────────────────────────────────────────────────────────────────

interface ParsedScript {
  block: VueBlock;
  sf: ts.SourceFile;
  /** Absolute offset of `sf` position 0. */
  offset: number;
}

type TypeDecl = { node: ts.InterfaceDeclaration | ts.TypeAliasDeclaration; sf: ts.SourceFile };

interface Members {
  members: { node: ts.TypeElement; sf: ts.SourceFile }[];
  unresolved: string[];
}

function resolveMembers(type: ts.TypeNode, sf: ts.SourceFile, decls: Map<string, TypeDecl>, depth = 0): Members {
  const out: Members = { members: [], unresolved: [] };
  if (depth > 8) {
    out.unresolved.push(type.getText(sf));
    return out;
  }
  if (ts.isTypeLiteralNode(type)) {
    for (const m of type.members) out.members.push({ node: m, sf });
  } else if (ts.isParenthesizedTypeNode(type)) {
    return resolveMembers(type.type, sf, decls, depth + 1);
  } else if (ts.isIntersectionTypeNode(type)) {
    for (const t of type.types) {
      const r = resolveMembers(t, sf, decls, depth + 1);
      out.members.push(...r.members);
      out.unresolved.push(...r.unresolved);
    }
  } else if (ts.isTypeReferenceNode(type) && ts.isIdentifier(type.typeName) && decls.has(type.typeName.text)) {
    const d = decls.get(type.typeName.text)!;
    if (ts.isInterfaceDeclaration(d.node)) {
      for (const h of d.node.heritageClauses ?? []) {
        for (const ht of h.types) {
          if (ts.isIdentifier(ht.expression) && decls.has(ht.expression.text)) {
            const inner = decls.get(ht.expression.text)!;
            const r = ts.isInterfaceDeclaration(inner.node)
              ? resolveMembers(ts.factory.createTypeReferenceNode(ht.expression.text), inner.sf, decls, depth + 1)
              : resolveMembers(inner.node.type, inner.sf, decls, depth + 1);
            out.members.push(...r.members);
            out.unresolved.push(...r.unresolved);
          } else {
            out.unresolved.push(ht.getText(d.sf));
          }
        }
      }
      for (const m of d.node.members) out.members.push({ node: m, sf: d.sf });
    } else {
      return resolveMembers(d.node.type, d.sf, decls, depth + 1);
    }
  } else {
    out.unresolved.push(type.pos >= 0 ? type.getText(sf) : "?");
  }
  return out;
}

function memberName(name: ts.PropertyName | undefined, sf: ts.SourceFile): string {
  if (!name) return "";
  if (ts.isIdentifier(name) || ts.isStringLiteral(name) || ts.isNumericLiteral(name) || ts.isPrivateIdentifier(name)) return name.text;
  return name.getText(sf);
}

const RUNTIME_TYPES: Record<string, string> = {
  String: "string",
  Number: "number",
  Boolean: "boolean",
  Array: "unknown[]",
  Object: "Record<string, unknown>",
  Function: "(...args: any[]) => any",
  Symbol: "symbol",
  BigInt: "bigint",
  Date: "Date",
  Promise: "Promise<unknown>",
};

function runtimeType(e: ts.Expression, sf: ts.SourceFile): string {
  if (ts.isAsExpression(e)) {
    const t = e.type;
    if (ts.isTypeReferenceNode(t) && t.typeName.getText(sf) === "PropType" && t.typeArguments?.[0]) return collapse(t.typeArguments[0].getText(sf));
    return runtimeType(e.expression, sf);
  }
  if (ts.isParenthesizedExpression(e)) return runtimeType(e.expression, sf);
  if (ts.isIdentifier(e)) return RUNTIME_TYPES[e.text] ?? e.text;
  if (ts.isArrayLiteralExpression(e)) return e.elements.map((x) => runtimeType(x, sf)).join(" | ") || "any";
  if (e.kind === ts.SyntaxKind.NullKeyword) return "any";
  return collapse(e.getText(sf));
}

function objectProp(obj: ts.ObjectLiteralExpression, name: string): ts.Expression | null {
  for (const p of obj.properties) {
    if (ts.isPropertyAssignment(p) && memberName(p.name, obj.getSourceFile()) === name) return p.initializer;
    if (ts.isShorthandPropertyAssignment(p) && p.name.text === name) return p.name;
    if (ts.isMethodDeclaration(p) && memberName(p.name, obj.getSourceFile()) === name) return null;
  }
  return null;
}

function runtimeProps(arg: ts.Expression, sf: ts.SourceFile): VueProp[] {
  const e = unwrapExpr(arg);
  const out: VueProp[] = [];
  if (ts.isArrayLiteralExpression(e)) {
    for (const el of e.elements) if (ts.isStringLiteralLike(el)) out.push({ name: el.text, type: "any", required: false, default: null });
    return out;
  }
  if (!ts.isObjectLiteralExpression(e)) return out;
  for (const p of e.properties) {
    if (ts.isShorthandPropertyAssignment(p)) {
      out.push({ name: p.name.text, type: "any", required: false, default: null });
      continue;
    }
    if (!ts.isPropertyAssignment(p)) continue;
    const name = memberName(p.name, sf);
    const v = p.initializer;
    const inner = ts.isAsExpression(v) ? v : unwrapExpr(v);
    if (ts.isObjectLiteralExpression(inner)) {
      const t = objectProp(inner, "type");
      const r = objectProp(inner, "required");
      const d = objectProp(inner, "default");
      out.push({
        name,
        type: t ? runtimeType(t, sf) : "any",
        required: r !== null && r.kind === ts.SyntaxKind.TrueKeyword,
        default: d ? collapse(d.getText(sf)) : null,
      });
    } else {
      out.push({ name, type: runtimeType(v, sf), required: false, default: null });
    }
  }
  return out;
}

function runtimeEmits(arg: ts.Expression, sf: ts.SourceFile): VueEmit[] {
  const e = unwrapExpr(arg);
  const out: VueEmit[] = [];
  if (ts.isArrayLiteralExpression(e)) {
    for (const el of e.elements) if (ts.isStringLiteralLike(el)) out.push({ name: el.text, payload: null });
  } else if (ts.isObjectLiteralExpression(e)) {
    for (const p of e.properties) {
      const name = memberName(p.name, sf);
      let payload: string | null = null;
      const fn = ts.isPropertyAssignment(p) ? unwrapExpr(p.initializer) : ts.isMethodDeclaration(p) ? p : null;
      if (fn && (ts.isArrowFunction(fn) || ts.isFunctionExpression(fn) || ts.isMethodDeclaration(fn))) {
        payload = collapse(fn.parameters.map((x) => x.getText(sf)).join(", "));
      }
      out.push({ name, payload });
    }
  }
  return out;
}

function typeEmits(type: ts.TypeNode, sf: ts.SourceFile, decls: Map<string, TypeDecl>): { emits: VueEmit[]; unresolved: string[] } {
  const r = resolveMembers(type, sf, decls);
  const emits: VueEmit[] = [];
  for (const { node, sf: msf } of r.members) {
    if (ts.isCallSignatureDeclaration(node)) {
      const [first, ...rest] = node.parameters;
      const payload = collapse(rest.map((p) => p.getText(msf)).join(", "));
      const names: string[] = [];
      const collect = (t: ts.TypeNode | undefined): void => {
        if (!t) return;
        if (ts.isLiteralTypeNode(t) && ts.isStringLiteralLike(t.literal)) names.push(t.literal.text);
        else if (ts.isUnionTypeNode(t)) t.types.forEach(collect);
        else if (ts.isParenthesizedTypeNode(t)) collect(t.type);
      };
      collect(first?.type);
      for (const n of names) emits.push({ name: n, payload });
    } else if (ts.isPropertySignature(node)) {
      const t = node.type;
      const payload = t && ts.isTupleTypeNode(t) ? collapse(t.elements.map((x) => x.getText(msf)).join(", ")) : t ? collapse(t.getText(msf)) : null;
      emits.push({ name: memberName(node.name, msf), payload });
    } else if (ts.isMethodSignature(node)) {
      emits.push({ name: memberName(node.name, msf), payload: collapse(node.parameters.map((p) => p.getText(msf)).join(", ")) });
    }
  }
  return { emits, unresolved: r.unresolved };
}

function typeProps(type: ts.TypeNode, sf: ts.SourceFile, decls: Map<string, TypeDecl>): { props: VueProp[]; unresolved: string[] } {
  const r = resolveMembers(type, sf, decls);
  const props: VueProp[] = [];
  for (const { node, sf: msf } of r.members) {
    if (ts.isPropertySignature(node)) {
      props.push({ name: memberName(node.name, msf), type: node.type ? collapse(node.type.getText(msf)) : "any", required: !node.questionToken, default: null });
    } else if (ts.isMethodSignature(node)) {
      const params = node.parameters.map((p) => p.getText(msf)).join(", ");
      const ret = node.type ? node.type.getText(msf) : "void";
      props.push({ name: memberName(node.name, msf), type: collapse(`(${params}) => ${ret}`), required: !node.questionToken, default: null });
    }
  }
  return { props, unresolved: r.unresolved };
}

interface ContractParts {
  props: VueProp[];
  props_source: VueComponentContract["props_source"];
  unresolved: string[];
  emits: VueEmit[];
  models: VueModel[];
  slots: VueSlot[];
  exposes: string[];
}

function emptyParts(): ContractParts {
  return { props: [], props_source: null, unresolved: [], emits: [], models: [], slots: [], exposes: [] };
}

/** Contract contribution of one macro call. */
function macroContract(m: MacroCall, decl: ts.VariableDeclaration | null, sf: ts.SourceFile, decls: Map<string, TypeDecl>, lineOf: (pos: number) => number): ContractParts {
  const out = emptyParts();
  const typeArg = m.call.typeArguments?.[0];
  const arg0 = m.call.arguments[0];
  switch (m.macro) {
    case "defineProps": {
      if (typeArg) {
        const r = typeProps(typeArg, sf, decls);
        out.props = r.props;
        out.unresolved = r.unresolved;
        out.props_source = "type";
      } else if (arg0) {
        out.props = runtimeProps(arg0, sf);
        out.props_source = "runtime";
      } else {
        out.props_source = "runtime";
      }
      const defaults = new Map<string, string>();
      if (m.defaults) {
        const d = unwrapExpr(m.defaults);
        if (ts.isObjectLiteralExpression(d)) {
          for (const p of d.properties) {
            if (ts.isPropertyAssignment(p)) defaults.set(memberName(p.name, sf), collapse(p.initializer.getText(sf)));
            else if (ts.isMethodDeclaration(p)) defaults.set(memberName(p.name, sf), collapse(p.getText(sf)));
            else if (ts.isShorthandPropertyAssignment(p)) defaults.set(p.name.text, p.name.text);
          }
        }
      }
      // Reactive props destructure: `const { a = 1 } = defineProps<...>()` (Vue 3.5).
      if (decl && ts.isObjectBindingPattern(decl.name)) {
        for (const el of decl.name.elements) {
          if (!el.initializer) continue;
          const key = el.propertyName ? memberName(el.propertyName, sf) : ts.isIdentifier(el.name) ? el.name.text : "";
          if (key) defaults.set(key, collapse(el.initializer.getText(sf)));
        }
      }
      for (const p of out.props) {
        const d = defaults.get(p.name);
        if (d !== undefined) {
          p.default = d;
          if (out.props_source === "type") p.required = false;
        }
      }
      break;
    }
    case "defineEmits": {
      if (typeArg) {
        const r = typeEmits(typeArg, sf, decls);
        out.emits = r.emits;
        out.unresolved = r.unresolved;
      } else if (arg0) {
        out.emits = runtimeEmits(arg0, sf);
      }
      break;
    }
    case "defineModel": {
      const name = modelNameOf(m.call);
      const optsArg = m.call.arguments.find((a) => ts.isObjectLiteralExpression(unwrapExpr(a)));
      const opts = optsArg ? (unwrapExpr(optsArg) as ts.ObjectLiteralExpression) : null;
      let type = typeArg ? collapse(typeArg.getText(sf)) : "any";
      let required = false;
      let def: string | null = null;
      if (opts) {
        const t = objectProp(opts, "type");
        if (t && !typeArg) type = runtimeType(t, sf);
        const r = objectProp(opts, "required");
        required = r !== null && r.kind === ts.SyntaxKind.TrueKeyword;
        const d = objectProp(opts, "default");
        if (d) def = collapse(d.getText(sf));
      }
      out.models.push({ name, type, required, default: def });
      break;
    }
    case "defineSlots": {
      if (typeArg) {
        const r = resolveMembers(typeArg, sf, decls);
        for (const { node, sf: msf } of r.members) {
          const name = memberName(node.name, msf);
          let props: string[] = [];
          if (ts.isMethodSignature(node) || ts.isPropertySignature(node)) {
            const sig = ts.isMethodSignature(node) ? node : node.type && ts.isFunctionTypeNode(node.type) ? node.type : null;
            const p0 = sig?.parameters[0];
            if (p0?.type) props = [collapse(p0.type.getText(msf))];
          }
          out.slots.push({ name, props, line: lineOf(node.getStart(msf)) });
        }
        out.unresolved = r.unresolved;
      }
      break;
    }
    case "defineExpose": {
      const e = arg0 ? unwrapExpr(arg0) : null;
      if (e && ts.isObjectLiteralExpression(e)) {
        for (const p of e.properties) out.exposes.push(memberName(p.name, sf));
      }
      break;
    }
    default:
      break;
  }
  return out;
}

/** Options API `export default { props, emits }` / `export default defineComponent({...})`. */
function optionsContract(stmt: ts.ExportAssignment, sf: ts.SourceFile): ContractParts {
  const out = emptyParts();
  let e = unwrapExpr(stmt.expression);
  if (ts.isCallExpression(e) && e.arguments[0]) e = unwrapExpr(e.arguments[0]);
  if (!ts.isObjectLiteralExpression(e)) return out;
  const props = objectProp(e, "props");
  if (props) {
    out.props = runtimeProps(props, sf);
    out.props_source = "options";
  }
  const emits = objectProp(e, "emits");
  if (emits) out.emits = runtimeEmits(emits, sf);
  const expose = objectProp(e, "expose");
  if (expose && ts.isArrayLiteralExpression(expose)) {
    for (const el of expose.elements) if (ts.isStringLiteralLike(el)) out.exposes.push(el.text);
  }
  return out;
}

function mergeParts(into: ContractParts, p: ContractParts): void {
  into.props.push(...p.props);
  if (p.props_source && !into.props_source) into.props_source = p.props_source;
  into.unresolved.push(...p.unresolved);
  into.emits.push(...p.emits);
  into.models.push(...p.models);
  into.slots.push(...p.slots);
  into.exposes.push(...p.exposes);
}

function byName<T extends { name: string }>(a: T, b: T): number {
  return a.name < b.name ? -1 : a.name > b.name ? 1 : 0;
}

/** Canonical, order-independent surface lines of (part of) a component contract. */
function surfaceLines(p: ContractParts): string[] {
  const lines: string[] = [];
  if (p.props_source && p.props.length === 0 && p.unresolved.length === 0) lines.push("props {}");
  for (const x of [...p.props].sort(byName)) lines.push(`prop ${x.name}${x.required ? "" : "?"}: ${x.type}${x.default !== null ? ` = ${x.default}` : ""}`);
  for (const u of [...new Set(p.unresolved)].sort()) lines.push(`unresolved ${u}`);
  for (const x of [...p.emits].sort(byName)) lines.push(`emit ${x.name}(${x.payload ?? "..."})`);
  for (const x of [...p.models].sort(byName)) lines.push(`model ${x.name}${x.required ? "" : "?"}: ${x.type}${x.default !== null ? ` = ${x.default}` : ""}`);
  for (const x of [...p.slots].sort(byName)) lines.push(`slot ${x.name}(${x.props.join(", ")})`);
  for (const x of [...new Set(p.exposes)].sort()) lines.push(`expose ${x}`);
  return lines;
}

function finishContract(p: ContractParts): VueComponentContract {
  const surface = surfaceLines(p).join("\n");
  return {
    props: p.props,
    props_source: p.props_source,
    unresolved_types: [...new Set(p.unresolved)],
    emits: p.emits,
    models: p.models,
    slots: p.slots,
    exposes: [...new Set(p.exposes)],
    surface,
    contract_hash: vueContract(surface).contract_hash,
  };
}

// ── Extraction ──────────────────────────────────────────────────────────────────────────────────

/**
 * Extract the lossless symbol partition, slots, component contract, imports and template
 * component references of one `.vue` source. `relPath` (repo-relative POSIX) seeds symbol ids.
 * Never throws on malformed input (problems are reported in `diagnostics`).
 */
export function extractVue(source: string, relPath = "Component.vue"): VueExtraction {
  const starts = lineStartsOf(source);
  const lineOf = (pos: number): number => lineAt(starts, pos);
  const { blocks, diagnostics } = splitVue(source);
  const parts: VueSymbolInfo[] = [];
  const slots: VueSymbolInfo[] = [];
  const imports: VueImport[] = [];
  const templateRefs: VueTemplateRef[] = [];
  const usedKeys = new Map<string, number>();
  const uniqueKey = (k: string): string => {
    const n = usedKeys.get(k) ?? 0;
    usedKeys.set(k, n + 1);
    return n === 0 ? k : `${k}#${n}`;
  };

  // Parse every script first (contract type resolution spans both `<script>` blocks).
  const scripts: ParsedScript[] = [];
  const typeDecls = new Map<string, TypeDecl>();
  let scriptLang: "ts" | "js" = "js";
  for (const b of blocks) {
    if (b.kind !== "script" && b.kind !== "script_setup") continue;
    const lang = (b.lang ?? "js").toLowerCase();
    if (lang === "ts" || lang === "tsx") scriptLang = "ts";
    const sk = scriptKindFor(b.lang);
    const ext = sk === ts.ScriptKind.TSX ? "tsx" : sk === ts.ScriptKind.TS ? "ts" : sk === ts.ScriptKind.JSX ? "jsx" : "js";
    const sf = ts.createSourceFile(`${relPath}.${b.kind}.${ext}`, source.slice(b.content_start, b.content_end), ts.ScriptTarget.Latest, true, sk);
    scripts.push({ block: b, sf, offset: b.content_start });
    for (const st of sf.statements) {
      if ((ts.isInterfaceDeclaration(st) || ts.isTypeAliasDeclaration(st)) && !typeDecls.has(st.name.text)) typeDecls.set(st.name.text, { node: st, sf });
    }
  }

  const contractAll = emptyParts();
  let cursor = 0;
  const symbolBase = (
    key: string,
    kind: VueSymbolKind,
    start: number,
    end: number,
    sourceLine: number,
    endPos: number,
  ): Pick<VueSymbolInfo, "key" | "symbol_id" | "kind" | "start" | "end" | "text" | "source_line" | "end_line"> => ({
    key,
    symbol_id: vueSymbolId(relPath, key),
    kind,
    start,
    end,
    text: source.slice(start, end),
    source_line: sourceLine,
    end_line: lineOf(Math.max(start, endPos - 1)),
  });

  const blockSurface = (b: VueBlock): string => {
    const attrs = Object.keys(b.attrs)
      .sort()
      .map((k) => (b.attrs[k] === true ? k : `${k}=${JSON.stringify(b.attrs[k])}`));
    return `<${b.tag.toLowerCase()}${attrs.length ? " " + attrs.join(" ") : ""}>`;
  };

  for (const [bi, b] of blocks.entries()) {
    const blockEnd = b.closed ? markupLineTail(source, b.end) : b.end;
    if (b.kind === "script" || b.kind === "script_setup") {
      const ps = scripts.find((s) => s.block === b)!;
      const prefix = uniqueKey(b.kind);
      const content = ps.sf.text;
      const openEnd = Math.max(b.content_start, Math.min(b.content_end, markupLineTail(source, b.content_start)));
      parts.push({
        ...symbolBase(`${prefix}:open`, "vue_script_open", cursor, openEnd, b.line, b.content_start),
        display_name: b.open_tag,
        namespace: "markup",
        visibility: "private",
        block_kind: b.kind,
        block_index: bi,
        names: [],
        doc: "",
        contract_surface: blockSurface(b),
        parent_key: null,
        macro: null,
        composable: null,
        attrs: b.attrs,
        partition: true,
      });
      cursor = openEnd;
      for (const stmt of ps.sf.statements) {
        const info = classifyStatement(stmt, ps.sf);
        const stmtEnd = ps.offset + scriptLineTail(content, stmt.end);
        const end = Math.max(cursor, Math.min(b.content_end, stmtEnd));
        const key = uniqueKey(`${prefix}:${info.keyTail}`);
        let surface = info.surface;
        if (info.macro) {
          const decl = ts.isVariableStatement(stmt) ? (stmt.declarationList.declarations[0] ?? null) : null;
          const mc = macroContract(info.macro, decl, ps.sf, typeDecls, (p) => lineOf(ps.offset + p));
          mergeParts(contractAll, mc);
          surface = [`${info.macro.macro}`, ...surfaceLines(mc)].join("\n");
        } else if (ts.isExportAssignment(stmt)) {
          const oc = optionsContract(stmt, ps.sf);
          mergeParts(contractAll, oc);
          surface = ["export default", ...surfaceLines(oc)].join("\n");
        }
        if (ts.isImportDeclaration(stmt) && ts.isStringLiteral(stmt.moduleSpecifier)) {
          const clause = stmt.importClause;
          const specs: VueImportSpecifier[] = [];
          const typeOnly = !!clause?.isTypeOnly;
          if (clause?.name) specs.push({ imported: "default", local: clause.name.text, type_only: typeOnly });
          const nb = clause?.namedBindings;
          if (nb && ts.isNamespaceImport(nb)) specs.push({ imported: "*", local: nb.name.text, type_only: typeOnly });
          if (nb && ts.isNamedImports(nb)) {
            for (const el of nb.elements) specs.push({ imported: (el.propertyName ?? el.name).text, local: el.name.text, type_only: typeOnly || el.isTypeOnly });
          }
          const src = stmt.moduleSpecifier.text;
          imports.push({ source: src, specifiers: specs, type_only: typeOnly, line: lineOf(ps.offset + stmt.getStart(ps.sf)), symbol_key: key, is_component: src.toLowerCase().endsWith(".vue") });
        }
        const isContract = info.macro !== null && info.macro.macro !== "defineOptions";
        parts.push({
          ...symbolBase(key, info.kind, cursor, end, lineOf(ps.offset + stmt.getStart(ps.sf)), ps.offset + stmt.end),
          display_name: info.display,
          namespace: info.namespace,
          visibility: info.exported || isContract ? "exported" : "private",
          block_kind: b.kind,
          block_index: bi,
          names: info.names,
          doc: leadingDoc(ps.sf, stmt),
          contract_surface: surface,
          parent_key: null,
          macro: info.macro?.macro ?? null,
          composable: info.composable,
          attrs: null,
          partition: true,
        });
        cursor = end;
      }
      const closeStart = Math.min(cursor, blockEnd);
      parts.push({
        ...symbolBase(`${prefix}:close`, "vue_script_close", closeStart, blockEnd, lineOf(b.closed ? b.content_end : Math.max(0, b.end - 1)), b.end),
        display_name: `</${b.tag}>`,
        namespace: "markup",
        visibility: "private",
        block_kind: b.kind,
        block_index: bi,
        names: [],
        doc: "",
        contract_surface: `</${b.tag.toLowerCase()}>`,
        parent_key: null,
        macro: null,
        composable: null,
        attrs: null,
        partition: true,
      });
      cursor = blockEnd;
      continue;
    }

    let kind: VueSymbolKind;
    let keyBase: string;
    if (b.kind === "template") {
      kind = "vue_template";
      keyBase = "template";
    } else if (b.kind === "style") {
      kind = "vue_style";
      keyBase = b.module !== null ? `style:module:${b.module}` : b.scoped ? "style:scoped" : "style";
    } else {
      kind = "vue_custom";
      keyBase = `custom:${b.tag.toLowerCase()}`;
    }
    const key = uniqueKey(keyBase);
    let surface = blockSurface(b);
    const part: VueSymbolInfo = {
      ...symbolBase(key, kind, cursor, blockEnd, b.line, b.end),
      display_name: b.open_tag,
      namespace: "markup",
      visibility: "private",
      block_kind: b.kind,
      block_index: bi,
      names: [],
      doc: "",
      contract_surface: surface,
      parent_key: null,
      macro: null,
      composable: null,
      attrs: b.attrs,
      partition: true,
    };
    if (b.kind === "template") {
      const scan = scanTemplate(source, b.content_start, b.content_end);
      const slotParts = emptyParts();
      for (const t of scan.tags) {
        if (t.name === "slot") {
          let name = "default";
          const props: string[] = [];
          for (const a of t.attrs) {
            if (a.name === "name") name = a.value ?? "default";
            else if (a.name === ":name" || a.name === "v-bind:name") name = `[${a.value ?? ""}]`;
            else if (a.name.startsWith(":")) props.push(a.name.slice(1));
            else if (a.name.startsWith("v-bind:")) props.push(a.name.slice(7));
            else if (a.name === "v-bind") props.push(`...${a.value ?? ""}`);
            else if (!a.name.startsWith("@") && !a.name.startsWith("v-")) props.push(a.name);
          }
          props.sort();
          const slot: VueSlot = { name, props, line: lineOf(t.start) };
          slotParts.slots.push(slot);
          const skey = uniqueKey(`${key}:slot:${name}`);
          slots.push({
            ...symbolBase(skey, "vue_slot", t.start, t.end, slot.line, t.end),
            display_name: name,
            namespace: "markup",
            visibility: "exported",
            block_kind: "template",
            block_index: bi,
            names: [name],
            doc: "",
            contract_surface: `slot ${name}(${props.join(", ")})`,
            parent_key: key,
            macro: null,
            composable: null,
            attrs: attrsRecord(t.attrs),
            partition: false,
          });
        } else if (isComponentTag(t.name)) {
          templateRefs.push({ tag: t.name, component: pascalCase(t.name.split(".")[0]!), line: lineOf(t.start), start: t.start, import: null });
        }
      }
      mergeParts(contractAll, slotParts);
      surface = [surface, ...surfaceLines(slotParts)].join("\n");
      part.contract_surface = surface;
    }
    parts.push(part);
    cursor = blockEnd;
  }

  // Text after the last block (or a file without blocks).
  if (cursor < source.length || parts.length === 0) {
    const last = parts[parts.length - 1];
    if (last) {
      last.end = source.length;
      last.text = source.slice(last.start, last.end);
    } else {
      const key = uniqueKey("trivia");
      parts.push({
        ...symbolBase(key, "vue_trivia", 0, source.length, 1, source.length),
        display_name: "trivia",
        namespace: "markup",
        visibility: "private",
        block_kind: null,
        block_index: null,
        names: [],
        doc: "",
        contract_surface: "",
        parent_key: null,
        macro: null,
        composable: null,
        attrs: null,
        partition: true,
      });
    }
  }

  // Resolve template tags to imports (`<my-child>` / `<MyChild>` -> `import MyChild`).
  const locals = new Map<string, VueImport>();
  for (const imp of imports) for (const s of imp.specifiers) if (!s.type_only) locals.set(s.local, imp);
  for (const r of templateRefs) {
    const head = r.tag.split(".")[0]!;
    const imp = locals.get(head) ?? locals.get(r.component) ?? null;
    if (imp) {
      const local = locals.has(head) ? head : r.component;
      r.import = { source: imp.source, local, symbol_key: imp.symbol_key };
    }
  }

  return {
    path: relPath,
    script_lang: scriptLang,
    blocks,
    parts,
    slots,
    contract: finishContract(contractAll),
    imports,
    templateRefs,
    diagnostics,
  };
}

/** Component contract of a `.vue` source (props, emits, models, slots, exposes). */
export function extractVueContract(source: string): VueComponentContract {
  return extractVue(source).contract;
}

/** Concatenate partition texts (inverse of {@link extractVue}). */
export function reconstructVue(ex: Pick<VueExtraction, "parts">): string {
  return ex.parts.map((p) => p.text).join("");
}

// ── Edits & merging ─────────────────────────────────────────────────────────────────────────────

/** Replace the exact text of partition symbols (by key) and return the new source. */
export function applyVueEdits(source: string, edits: Readonly<Record<string, string>>, relPath?: string): string {
  const ex = extractVue(source, relPath);
  for (const k of Object.keys(edits)) {
    if (!ex.parts.some((p) => p.key === k)) throw new Error(`no partition symbol with key ${k}`);
  }
  return ex.parts.map((p) => (p.key in edits ? edits[p.key]! : p.text)).join("");
}

export interface VueMergeResult {
  /** Merged source, or `null` when there are conflicts. */
  merged: string | null;
  /** Keys edited differently on both sides (or edited on one side and deleted on the other). */
  conflicts: string[];
}

/**
 * Symbol-level three-way merge of two edits of the same `.vue` base: edits to different symbols
 * (e.g. two functions of one `<script setup>`, or the template and a style) never conflict.
 */
export function mergeVueSources(base: string, ours: string, theirs: string): VueMergeResult {
  const toMap = (s: string): { order: string[]; text: Map<string, string> } => {
    const ex = extractVue(s);
    return { order: ex.parts.map((p) => p.key), text: new Map(ex.parts.map((p) => [p.key, p.text])) };
  };
  const b = toMap(base);
  const o = toMap(ours);
  const t = toMap(theirs);
  const conflicts: string[] = [];
  const result: { key: string; text: string }[] = o.order.map((k) => ({ key: k, text: o.text.get(k)! }));
  const indexOf = (k: string): number => result.findIndex((r) => r.key === k);
  for (const [i, k] of t.order.entries()) {
    const tt = t.text.get(k)!;
    const bt = b.text.get(k);
    const ot = o.text.get(k);
    if (bt === undefined) {
      if (ot === undefined) {
        // Added by theirs only: insert after the nearest preceding key already in the result.
        let at = 0;
        for (let j = i - 1; j >= 0; j--) {
          const idx = indexOf(t.order[j]!);
          if (idx >= 0) {
            at = idx + 1;
            break;
          }
        }
        result.splice(at, 0, { key: k, text: tt });
      } else if (ot !== tt) {
        conflicts.push(k);
      }
      continue;
    }
    if (ot === undefined) {
      if (tt !== bt) conflicts.push(k); // deleted by ours, edited by theirs
      continue;
    }
    if (tt === bt || tt === ot) continue;
    if (ot === bt) result[indexOf(k)]!.text = tt;
    else conflicts.push(k);
  }
  // Deleted by theirs: drop unless ours edited it.
  for (const k of b.order) {
    if (t.text.has(k)) continue;
    const ot = o.text.get(k);
    if (ot === undefined) continue;
    if (ot === b.text.get(k)) result.splice(indexOf(k), 1);
    else conflicts.push(k);
  }
  return conflicts.length > 0 ? { merged: null, conflicts: conflicts.sort() } : { merged: result.map((r) => r.text).join(""), conflicts: [] };
}

// ── References ──────────────────────────────────────────────────────────────────────────────────

const EDGE_PRIORITY: Record<string, number> = { Calls: 4, Instantiates: 3, References: 2, TypeRef: 1 };

function addEdge(map: Map<string, EdgeKind>, to: string, kind: EdgeKind): void {
  const prev = map.get(to);
  if (!prev || (EDGE_PRIORITY[kind] ?? 0) > (EDGE_PRIORITY[prev] ?? 0)) map.set(to, kind);
}

function sortEdges(map: Map<string, EdgeKind>): DependencyEdge[] {
  return [...map.entries()].map(([to, kind]) => ({ to, kind })).sort((a, b) => (a.to < b.to ? -1 : a.to > b.to ? 1 : a.kind < b.kind ? -1 : 1));
}

/** Identifier names a script body uses, with the edge kind of their strongest use. */
function scriptUses(body: string): { uses: Map<string, EdgeKind>; declared: Set<string> } {
  const sf = ts.createSourceFile("x.ts", body, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
  const uses = new Map<string, EdgeKind>();
  const declared = new Set<string>();
  for (const st of sf.statements) for (const n of classifyStatement(st, sf).names) declared.add(n);
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node)) {
      const p = node.parent;
      const isPropName =
        (ts.isPropertyAccessExpression(p) && p.name === node) ||
        (ts.isPropertyAssignment(p) && p.name === node) ||
        (ts.isPropertySignature(p) && p.name === node) ||
        (ts.isMethodDeclaration(p) && p.name === node) ||
        (ts.isQualifiedName(p) && p.right === node);
      if (!isPropName && !declared.has(node.text)) {
        let kind: EdgeKind = "References";
        if (ts.isCallExpression(p) && p.expression === node) kind = "Calls";
        else if (ts.isNewExpression(p) && p.expression === node) kind = "Instantiates";
        else if (ts.isTypeReferenceNode(p) || ts.isTypeQueryNode(p) || ts.isExpressionWithTypeArguments(p)) kind = "TypeRef";
        addEdge(uses, node.text, kind);
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return { uses, declared };
}

/** Identifier names a template body uses (expressions + component tags). */
function templateUses(body: string): Map<string, EdgeKind> {
  const uses = new Map<string, EdgeKind>();
  const scan = scanTemplate(body, 0, body.length);
  for (const e of scan.exprs) for (const id of identifiersOf(e.text)) addEdge(uses, id, e.handler ? "Calls" : "References");
  for (const t of scan.tags) {
    if (!isComponentTag(t.name)) continue;
    const head = t.name.split(".")[0]!;
    addEdge(uses, head, "Instantiates");
    addEdge(uses, pascalCase(head), "Instantiates");
  }
  return uses;
}

const CONTRACT_KINDS = new Set<string>(["vue_props", "vue_emits", "vue_model", "vue_slots", "vue_slot", "vue_expose"]);

/** Kinds that are part of the lossless partition (everything except `vue_slot` children). */
export function isVuePartitionKind(kind: string): boolean {
  return kind !== "vue_slot";
}

function resolveRelImport(fromRel: string, spec: string): string | null {
  if (!spec.startsWith("./") && !spec.startsWith("../")) return null;
  const joined = path.posix.normalize(path.posix.join(path.posix.dirname(fromRel), spec));
  return joined.startsWith("../") ? null : joined;
}

/** Candidate repo-relative files for a relative import (TS-style extension probing). */
function importCandidates(rel: string): string[] {
  if (/\.(vue|ts|tsx|js|jsx|mjs|cjs|mts|cts|json)$/i.test(rel)) return [rel];
  return [".ts", ".tsx", ".js", ".jsx", ".vue", "/index.ts", "/index.js"].map((e) => rel + e);
}

// ── SACE snapshot construction ──────────────────────────────────────────────────────────────────

function computeBodyHash(body: string): string {
  return sha256Hex(`body:vue\0${body}`);
}

function finishSymbol(sv: Omit<SymbolVersion, "body_hash" | "version_hash"> & { source_line?: number }): SymbolVersion {
  const body_hash = computeBodyHash(sv.body);
  const payload = `ver:${sv.symbol_id}\0${sv.alive}\0${body_hash}\0${sv.kind}\0${sv.display_name}\0${sv.namespace}\0${sv.container_id}\0${sv.parent_id ?? ""}\0${sv.visibility}\0${sv.doc}\0${sv.contract.contract_hash}\0${sv.order_rank}`;
  return { ...sv, body_hash, version_hash: sha256Hex(payload) } as SymbolVersion;
}

function finishContainer(c: Omit<Container, "container_hash">): Container {
  return {
    ...c,
    container_hash: sha256Hex(
      JSON.stringify([c.container_id, c.language, c.kind, c.path_meta, c.members, c.dep_order, c.external_imports ?? [], c.ordering_sensitive, c.order_ver]),
    ),
  };
}

/** Lookup of loaded `.vue` components for cross-component edges. */
interface ComponentIndex {
  /** repo-relative path -> contract symbol ids (fallback: template symbol id). */
  targets(rel: string): string[] | null;
}

/** Refs of one extracted symbol: intra-file names + cross-component template edges. */
function refsOf(
  info: VueSymbolInfo,
  ex: Pick<VueExtraction, "path" | "imports">,
  nameToId: Map<string, string>,
  components: ComponentIndex,
): DependencyEdge[] {
  const edges = new Map<string, EdgeKind>();
  const isScript = info.block_kind === "script" || info.block_kind === "script_setup";
  let uses = new Map<string, EdgeKind>();
  if (info.kind === "vue_template") uses = templateUses(info.text);
  else if (isScript && info.kind !== "vue_script_open" && info.kind !== "vue_script_close" && info.kind !== "import") uses = scriptUses(info.text).uses;
  const own = new Set(info.names);
  for (const [name, kind] of uses) {
    if (own.has(name)) continue;
    const to = nameToId.get(name);
    if (to && to !== info.symbol_id) addEdge(edges, to, kind === "Instantiates" ? "References" : kind);
  }
  // `<Child>` in the template -> Child.vue's contract symbols.
  const importsByLocal = new Map<string, VueImport>();
  for (const imp of ex.imports) for (const s of imp.specifiers) importsByLocal.set(s.local, imp);
  const componentImports: VueImport[] = [];
  if (info.kind === "vue_template") {
    for (const [name, kind] of uses) {
      const imp = kind === "Instantiates" ? importsByLocal.get(name) : undefined;
      if (imp && imp.is_component && !componentImports.includes(imp)) componentImports.push(imp);
    }
  }
  for (const imp of componentImports) {
    const rel = resolveRelImport(ex.path, imp.source);
    const targets = rel ? components.targets(rel) : null;
    if (targets && targets.length > 0) for (const t of targets) addEdge(edges, t, "Instantiates");
    else addEdge(edges, `vue:${rel ?? imp.source}`, "Unresolved");
  }
  return sortEdges(edges);
}

function nameIndex(parts: readonly VueSymbolInfo[]): Map<string, string> {
  const m = new Map<string, string>();
  for (const p of parts) for (const n of p.names) if (!m.has(n)) m.set(n, p.symbol_id);
  return m;
}

/** Declaration kinds that can carry a component's props shape (`interface Props`, `type Props`). */
const PROPS_TYPE_KINDS: ReadonlySet<string> = new Set(["interface", "type"]);

/**
 * Ids of a component's contract symbols, or its template when it declares no contract. The
 * in-file `interface` / `type` declarations a contract symbol names (`defineProps<Props>()` ->
 * `interface Props`, transitively through `extends`) are targets too: otherwise a parent template
 * sits two hops away from `Props` (parent -> `defineProps` -> `Props`), and adding a required prop
 * to `interface Props` would never re-check the parents that do not pass it.
 */
function contractTargetIds(
  symbols: readonly { symbol_id: string; kind: string }[],
  depsOf: (symbolId: string) => readonly string[],
): string[] {
  const ids = symbols.filter((s) => CONTRACT_KINDS.has(s.kind)).map((s) => s.symbol_id);
  if (ids.length === 0) {
    const tpl = symbols.find((s) => s.kind === "vue_template");
    return tpl ? [tpl.symbol_id] : [];
  }
  const kinds = new Map(symbols.map((s) => [s.symbol_id, s.kind]));
  const seen = new Set(ids);
  for (let i = 0; i < ids.length; i++) {
    for (const to of depsOf(ids[i] ?? "")) {
      if (seen.has(to) || !PROPS_TYPE_KINDS.has(kinds.get(to) ?? "")) continue;
      seen.add(to);
      ids.push(to);
    }
  }
  return ids.sort();
}

/** Build SACE symbols + container for one extraction. */
export function vueSnapshotEntries(
  ex: VueExtraction,
  components: { targets(rel: string): string[] | null } = { targets: () => null },
  depOrder: { container_id: string; side_effect_only: boolean }[] = [],
): { container: Container; symbols: SymbolVersion[] } {
  const ctrId = vueContainerId(ex.path);
  const names = nameIndex(ex.parts);
  const all = [...ex.parts, ...ex.slots];
  const byKey = new Map(all.map((p) => [p.key, p]));
  const symbols = all.map((info, rank) =>
    finishSymbol({
      symbol_id: info.symbol_id,
      alive: true,
      language: "vue",
      kind: info.kind,
      display_name: info.display_name,
      namespace: info.namespace,
      container_id: ctrId,
      parent_id: info.parent_key ? (byKey.get(info.parent_key)?.symbol_id ?? null) : null,
      visibility: info.visibility,
      body: info.text,
      doc: info.doc,
      contract: vueContract(info.contract_surface),
      refs: refsOf(info, ex, names, components),
      order_rank: rank,
      source_line: info.source_line,
      body_commit: "",
      meta_commit: "",
      last_commit: "",
      sym_ver: 0,
    }),
  );
  const container = finishContainer({
    container_id: ctrId,
    language: "vue",
    kind: "vue_component",
    path_meta: ex.path,
    members: all.map((p) => p.symbol_id),
    dep_order: depOrder,
    external_imports: [],
    ordering_sensitive: true,
    order_ver: 0,
  });
  return { container, symbols };
}

/** Import `.vue` files into a snapshot (see {@link SfcDialect.importFiles}). */
export function importVueFiles(repoRoot: string, relPaths: readonly string[]): Snapshot {
  const extractions = new Map<string, VueExtraction>();
  for (const rel of relPaths) {
    let src: string;
    try {
      src = fs.readFileSync(path.join(repoRoot, rel), "utf8");
    } catch {
      continue;
    }
    extractions.set(rel, extractVue(src, rel));
  }
  const components = {
    targets(rel: string): string[] | null {
      const ex = extractions.get(rel);
      if (!ex) return null;
      const names = nameIndex(ex.parts);
      const byId = new Map(ex.parts.map((p) => [p.symbol_id, p]));
      const depsOf = (id: string): string[] => {
        const info = byId.get(id);
        if (!info || (info.block_kind !== "script" && info.block_kind !== "script_setup")) return [];
        return [...scriptUses(info.text).uses.keys()].map((n) => names.get(n)).filter((to): to is string => to !== undefined);
      };
      return contractTargetIds([...ex.parts, ...ex.slots], depsOf);
    },
  };
  const snapshot: Snapshot = { snapshot_id: "", symbols: {}, containers: {} };
  for (const [rel, ex] of extractions) {
    const deps: { container_id: string; side_effect_only: boolean }[] = [];
    const seen = new Set<string>();
    for (const imp of ex.imports) {
      const r = resolveRelImport(rel, imp.source);
      if (!r) continue;
      const hit = importCandidates(r).find((c) => extractions.has(c) || fs.existsSync(path.join(repoRoot, c)));
      if (!hit) continue;
      const id = vueContainerId(hit);
      if (seen.has(id)) continue;
      seen.add(id);
      deps.push({ container_id: id, side_effect_only: imp.specifiers.length === 0 });
    }
    const { container, symbols } = vueSnapshotEntries(ex, components, deps);
    snapshot.containers[container.container_id] = container;
    for (const s of symbols) snapshot.symbols[s.symbol_id] = s;
  }
  return snapshot;
}

/** Live members of a container in projection order (members order, slots excluded). */
function partitionMembers(snapshot: Snapshot, ctr: Container): SymbolVersion[] {
  const out: SymbolVersion[] = [];
  for (const id of ctr.members) {
    const sv = snapshot.symbols[id];
    if (sv && sv.alive && isVuePartitionKind(sv.kind)) out.push(sv);
  }
  return out;
}

/**
 * Render a Vue container back to file text: partition bodies concatenated verbatim in `members`
 * order (slot children skipped). Byte-exact for an unedited import. Maps come from
 * `project.ts`'s `projectParts`, so `line_offset` is the 1-based line each body starts on, the
 * same convention as the wire `project_container` (and the built-in Rust adapters).
 */
export function projectVueContainer(snapshot: Snapshot, containerId: string): ProjectedContainer {
  const ctr = snapshot.containers[containerId];
  if (!ctr) throw new Error(`unknown container ${containerId}`);
  const proj = projectParts(partitionMembers(snapshot, ctr).map((sv) => ({ symbol_id: sv.symbol_id, text: sv.body })));
  return { files: { [ctr.path_meta]: proj.text }, maps: { [ctr.path_meta]: proj.maps } };
}

/** Component contract of a Vue container in `snapshot` (re-extracted from its projection). */
export function vueContainerContract(snapshot: Snapshot, containerId: string): VueComponentContract {
  const ctr = snapshot.containers[containerId];
  if (!ctr) throw new Error(`unknown container ${containerId}`);
  return extractVueContract(projectVueContainer(snapshot, containerId).files[ctr.path_meta] ?? "");
}

// ── parse_symbol / analyze_symbol ───────────────────────────────────────────────────────────────

function syntaxErrorOf(sf: ts.SourceFile): { line: number; message: string } | null {
  const diags = (sf as unknown as { parseDiagnostics?: ts.DiagnosticWithLocation[] }).parseDiagnostics ?? [];
  const d = diags[0];
  if (!d) return null;
  return { line: sf.getLineAndCharacterOfPosition(d.start).line + 1, message: ts.flattenDiagnosticMessageText(d.messageText, "\n") };
}

/** Classify one symbol body (`create_symbol`). */
export function parseVueSymbol(body: string): ParsedSymbol {
  const trimmed = body.replace(/^(?:\s|<!--[\s\S]*?-->)*/, "");
  const firstLine = body.length - trimmed.length;
  const lineOfBody = (pos: number): number => body.slice(0, pos).split("\n").length;
  if (/^<\/script\s*>/i.test(trimmed)) {
    return { ok: true, kind: "vue_script_close", namespace: "markup", display_name: "</script>", visibility: "private", contract: vueContract("</script>"), doc: "" };
  }
  if (trimmed.startsWith("<")) {
    const { blocks, diagnostics } = splitVue(body);
    const b = blocks[0];
    if (!b) return { ok: false, syntax_error: { line: lineOfBody(firstLine), message: "expected a Vue block (<template>, <script>, <style>)" } };
    if (blocks.length > 1) return { ok: false, syntax_error: { line: blocks[1]!.line, message: "one symbol body must hold exactly one Vue block" } };
    if (b.kind === "script" || b.kind === "script_setup") {
      if (b.closed && body.slice(b.content_start, b.content_end).trim() !== "") {
        return { ok: false, syntax_error: { line: b.content_line, message: "script content belongs in separate statement symbols" } };
      }
      const ex = extractVue(body);
      const open = ex.parts.find((p) => p.kind === "vue_script_open")!;
      return { ok: true, kind: "vue_script_open", namespace: "markup", display_name: b.open_tag, visibility: "private", contract: vueContract(open.contract_surface), doc: "" };
    }
    if (!b.closed) {
      const d = diagnostics[0];
      return { ok: false, syntax_error: { line: d?.line ?? b.line, message: d?.message ?? `unclosed <${b.tag}>` } };
    }
    const ex = extractVue(body);
    const part = ex.parts[0]!;
    return { ok: true, kind: part.kind, namespace: "markup", display_name: part.display_name, visibility: "private", contract: vueContract(part.contract_surface), doc: "" };
  }
  // A script statement.
  const sf = ts.createSourceFile("symbol.ts", body, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
  const err = syntaxErrorOf(sf);
  if (err) return { ok: false, syntax_error: err };
  if (sf.statements.length !== 1) {
    return {
      ok: false,
      syntax_error: { line: sf.statements[1] ? sf.getLineAndCharacterOfPosition(sf.statements[1].getStart(sf)).line + 1 : 1, message: "a script symbol must hold exactly one top-level statement" },
    };
  }
  const src = `<script setup lang="ts">\n${body}\n</script>\n`;
  const ex = extractVue(src);
  const part = ex.parts.find((p) => p.kind !== "vue_script_open" && p.kind !== "vue_script_close")!;
  return {
    ok: true,
    kind: part.kind,
    namespace: part.namespace,
    display_name: part.display_name,
    visibility: part.visibility,
    contract: vueContract(part.contract_surface),
    doc: part.doc,
  };
}

/**
 * Re-extract refs + contract (+ doc) of one symbol against `snapshot`: the container is projected,
 * re-extracted, and the part starting at the symbol's projected offset is analysed (so type-based
 * `defineProps<Props>()` still resolves sibling `interface Props`).
 */
export function analyzeVueSymbol(snapshot: Snapshot, symbolId: string): SymbolAnalysis {
  const sv = snapshot.symbols[symbolId];
  if (!sv) throw new Error(`unknown symbol ${symbolId}`);
  const ctr = snapshot.containers[sv.container_id];
  if (!ctr) throw new Error(`unknown container ${sv.container_id}`);
  const members = partitionMembers(snapshot, ctr);
  const source = members.map((m) => m.body).join("");
  const ex = extractVue(source, ctr.path_meta);

  // Map names to the STORED ids (bodies may have been created by the engine with its own ids).
  const nameToId = new Map<string, string>();
  for (const p of ex.parts) {
    let owner: SymbolVersion | undefined;
    let off = 0;
    for (const m of members) {
      if (p.start >= off && p.start < off + Math.max(1, m.body.length)) {
        owner = m;
        break;
      }
      off += m.body.length;
    }
    const id = owner?.symbol_id ?? p.symbol_id;
    for (const n of p.names) if (!nameToId.has(n)) nameToId.set(n, id);
  }

  const components = {
    targets(rel: string): string[] | null {
      const target = Object.values(snapshot.containers).find((c) => c.path_meta === rel && c.language === "vue");
      if (!target) return null;
      const members = target.members.map((id) => snapshot.symbols[id]).filter((s): s is SymbolVersion => !!s && s.alive);
      return contractTargetIds(members, (id) => snapshot.symbols[id]?.refs.map((e) => e.to) ?? []);
    },
  };

  if (sv.kind === "vue_slot") {
    const slot = ex.slots.find((s) => s.display_name === sv.display_name) ?? null;
    return { refs: [], contract: vueContract(slot?.contract_surface ?? `slot ${sv.display_name}()`), doc: "" };
  }
  let start = 0;
  for (const m of members) {
    if (m.symbol_id === symbolId) break;
    start += m.body.length;
  }
  const part = ex.parts.find((p) => p.start <= start && start < p.end) ?? ex.parts.find((p) => p.start === start) ?? ex.parts[ex.parts.length - 1];
  if (!part) return { refs: [], contract: vueContract(""), doc: "" };
  const self = { ...part, symbol_id: symbolId };
  const refs = refsOf(self, ex, nameToId, components).filter((e) => e.to !== symbolId);
  return { refs, contract: vueContract(part.contract_surface), doc: part.doc };
}

// ── Dialect object ──────────────────────────────────────────────────────────────────────────────

/** The Vue implementation of the SFC dialect contract (`protocol.ts`). */
export const vueDialect: SfcDialect = {
  id: "vue",
  splitBlocks(source: string): SfcBlock[] {
    try {
      return splitVueBlocks(source);
    } catch {
      return [];
    }
  },
  importFiles(repoRoot: string, relPaths: readonly string[], _ctx: SfcContext): Snapshot {
    return importVueFiles(repoRoot, relPaths);
  },
  parseSymbol(body: string, _ctx: SfcContext): ParsedSymbol {
    return parseVueSymbol(body);
  },
  analyzeSymbol(snapshot: Snapshot, symbolId: string, _ctx: SfcContext): SymbolAnalysis {
    return analyzeVueSymbol(snapshot, symbolId);
  },
};
