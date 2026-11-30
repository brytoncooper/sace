/**
 * Identifier-aware rename for single-file components (`.vue`, `.svelte`, `.astro`) — issue #13.
 *
 * Renames `oldName` -> `newName` across:
 *  - `<script>` / `<script setup>` / `<script context="module">` bodies and Astro `---` frontmatter
 *    (JS/TS token stream: comments, string literals, regexes and member names such as `o.foo`,
 *    `{ foo: 1 }`, `foo() {}`, class fields and interface members are left alone; object
 *    shorthand / destructuring `{ foo }` becomes `{ foo: bar }` so the property name survives);
 *  - template bindings: Vue `{{ foo }}`, `:prop="foo"`, `v-bind:`, `@evt` / `v-on:`, `v-if`,
 *    `v-for`, `v-model`, `#slot="{ foo }"`, dynamic args `:[foo]`, same-name shorthand `:foo`, and
 *    `v-bind(foo)` inside `<style>`; Svelte / Astro `{foo}`, `attr={foo}`, `{#if foo}`,
 *    `{#each foo as x}`, `{@html foo}`, shorthand attributes `{foo}` (-> `foo={bar}`), Svelte
 *    directives (`use:foo`, `transition:foo`, `bind:foo` -> `bind:foo={bar}`, ...), Svelte
 *    `$foo` store subscriptions, Astro JSX inside expressions, and PascalCase component tags;
 *  - nothing else: HTML comments, plain attribute strings (`class="foo"`), text, `<style>` rules,
 *    custom blocks and Astro client `<script>`s (a separate module scope) are untouched.
 *
 * Works on whole files and on single symbol bodies (a script statement, a `<template>` block, a
 * markup region, frontmatter ...), which is what the `rename_symbol_body` RPC sends.
 */
import {
  SourceIndex,
  attrOf,
  isIdentifierName,
  lexJs,
  markupBraceExpression,
  scanMarkup,
  splitSfc,
} from "./project.js";
import type { JsToken, SfcAttribute, SfcRegion, SfcTag } from "./project.js";
import type { RenameResult, SfcContext, SfcDialectId } from "./protocol.js";

export type RenameRegion = "script" | "template" | "style";

/** One applied replacement, located in the ORIGINAL text. */
export interface SfcRenameEdit {
  start: number;
  end: number;
  start_byte: number;
  end_byte: number;
  /** 1-based line of `start`. */
  line: number;
  old_text: string;
  new_text: string;
  region: RenameRegion;
}

export interface SfcRenameResult extends RenameResult {
  edits: SfcRenameEdit[];
}

export interface SfcRenameOptions {
  /** Also rename inside Astro client `<script>` blocks (separate module scope; default `false`). */
  includeAstroClientScripts?: boolean;
}

const CLASS_MEMBER_MODIFIERS: ReadonlySet<string> = new Set([
  "static", "readonly", "public", "private", "protected", "declare", "abstract", "override", "get", "set", "async", "accessor",
]);
const OBJECT_MEMBER_MODIFIERS: ReadonlySet<string> = new Set(["get", "set", "async"]);
const SVELTE_FN_DIRECTIVES: ReadonlySet<string> = new Set(["use", "transition", "in", "out", "animate"]);
const SVELTE_SHORTHAND_DIRECTIVES: ReadonlySet<string> = new Set(["bind", "class", "style", "let"]);

interface PendingEdit {
  start: number;
  end: number;
  text: string;
  region: RenameRegion;
}

function camelize(kebab: string): string {
  return kebab.replace(/-(\w)/g, (_m, ch: string) => ch.toUpperCase());
}

function isOperandEnd(tok: JsToken | undefined): boolean {
  if (!tok) return false;
  if (tok.type === "punct") return tok.value === ")" || tok.value === "]" || tok.value === "}";
  return tok.type !== "comment";
}

class Renamer {
  readonly edits: PendingEdit[] = [];
  private region: RenameRegion = "script";

  constructor(
    readonly src: string,
    readonly flavor: SfcDialectId,
    readonly oldName: string,
    readonly newName: string,
  ) {}

  private add(start: number, end: number, text: string): void {
    this.edits.push({ start, end, text, region: this.region });
  }

  withRegion(region: RenameRegion, fn: () => void): void {
    const saved = this.region;
    this.region = region;
    try {
      fn();
    } finally {
      this.region = saved;
    }
  }

  // ── JS / TS ──

  js(start: number, end: number, expression: boolean, jsx: boolean): void {
    if (end <= start) return;
    const toks: JsToken[] = [];
    lexJs(this.src, start, {
      end,
      expression,
      jsx,
      onToken: (t) => {
        if (t.type !== "comment") toks.push(t);
      },
      onJsx: (s) => {
        const saved = this.region;
        this.region = "template";
        try {
          return scanMarkup(this.src, s, end, { flavor: "astro", element: true, ...this.markupHandlers() });
        } finally {
          this.region = saved;
        }
      },
    });
    this.jsTokens(toks);
  }

  private jsTokens(toks: readonly JsToken[]): void {
    const { oldName, newName } = this;
    for (let k = 0; k < toks.length; k++) {
      const t = toks[k] as JsToken;
      if (t.type !== "ident") continue;
      let replacement: string;
      if (t.value === oldName) replacement = newName;
      else if (this.flavor === "svelte" && t.value === `$${oldName}`) replacement = `$${newName}`;
      else continue;
      const p = toks[k - 1];
      const n = toks[k + 1];
      // `obj.foo`, `obj?.foo`: a member, not our binding.
      if (p && p.type === "punct" && (p.value === "." || p.value === "?.")) continue;
      if (t.container === "object") {
        const pp = toks[k - 2];
        const memberStart = !p || (p.type === "punct" && (p.value === "{" || p.value === ","));
        const afterModifier =
          p !== undefined && p.type === "ident" && OBJECT_MEMBER_MODIFIERS.has(p.value) &&
          (!pp || (pp.type === "punct" && (pp.value === "{" || pp.value === ",")));
        if (afterModifier) continue; // `get foo()`
        if (memberStart) {
          if (n && n.type === "punct" && (n.value === ":" || n.value === "(" || n.value === "<")) continue; // key / method
          if (n && n.type === "punct" && n.value === "?" && toks[k + 2]?.value === ":") continue; // `foo?: T`
          if (!n || (n.type === "punct" && (n.value === "," || n.value === "}" || n.value === "="))) {
            // Shorthand property / destructuring: keep the property name, rename the binding.
            this.add(t.start, t.end, `${t.value}: ${replacement}`);
            continue;
          }
        }
      } else if (t.container === "class" || t.container === "enum") {
        const memberStart =
          !p ||
          (p.type === "punct" && (p.value === "{" || p.value === ";" || p.value === "}")) ||
          (p.type === "ident" && CLASS_MEMBER_MODIFIERS.has(p.value)) ||
          (t.newlineBefore && isOperandEnd(p));
        if (memberStart) {
          if (t.container === "enum") {
            if (!n || (n.type === "punct" && (n.value === "," || n.value === "}" || n.value === "="))) continue;
          } else if (!n || n.newlineBefore || (n.type === "punct" && ["(", ":", "=", ";", "?", "!", "<", "}", ","].includes(n.value))) {
            continue;
          }
        }
      }
      this.add(t.start, t.end, replacement);
    }
  }

  // ── Markup ──

  markupHandlers(): {
    onTag: (tag: SfcTag, raw: { contentStart: number; contentEnd: number } | null) => boolean;
    onExpression: (start: number, end: number) => void;
  } {
    return {
      onTag: (tag) => {
        this.tag(tag);
        return false;
      },
      onExpression: (start, end) => this.js(start, end, true, this.flavor === "astro"),
    };
  }

  markup(start: number, end: number): void {
    this.withRegion("template", () => {
      scanMarkup(this.src, start, end, { flavor: this.flavor, ...this.markupHandlers() });
    });
  }

  private tag(tag: SfcTag): void {
    const { oldName, newName } = this;
    // `<Child>` / `</Child>` / `<Child.Item>` reference an imported component binding.
    if (/^[A-Z]/.test(oldName) && (tag.name === oldName || tag.name.startsWith(`${oldName}.`))) {
      this.add(tag.nameStart, tag.nameStart + oldName.length, newName);
    }
    if (tag.closing) return;
    for (const a of tag.attrs) {
      if (this.flavor === "vue") this.vueAttr(a);
      else this.braceAttr(a);
    }
  }

  private vueAttr(a: SfcAttribute): void {
    const name = a.name;
    if (!/^(v-[\w-]+|[:@#.])/.test(name)) return; // plain attribute: a literal string
    const lb = name.indexOf("[");
    if (lb >= 0) {
      const rb = name.indexOf("]", lb);
      if (rb > lb) this.js(a.nameStart + lb + 1, a.nameStart + rb, true, false);
    }
    if (a.value !== null) {
      this.js(a.valueStart, a.valueEnd, true, false);
      return;
    }
    // Vue 3.4 same-name shorthand: `:foo` == `:foo="foo"`.
    const m = /^(?::|v-bind:)([\w-]+)$/.exec(name);
    if (m && camelize(m[1] ?? "") === this.oldName) this.add(a.nameEnd, a.nameEnd, `="${this.newName}"`);
  }

  private braceAttr(a: SfcAttribute): void {
    const { src, oldName, newName, flavor } = this;
    if (a.name === "" && a.quote === "{") {
      if (src.slice(a.valueStart, a.valueEnd).trim() === oldName) {
        // `{foo}` shorthand attribute == `foo={foo}`: keep the attribute name.
        this.add(a.start, a.end, `${oldName}={${newName}}`);
      } else this.js(a.valueStart, a.valueEnd, true, flavor === "astro");
      return;
    }
    const colon = a.name.indexOf(":");
    if (flavor === "svelte" && colon > 0) {
      const prefix = a.name.slice(0, colon);
      const pipe = a.name.indexOf("|", colon + 1);
      const argStart = a.nameStart + colon + 1;
      const argEnd = pipe < 0 ? a.nameEnd : a.nameStart + pipe;
      const arg = src.slice(argStart, argEnd);
      if (SVELTE_FN_DIRECTIVES.has(prefix) && (arg === oldName || arg.startsWith(`${oldName}.`))) {
        this.add(argStart, argStart + oldName.length, newName);
      } else if (a.value === null && SVELTE_SHORTHAND_DIRECTIVES.has(prefix) && arg === oldName) {
        this.add(a.nameEnd, a.nameEnd, `={${newName}}`);
      }
    }
    if (a.value === null) return;
    if (a.quote === "{") this.js(a.valueStart, a.valueEnd, true, flavor === "astro");
    else if (a.quote === "`") this.js(a.valueStart - 1, Math.min(a.valueEnd + 1, a.end), true, false);
    else if (flavor === "svelte") {
      // Svelte interpolates `{...}` inside quoted / unquoted attribute values.
      let k = a.valueStart;
      while (k < a.valueEnd) {
        const brace = src.indexOf("{", k);
        if (brace < 0 || brace >= a.valueEnd) break;
        const r = markupBraceExpression(src, brace, a.valueEnd, "svelte");
        this.js(r.exprStart, r.exprEnd, true, false);
        k = r.next;
      }
    }
  }

  // ── Style (Vue `v-bind()` in CSS) ──

  styleVBind(start: number, end: number): void {
    if (this.flavor !== "vue") return;
    const src = this.src;
    this.withRegion("style", () => {
      let i = start;
      while (i < end) {
        if (src.startsWith("/*", i)) {
          const close = src.indexOf("*/", i + 2);
          i = close < 0 || close + 2 > end ? end : close + 2;
          continue;
        }
        const c = src[i];
        if (c === '"' || c === "'") {
          const close = src.indexOf(c, i + 1);
          i = close < 0 || close >= end ? end : close + 1;
          continue;
        }
        if (src.startsWith("v-bind(", i)) {
          let k = i + 7;
          while (k < end && /\s/.test(src[k] ?? "")) k++;
          const q = src[k];
          if (q === '"' || q === "'") {
            const close = src.indexOf(q, k + 1);
            const e = close < 0 || close >= end ? end : close;
            this.js(k + 1, e, true, false);
            i = Math.min(e + 1, end);
          } else {
            const close = src.indexOf(")", k);
            const e = close < 0 || close >= end ? end : close;
            this.js(k, e, true, false);
            i = e;
          }
          continue;
        }
        i++;
      }
    });
  }

  // ── Regions ──

  region_(r: SfcRegion, opts: SfcRenameOptions): void {
    const jsxLang = r.lang === "tsx" || r.lang === "jsx";
    if (this.flavor !== "vue" && r.attrs.length > 0 && (r.kind === "script" || r.kind === "script_module" || r.kind === "style")) {
      // Astro `define:vars={{ foo }}` and friends live on the block's own tag.
      this.withRegion("template", () => {
        for (const a of r.attrs) this.braceAttr(a);
      });
    }
    switch (r.kind) {
      case "script":
      case "script_setup":
      case "script_module":
        if (this.flavor === "astro" && !opts.includeAstroClientScripts) return;
        this.withRegion("script", () => this.js(r.contentStart, r.contentEnd, false, jsxLang));
        return;
      case "frontmatter":
        this.withRegion("script", () => this.js(r.contentStart, r.contentEnd, false, false));
        return;
      case "template": {
        if (this.flavor === "vue") {
          const lang = attrOf(r.attrs, "lang")?.value;
          if (lang && lang.toLowerCase() !== "html") return; // pug & co: not HTML
        }
        this.markup(r.contentStart, r.contentEnd);
        return;
      }
      case "style":
        this.styleVBind(r.contentStart, r.contentEnd);
        return;
      default:
        return;
    }
  }

  apply(): SfcRenameResult {
    const sorted = [...this.edits].sort((a, b) => a.start - b.start || a.end - b.end);
    const index = new SourceIndex(this.src);
    const chunks: string[] = [];
    const edits: SfcRenameEdit[] = [];
    let at = 0;
    for (const e of sorted) {
      if (e.start < at) continue; // overlapping / duplicate edit: first wins
      chunks.push(this.src.slice(at, e.start), e.text);
      edits.push({
        start: e.start,
        end: e.end,
        start_byte: index.byteAt(e.start),
        end_byte: index.byteAt(e.end),
        line: index.lineAt(e.start),
        old_text: this.src.slice(e.start, e.end),
        new_text: e.text,
        region: e.region,
      });
      at = e.end;
    }
    chunks.push(this.src.slice(at));
    return { body: chunks.join(""), replacements: edits.length, edits };
  }
}

function checkNames(oldName: string, newName: string): void {
  if (!isIdentifierName(oldName)) throw new Error(`rename: old name \`${oldName}\` is not a valid identifier`);
  if (!isIdentifierName(newName)) throw new Error(`rename: new name \`${newName}\` is not a valid identifier`);
}

function unchanged(source: string): SfcRenameResult {
  return { body: source, replacements: 0, edits: [] };
}

/** Rename across a whole SFC file (or any top-level fragment of one). */
export function renameSfc(
  source: string, flavor: SfcDialectId, oldName: string, newName: string, options: SfcRenameOptions = {},
): SfcRenameResult {
  checkNames(oldName, newName);
  if (oldName === newName) return unchanged(source);
  const r = new Renamer(source, flavor, oldName, newName);
  for (const region of splitSfc(source, flavor).regions) r.region_(region, options);
  return r.apply();
}

/** Rename inside plain JS/TS (one script statement or a whole script body). */
export function renameScript(source: string, oldName: string, newName: string, flavor: SfcDialectId = "astro", jsx = false): SfcRenameResult {
  checkNames(oldName, newName);
  if (oldName === newName) return unchanged(source);
  const r = new Renamer(source, flavor, oldName, newName);
  r.js(0, source.length, false, jsx);
  return r.apply();
}

/** Rename inside a bare markup fragment (a Vue template body, a Svelte/Astro markup region). */
export function renameMarkup(source: string, flavor: SfcDialectId, oldName: string, newName: string): SfcRenameResult {
  checkNames(oldName, newName);
  if (oldName === newName) return unchanged(source);
  const r = new Renamer(source, flavor, oldName, newName);
  r.markup(0, source.length);
  return r.apply();
}

/** Best-effort dialect sniffing for a body with no `language` hint. */
export function sniffDialect(body: string): SfcDialectId {
  const t = body.replace(/^﻿/, "").trimStart();
  if (t.startsWith("---")) return "astro";
  if (/\{[#:@/][a-z]/.test(body) || /<svelte:/.test(body)) return "svelte";
  if (/\{\{|\sv-(?:if|else|for|bind|on|model|slot|show|html|text)\b|\s[:@#][\w-]+=|<script\s+setup\b/.test(body)) return "vue";
  return "astro";
}

/** Does this body start (after trivia) with markup / a block rather than a script statement? */
export function looksLikeMarkup(body: string, dialect: SfcDialectId): boolean {
  const t = body.replace(/^﻿/, "").trimStart();
  if (/^<[A-Za-z!/]/.test(t)) return true;
  if (dialect === "svelte" && /^\{[#:@/]/.test(t)) return true;
  if (dialect === "astro" && /^---\s*(\n|$)/.test(t)) return true;
  return /(^|\n)[ \t]*<\/?[A-Za-z][\w:.-]*(?=[\s>/])/.test(body);
}

/** Vue: a fragment whose first tag is a top-level SFC block (vs. a bare template body). */
function startsWithVueBlock(body: string): boolean {
  const m = /^(?:\s|<!--[\s\S]*?-->)*<([A-Za-z][\w-]*)/.exec(body.replace(/^﻿/, ""));
  const tag = m?.[1]?.toLowerCase();
  return tag === "template" || tag === "script" || tag === "style";
}

/** Rename inside one symbol body of any shape (statement, block, markup region, whole file). */
export function renameFragment(body: string, dialect: SfcDialectId | null, oldName: string, newName: string): SfcRenameResult {
  const flavor = dialect ?? sniffDialect(body);
  if (!looksLikeMarkup(body, flavor)) return renameScript(body, oldName, newName, flavor);
  if (flavor === "astro") {
    // An Astro `frontmatter_open` symbol is the opening fence plus the first statement(s), with no
    // closing fence: everything after the fence line is frontmatter script.
    const fence = /^﻿?\s*---[ \t]*\r?\n/.exec(body);
    if (fence && !splitSfc(body, "astro").regions.some((r) => r.kind === "frontmatter")) {
      checkNames(oldName, newName);
      if (oldName === newName) return unchanged(body);
      const r = new Renamer(body, flavor, oldName, newName);
      r.js(fence[0].length, body.length, false, false);
      return r.apply();
    }
  }
  if (flavor === "vue" && !startsWithVueBlock(body)) return renameMarkup(body, flavor, oldName, newName);
  return renameSfc(body, flavor, oldName, newName);
}

/** `rename_symbol_body` (`RenameSymbolBodyFn` in `protocol.ts`). */
export function renameSymbolBody(
  body: string,
  oldName: string,
  newName: string,
  _isDefinition: boolean,
  dialect: SfcDialectId | null,
  _ctx?: SfcContext,
): RenameResult {
  const r = renameFragment(body, dialect, oldName, newName);
  return { body: r.body, replacements: r.replacements };
}
