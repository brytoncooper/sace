/**
 * Astro component (`.astro`) extractor and `SfcDialect` for the SACE SFC adapter (issue #13).
 *
 * Responsibilities:
 *  1. **Lossless partition** (`partitionAstro`): split a `.astro` file into an ordered list of
 *     symbols whose `text` fields concatenate back to the original source byte-for-byte (UTF-16
 *     code-unit exact). Every symbol carries an exact 1-based `source_line` (line of its first
 *     significant token, after leading blank lines, comments and JSDoc).
 *     - Frontmatter `--- ... ---` is decomposed with the TypeScript parser: the opening fence plus
 *       the leading run of `import` declarations form one header symbol (`frontmatter:open`), then
 *       every top-level statement is its own symbol (`interface Props`, helper functions, consts,
 *       `const { ... } = Astro.props`, plain statements; overload signatures stay with their
 *       implementation), and the closing fence (with any trailing trivia) is `frontmatter:close`.
 *     - The markup after the fence is split into contiguous template regions and one symbol per
 *       `<style>` / `<script>` element, whose attributes (`is:global`, `lang="scss"`, `is:inline`,
 *       `define:vars={...}`, ...) are preserved.
 *  2. **Contracts** (`extractAstroContracts`): `interface Props` / `type Props`, `Astro.props`
 *     destructuring (defaults, aliases, rest) and member accesses, `<slot>` / `<slot name>`
 *     definitions, `Astro.slots.has/render` checks, `slot="..."` fills, frontmatter exports and
 *     imports, client-script imports, and cross-component usages (`<Card/>`, `<UI.Button/>`,
 *     `client:*` directives) resolved against frontmatter imports.
 *  3. **Dialect** (`astroDialect`): the `SfcDialect` contract of `./protocol.ts` on top of 1-2.
 *
 * Everything above `astroDialect` is pure and deterministic (no filesystem access, no state).
 */
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import ts from "typescript";
import type {
  Container,
  Contract,
  DependencyEdge,
  DepOrderEntry,
  EdgeKind,
  ParsedSymbol,
  SfcBlock,
  SfcContext,
  SfcDialect,
  Snapshot,
  SymbolAnalysis,
  SymbolVersion,
} from "./protocol.js";

// ---------------------------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------------------------

export const ASTRO_LANGUAGE = "astro";

/** Which region of the component a symbol belongs to. */
export type AstroSection = "frontmatter" | "template" | "style" | "script";

export type AstroSymbolKind =
  /** Opening `---` fence plus the leading run of `import` declarations. */
  | "frontmatter_open"
  /** Trailing frontmatter trivia plus the closing `---` fence. */
  | "frontmatter_close"
  /** An `import` that follows non-import code (later in the frontmatter). */
  | "import"
  /** `interface Props` / `type Props`. */
  | "props"
  /** `const { ... } = Astro.props` (or `const props = Astro.props`). */
  | "props_binding"
  | "function"
  | "variable"
  | "class"
  | "interface"
  | "type"
  | "enum"
  | "namespace"
  /** `export { ... }` / `export * from` / `export default <expr>`. */
  | "export"
  /** Any other top-level statement (`if (...) return Astro.redirect(...)`, calls, ...). */
  | "statement"
  | "template"
  | "style"
  | "script";

export interface AstroSymbol {
  /** File-local stable key (`frontmatter:open`, `value:formatTitle`, `type:Props`, `template`, `style#2`). */
  key: string;
  section: AstroSection;
  kind: AstroSymbolKind;
  display_name: string;
  /** Names this symbol declares (import locals for the header, binding names for consts). */
  names: string[];
  namespace: "value" | "type" | "both" | "markup";
  exported: boolean;
  /** UTF-16 offsets of `text` in the file. */
  start: number;
  end: number;
  text: string;
  /** Exact 1-based line of the first significant token. */
  source_line: number;
  /** 1-based line of `start` (may precede `source_line` because of leading trivia). */
  start_line: number;
  /** 1-based line of the last character of `text`. */
  end_line: number;
  /** `<style>` / `<script>` tag name, else `null`. */
  tag: string | null;
  lang: string | null;
  attrs: Record<string, string | true>;
  /** Inner content range (element content for `<style>` / `<script>`, else the whole symbol). */
  content_start: number;
  content_end: number;
  content_line: number;
}

export interface AstroDiagnostic {
  line: number;
  message: string;
  /** Key of the symbol the diagnostic belongs to, when known. */
  symbol: string | null;
}

export interface AstroPartition {
  symbols: AstroSymbol[];
  diagnostics: AstroDiagnostic[];
}

export type AstroImportKind = "astro" | "framework" | "style" | "script" | "asset" | "module";

export interface AstroImportBinding {
  /** Imported name; `"default"` for default imports, `"*"` for namespace imports. */
  imported: string;
  local: string;
  type_only: boolean;
}

export interface AstroImport {
  source: string;
  kind: AstroImportKind;
  /** All bindings, default and namespace included. */
  bindings: AstroImportBinding[];
  type_only: boolean;
  side_effect: boolean;
  source_line: number;
  /** Key of the symbol holding the import. */
  symbol: string;
  scope: "frontmatter" | "client";
}

export interface AstroPropField {
  name: string;
  /** Whitespace-normalized type text (`unknown` when absent or inferred). */
  type: string;
  optional: boolean;
  readonly: boolean;
  source_line: number;
}

export interface AstroPropsContract {
  /** Where the prop shape comes from: a declared `Props`, `Astro.props` usage only, or nothing. */
  source: "interface" | "type" | "inferred" | "none";
  exported: boolean;
  /** `extends` clauses of `interface Props`, or non-literal members of a `type Props = A & {...}`. */
  extends: string[];
  fields: AstroPropField[];
  symbol: string | null;
  source_line: number | null;
}

export interface AstroPropsBinding {
  /** Prop name read from `Astro.props`. */
  key: string;
  /** Local binding name (differs from `key` for `{ key: local }`). */
  local: string;
  /** Default initializer text, or `null`. */
  default: string | null;
  source_line: number;
}

export interface AstroPropsUsage {
  bindings: AstroPropsBinding[];
  /** `...rest` binding name, or the name of `const props = Astro.props`. */
  rest: string | null;
  /** Members read as `Astro.props.x` / `Astro.props["x"]` (sorted, unique). */
  accesses: string[];
  symbol: string | null;
  source_line: number | null;
}

export interface AstroSlot {
  /** `"default"` for an unnamed `<slot />`; the raw `{expr}` text for dynamic names. */
  name: string;
  dynamic: boolean;
  has_fallback: boolean;
  source_line: number;
  symbol: string;
}

export interface AstroSlotCheck {
  name: string;
  method: "has" | "render";
  source_line: number;
  symbol: string;
}

export interface AstroSlotFill {
  name: string;
  tag: string;
  source_line: number;
  symbol: string;
}

export interface AstroComponentUsage {
  /** Tag as written (`Card`, `UI.Button`). */
  tag: string;
  /** Root identifier (`UI` for `UI.Button`). */
  local: string;
  /** Import specifier the root resolves to, else `null`. */
  source: string | null;
  import_kind: AstroImportKind | null;
  /** Imported name of the root binding (`default`, `*`, or a named export), else `null`. */
  imported: string | null;
  /** Built-in (`Fragment`, `Astro.self`) or locally declared (frontmatter) components. */
  builtin: boolean;
  local_decl: boolean;
  resolved: boolean;
  /** `client:*` / `server:*` directives (`client:load`, `client:media`, ...). */
  directives: string[];
  self_closing: boolean;
  source_line: number;
  symbol: string;
}

export interface AstroExport {
  name: string;
  kind: AstroSymbolKind;
  source_line: number;
  symbol: string;
}

export interface AstroContracts {
  props: AstroPropsContract;
  astro_props: AstroPropsUsage;
  slots: AstroSlot[];
  slot_checks: AstroSlotCheck[];
  slot_fills: AstroSlotFill[];
  imports: AstroImport[];
  client_imports: AstroImport[];
  components: AstroComponentUsage[];
  exports: AstroExport[];
  /** Canonical component contract text (props, slots, exports), stable under reordering. */
  surface: string;
}

export interface AstroExtraction extends AstroPartition {
  contracts: AstroContracts;
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

function sha256Hex(input: string): string {
  return createHash("sha256").update(input, "utf8").digest("hex");
}

class Lines {
  private readonly starts: number[] = [0];
  constructor(text: string) {
    for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) this.starts.push(i + 1);
  }
  lineAt(offset: number): number {
    let lo = 0;
    let hi = this.starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((this.starts[mid] ?? 0) <= offset) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }
}

/** Index of the `\n` ending the line containing `from`, or `to`. */
function lineEnd(src: string, from: number, to: number = src.length): number {
  const n = src.indexOf("\n", from);
  return n < 0 || n > to ? to : n;
}

function lineStart(src: string, at: number): number {
  return src.lastIndexOf("\n", at - 1) + 1;
}

function isBlank(text: string): boolean {
  return text.trim() === "";
}

/** First non-whitespace offset in `[from, to)`, else `from`. */
function firstNonWs(src: string, from: number, to: number): number {
  for (let i = from; i < to; i++) if (!/\s|﻿/.test(src[i] ?? "")) return i;
  return from;
}

function norm(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** Replace `/* ... *\/` and `// ...` comments of TS text with nothing (string-aware via scanner). */
function stripComments(text: string): string {
  const scanner = ts.createScanner(ts.ScriptTarget.Latest, false, ts.LanguageVariant.Standard, text);
  let out = "";
  let pos = 0;
  for (;;) {
    const kind = scanner.scan();
    if (kind === ts.SyntaxKind.EndOfFileToken) break;
    if (kind === ts.SyntaxKind.SingleLineCommentTrivia || kind === ts.SyntaxKind.MultiLineCommentTrivia) {
      out += `${text.slice(pos, scanner.getTokenStart())} `;
      pos = scanner.getTokenEnd();
    }
  }
  return out + text.slice(pos);
}

function importKindOf(source: string): AstroImportKind {
  const lower = source.toLowerCase().replace(/[?#].*$/, "");
  if (lower.endsWith(".astro")) return "astro";
  if (/\.(vue|svelte|jsx|tsx)$/.test(lower)) return "framework";
  if (/\.(css|scss|sass|less|styl|stylus|pcss|postcss)$/.test(lower)) return "style";
  if (/\.(ts|mts|cts|js|mjs|cjs)$/.test(lower)) return "script";
  if (/\.[a-z0-9]+$/.test(lower) && (lower.startsWith(".") || lower.startsWith("/") || lower.startsWith("~") || lower.startsWith("@/"))) {
    return "asset";
  }
  return "module";
}

// ---------------------------------------------------------------------------------------------
// Frontmatter fence detection
// ---------------------------------------------------------------------------------------------

interface Fence {
  /** Offset of the opening `---`. */
  open: number;
  /** After the opening fence line (its newline included). */
  contentStart: number;
  /** Offset of the closing `---` (start of its line), or EOF when unterminated. */
  close: number;
  /** After the closing fence line (its newline included when the rest of the line is blank). */
  closeEnd: number;
  terminated: boolean;
}

function findFence(src: string): Fence | null {
  const open = firstNonWs(src, 0, src.length);
  if (!src.startsWith("---", open)) return null;
  const le = lineEnd(src, open + 3);
  if (!isBlank(src.slice(open + 3, le))) return null;
  const contentStart = le < src.length ? le + 1 : le;
  let p = contentStart;
  while (p <= src.length) {
    if (src.startsWith("---", p)) {
      const q = p + 3;
      const qe = lineEnd(src, q);
      const closeEnd = isBlank(src.slice(q, qe)) ? (qe < src.length ? qe + 1 : qe) : q;
      return { open, contentStart, close: p, closeEnd, terminated: true };
    }
    const n = src.indexOf("\n", p);
    if (n < 0) break;
    p = n + 1;
  }
  return { open, contentStart, close: src.length, closeEnd: src.length, terminated: false };
}

// ---------------------------------------------------------------------------------------------
// TypeScript statement classification
// ---------------------------------------------------------------------------------------------

interface StmtInfo {
  kind: AstroSymbolKind;
  names: string[];
  exported: boolean;
  keyPrefix: "value" | "type" | "both" | "import" | "export" | "stmt";
  importSource: string | null;
}

function hasExport(node: ts.Node): boolean {
  if (!ts.canHaveModifiers(node)) return false;
  return (ts.getModifiers(node) ?? []).some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
}

function bindingNames(name: ts.BindingName, out: string[] = []): string[] {
  if (ts.isIdentifier(name)) out.push(name.text);
  else {
    for (const el of name.elements) {
      if (ts.isBindingElement(el)) bindingNames(el.name, out);
    }
  }
  return out;
}

function unwrapExpr(e: ts.Expression): ts.Expression {
  let cur = e;
  for (;;) {
    if (ts.isAsExpression(cur) || ts.isSatisfiesExpression(cur) || ts.isParenthesizedExpression(cur) || ts.isNonNullExpression(cur)) {
      cur = cur.expression;
    } else if (ts.isTypeAssertionExpression(cur)) {
      cur = cur.expression;
    } else return cur;
  }
}

function isAstroMember(e: ts.Expression, member: string): boolean {
  const u = unwrapExpr(e);
  return ts.isPropertyAccessExpression(u) && ts.isIdentifier(u.expression) && u.expression.text === "Astro" && u.name.text === member;
}

function isFunctionInit(e: ts.Expression | undefined): boolean {
  if (!e) return false;
  const u = unwrapExpr(e);
  return ts.isArrowFunction(u) || ts.isFunctionExpression(u);
}

function classifyStatement(node: ts.Statement): StmtInfo {
  const exported = hasExport(node);
  const base = { exported, importSource: null };
  if (ts.isImportDeclaration(node)) {
    const names: string[] = [];
    const clause = node.importClause;
    if (clause?.name) names.push(clause.name.text);
    const nb = clause?.namedBindings;
    if (nb && ts.isNamespaceImport(nb)) names.push(nb.name.text);
    if (nb && ts.isNamedImports(nb)) for (const el of nb.elements) names.push(el.name.text);
    const src = ts.isStringLiteralLike(node.moduleSpecifier) ? node.moduleSpecifier.text : node.moduleSpecifier.getText();
    return { kind: "import", names, keyPrefix: "import", exported: false, importSource: src };
  }
  if (ts.isImportEqualsDeclaration(node)) {
    return { kind: "import", names: [node.name.text], keyPrefix: "import", exported, importSource: node.moduleReference.getText() };
  }
  if (ts.isExportDeclaration(node)) {
    const names: string[] = [];
    if (node.exportClause && ts.isNamedExports(node.exportClause)) for (const el of node.exportClause.elements) names.push(el.name.text);
    return { ...base, kind: "export", names, keyPrefix: "export", exported: true };
  }
  if (ts.isExportAssignment(node)) return { ...base, kind: "export", names: ["default"], keyPrefix: "export", exported: true };
  if (ts.isFunctionDeclaration(node)) return { ...base, kind: "function", names: [node.name?.text ?? "default"], keyPrefix: "value" };
  if (ts.isClassDeclaration(node)) return { ...base, kind: "class", names: [node.name?.text ?? "default"], keyPrefix: "both" };
  if (ts.isInterfaceDeclaration(node)) {
    return { ...base, kind: node.name.text === "Props" ? "props" : "interface", names: [node.name.text], keyPrefix: "type" };
  }
  if (ts.isTypeAliasDeclaration(node)) {
    return { ...base, kind: node.name.text === "Props" ? "props" : "type", names: [node.name.text], keyPrefix: "type" };
  }
  if (ts.isEnumDeclaration(node)) return { ...base, kind: "enum", names: [node.name.text], keyPrefix: "both" };
  if (ts.isModuleDeclaration(node)) return { ...base, kind: "namespace", names: [node.name.getText()], keyPrefix: "both" };
  if (ts.isVariableStatement(node)) {
    const decls = node.declarationList.declarations;
    const names: string[] = [];
    for (const d of decls) bindingNames(d.name, names);
    const only = decls.length === 1 ? decls[0] : undefined;
    let kind: AstroSymbolKind = "variable";
    if (only?.initializer && isAstroMember(only.initializer, "props")) kind = "props_binding";
    else if (only && isFunctionInit(only.initializer)) kind = "function";
    return { ...base, kind, names, keyPrefix: "value" };
  }
  return { ...base, kind: "statement", names: [], keyPrefix: "stmt" };
}

/** Group top-level statements, keeping overload signatures with the implementation. */
function groupStatements(statements: readonly ts.Statement[]): ts.Statement[][] {
  const groups: ts.Statement[][] = [];
  for (let i = 0; i < statements.length; i++) {
    const s = statements[i];
    if (!s) continue;
    const prevGroup = groups[groups.length - 1];
    const prev = prevGroup?.[prevGroup.length - 1];
    if (
      prevGroup &&
      prev &&
      ts.isFunctionDeclaration(prev) &&
      !prev.body &&
      ts.isFunctionDeclaration(s) &&
      prev.name &&
      s.name?.text === prev.name.text
    ) {
      prevGroup.push(s);
    } else {
      groups.push([s]);
    }
  }
  return groups;
}

/**
 * Where a statement ending at `end` hands over to the next one: past same-line trailing comments
 * and the line break, when only those follow on the line; else `end` itself.
 */
function trailingBoundary(src: string, end: number, limit: number): number {
  let j = end;
  for (;;) {
    while (j < limit && (src[j] === " " || src[j] === "\t")) j++;
    if (src.startsWith("//", j)) {
      j = lineEnd(src, j, limit);
      break;
    }
    if (src.startsWith("/*", j)) {
      const c = src.indexOf("*/", j + 2);
      if (c < 0 || c + 2 > limit || src.slice(j, c).includes("\n")) break;
      j = c + 2;
      continue;
    }
    break;
  }
  if (src[j] === "\r" && src[j + 1] === "\n" && j + 2 <= limit) return j + 2;
  if (src[j] === "\n" && j + 1 <= limit) return j + 1;
  if (j >= limit) return limit;
  return end;
}

const IGNORED_TS_ERRORS = new Set([
  1108, // A 'return' statement can only be used within a function body (Astro allows it).
  1375, // 'await' expressions are only allowed at the top level of a file when that file is a module.
  1378, // Top-level 'await' expressions are only allowed when the 'module' option is set ...
]);

function parseDiagnosticsOf(sf: ts.SourceFile): ts.DiagnosticWithLocation[] {
  const diags = (sf as unknown as { parseDiagnostics?: ts.DiagnosticWithLocation[] }).parseDiagnostics ?? [];
  return diags.filter((d) => !IGNORED_TS_ERRORS.has(d.code));
}

function createTs(text: string, tsx = false): ts.SourceFile {
  return ts.createSourceFile(
    tsx ? "astro.tsx" : "astro.ts",
    text,
    ts.ScriptTarget.Latest,
    true,
    tsx ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  );
}

// ---------------------------------------------------------------------------------------------
// Markup scanning (tags, attributes, `{expressions}`)
// ---------------------------------------------------------------------------------------------

interface Ident {
  name: string;
  pos: number;
  edge: EdgeKind;
}

interface ExprScan {
  end: number;
  idents: Ident[];
}

function regexAllowedAfter(kind: ts.SyntaxKind | null): boolean {
  if (kind === null) return true;
  switch (kind) {
    case ts.SyntaxKind.Identifier:
    case ts.SyntaxKind.CloseParenToken:
    case ts.SyntaxKind.CloseBracketToken:
    case ts.SyntaxKind.CloseBraceToken:
    case ts.SyntaxKind.StringLiteral:
    case ts.SyntaxKind.NumericLiteral:
    case ts.SyntaxKind.NoSubstitutionTemplateLiteral:
    case ts.SyntaxKind.TemplateTail:
    case ts.SyntaxKind.RegularExpressionLiteral:
    case ts.SyntaxKind.ThisKeyword:
    case ts.SyntaxKind.TrueKeyword:
    case ts.SyntaxKind.FalseKeyword:
    case ts.SyntaxKind.NullKeyword:
    case ts.SyntaxKind.PlusPlusToken:
    case ts.SyntaxKind.MinusMinusToken:
      return false;
    default:
      return true;
  }
}

/** Scan a balanced `{ ... }` JS expression starting at `start` (which must be `{`). */
function scanExpression(src: string, start: number, to: number): ExprScan {
  const scanner = ts.createScanner(ts.ScriptTarget.Latest, true, ts.LanguageVariant.Standard, src, undefined, start, to - start);
  const stack: ("b" | "t")[] = [];
  const idents: Ident[] = [];
  let prev: ts.SyntaxKind | null = null;
  let lastIdent: Ident | null = null;
  for (;;) {
    let kind = scanner.scan();
    if (kind === ts.SyntaxKind.EndOfFileToken) return { end: to, idents };
    if (lastIdent && kind === ts.SyntaxKind.OpenParenToken) lastIdent.edge = "Calls";
    lastIdent = null;
    if (kind === ts.SyntaxKind.OpenBraceToken) stack.push("b");
    else if (kind === ts.SyntaxKind.TemplateHead) stack.push("t");
    else if (kind === ts.SyntaxKind.CloseBraceToken) {
      if (stack[stack.length - 1] === "t") {
        kind = scanner.reScanTemplateToken(false);
        if (kind === ts.SyntaxKind.TemplateTail) stack.pop();
      } else {
        stack.pop();
        if (stack.length === 0) return { end: scanner.getTokenEnd(), idents };
      }
    } else if ((kind === ts.SyntaxKind.SlashToken || kind === ts.SyntaxKind.SlashEqualsToken) && regexAllowedAfter(prev)) {
      kind = scanner.reScanSlashToken();
    } else if (kind === ts.SyntaxKind.Identifier) {
      const afterDot = prev === ts.SyntaxKind.DotToken || prev === ts.SyntaxKind.QuestionDotToken;
      if (!afterDot) {
        const id: Ident = { name: scanner.getTokenValue(), pos: scanner.getTokenStart(), edge: "References" };
        idents.push(id);
        lastIdent = id;
      }
    }
    if (stack.length === 0) return { end: scanner.getTokenEnd(), idents };
    prev = kind;
  }
}

interface Tag {
  name: string;
  start: number;
  nameEnd: number;
  end: number;
  selfClosing: boolean;
  terminated: boolean;
  attrs: Record<string, string | true>;
}

/** Read an opening tag at `start` (`<name ...>`), honoring quoted and `{expression}` values. */
function readTag(src: string, start: number, to: number): Tag {
  let j = start + 1;
  while (j < to && /[\w.:\-$@]/.test(src[j] ?? "")) j++;
  const name = src.slice(start + 1, j);
  const nameEnd = j;
  const attrs: Record<string, string | true> = {};
  const done = (end: number, selfClosing: boolean, terminated = true): Tag => ({
    name,
    start,
    nameEnd,
    end,
    selfClosing,
    terminated,
    attrs,
  });
  for (;;) {
    while (j < to && /\s/.test(src[j] ?? "")) j++;
    if (j >= to) return done(to, false, false);
    const c = src[j];
    if (c === ">") return done(j + 1, false);
    if (c === "/" && src[j + 1] === ">") return done(j + 2, true);
    if (c === "{") {
      const e = scanExpression(src, j, to).end;
      attrs[src.slice(j, e)] = true;
      j = e;
      continue;
    }
    const an = j;
    while (j < to && !/[\s=>]/.test(src[j] ?? "") && !(src[j] === "/" && src[j + 1] === ">")) j++;
    if (j === an) {
      j++;
      continue;
    }
    const attrName = src.slice(an, j);
    let k = j;
    while (k < to && /\s/.test(src[k] ?? "")) k++;
    if (src[k] !== "=") {
      attrs[attrName] = true;
      continue;
    }
    k++;
    while (k < to && /\s/.test(src[k] ?? "")) k++;
    const q = src[k];
    if (q === '"' || q === "'" || q === "`") {
      const e = src.indexOf(q, k + 1);
      const ve = e < 0 || e >= to ? to : e;
      attrs[attrName] = src.slice(k + 1, ve);
      j = Math.min(to, ve + 1);
    } else if (q === "{") {
      const e = scanExpression(src, k, to).end;
      attrs[attrName] = src.slice(k, e);
      j = e;
    } else {
      let e = k;
      while (e < to && !/[\s>]/.test(src[e] ?? "") && !(src[e] === "/" && src[e + 1] === ">")) e++;
      attrs[attrName] = src.slice(k, e);
      j = e;
    }
  }
}

interface RawBlock {
  tag: "style" | "script";
  start: number;
  contentStart: number;
  contentEnd: number;
  end: number;
  attrs: Record<string, string | true>;
  terminated: boolean;
}

/** `<style>` / `<script>` elements of the markup in `[from, to)`, skipping HTML comments. */
function findRawBlocks(src: string, from: number, to: number): RawBlock[] {
  const out: RawBlock[] = [];
  const re = /<!--|<(style|script)(?=[\s/>])/gi;
  re.lastIndex = from;
  for (;;) {
    const m = re.exec(src);
    if (!m || m.index >= to) break;
    if (m[0] === "<!--") {
      const c = src.indexOf("-->", m.index + 4);
      re.lastIndex = c < 0 ? to : c + 3;
      continue;
    }
    const tagName = (m[1] ?? "").toLowerCase() === "style" ? "style" : "script";
    const tag = readTag(src, m.index, to);
    if (!tag.terminated) {
      out.push({ tag: tagName, start: m.index, contentStart: to, contentEnd: to, end: to, attrs: tag.attrs, terminated: false });
      break;
    }
    if (tag.selfClosing) {
      out.push({ tag: tagName, start: m.index, contentStart: tag.end, contentEnd: tag.end, end: tag.end, attrs: tag.attrs, terminated: true });
      re.lastIndex = tag.end;
      continue;
    }
    const close = new RegExp(`</${tagName}\\s*>`, "gi");
    close.lastIndex = tag.end;
    const cm = close.exec(src);
    if (!cm || cm.index >= to) {
      out.push({ tag: tagName, start: m.index, contentStart: tag.end, contentEnd: to, end: to, attrs: tag.attrs, terminated: false });
      break;
    }
    const end = cm.index + cm[0].length;
    out.push({ tag: tagName, start: m.index, contentStart: tag.end, contentEnd: cm.index, end, attrs: tag.attrs, terminated: true });
    re.lastIndex = end;
  }
  return out;
}

// ---------------------------------------------------------------------------------------------
// Partition
// ---------------------------------------------------------------------------------------------

interface Draft {
  key: string;
  section: AstroSection;
  kind: AstroSymbolKind;
  display: string;
  names: string[];
  namespace: AstroSymbol["namespace"];
  exported: boolean;
  start: number;
  end: number;
  sig: number;
  tag: string | null;
  attrs: Record<string, string | true>;
  contentStart: number | null;
  contentEnd: number | null;
}

function namespaceOf(kind: AstroSymbolKind): AstroSymbol["namespace"] {
  switch (kind) {
    case "props":
    case "interface":
    case "type":
      return "type";
    case "class":
    case "enum":
    case "namespace":
      return "both";
    case "frontmatter_open":
    case "frontmatter_close":
    case "template":
    case "style":
    case "script":
      return "markup";
    default:
      return "value";
  }
}

function sectionOf(kind: AstroSymbolKind): AstroSection {
  if (kind === "template" || kind === "style" || kind === "script") return kind;
  return "frontmatter";
}

/** Lossless partition of an `.astro` file. Never throws. */
export function partitionAstro(source: string): AstroPartition {
  const lines = new Lines(source);
  const drafts: Draft[] = [];
  const diagnostics: AstroDiagnostic[] = [];
  const usedKeys = new Map<string, number>();
  const uniqueKey = (base: string): string => {
    const n = (usedKeys.get(base) ?? 0) + 1;
    usedKeys.set(base, n);
    return n === 1 ? base : `${base}#${n}`;
  };
  const mk = (d: Omit<Draft, "namespace" | "tag" | "attrs" | "contentStart" | "contentEnd"> & Partial<Draft>): Draft => ({
    namespace: namespaceOf(d.kind),
    tag: null,
    attrs: {},
    contentStart: null,
    contentEnd: null,
    ...d,
  });

  const fence = findFence(source);
  let tplStart = 0;
  if (fence && !fence.terminated) {
    diagnostics.push({
      line: lines.lineAt(fence.open),
      message: "unterminated frontmatter: the opening `---` fence has no closing `---`; the file is treated as markup",
      symbol: null,
    });
  }
  if (fence?.terminated) {
    const base = fence.contentStart;
    const content = source.slice(base, fence.close);
    const sf = createTs(content);
    for (const d of parseDiagnosticsOf(sf)) {
      diagnostics.push({
        line: lines.lineAt(base + (d.start ?? 0)),
        message: `frontmatter: ${ts.flattenDiagnosticMessageText(d.messageText, "\n")}`,
        symbol: null,
      });
    }
    const groups = groupStatements(sf.statements);
    // Header: the opening fence plus the leading run of imports.
    let i = 0;
    let headerEnd = base;
    const headerNames: string[] = [];
    while (i < groups.length) {
      const g = groups[i];
      const first = g?.[0];
      if (!g || !first || !(ts.isImportDeclaration(first) || ts.isImportEqualsDeclaration(first))) break;
      const last = g[g.length - 1] ?? first;
      const next = groups[i + 1]?.[0];
      const limit = next ? base + next.getStart(sf) : fence.close;
      headerEnd = trailingBoundary(source, base + last.end, limit);
      headerNames.push(...classifyStatement(first).names);
      i++;
    }
    drafts.push(
      mk({
        key: uniqueKey("frontmatter:open"),
        section: "frontmatter",
        kind: "frontmatter_open",
        display: "frontmatter",
        names: headerNames,
        exported: false,
        start: 0,
        end: headerEnd,
        sig: fence.open,
      }),
    );
    let cursor = headerEnd;
    let stmtOrdinal = 0;
    let exportOrdinal = 0;
    for (; i < groups.length; i++) {
      const g = groups[i];
      const first = g?.[0];
      if (!g || !first) continue;
      const last = g[g.length - 1] ?? first;
      const next = groups[i + 1]?.[0];
      const limit = next ? base + next.getStart(sf) : fence.close;
      const end = trailingBoundary(source, base + last.end, limit);
      const info = classifyStatement(first);
      let keyBase: string;
      let display: string;
      if (info.keyPrefix === "stmt") {
        stmtOrdinal++;
        keyBase = `stmt:${stmtOrdinal}`;
        display = `statement ${stmtOrdinal}`;
      } else if (info.keyPrefix === "export") {
        exportOrdinal++;
        keyBase = `export:${exportOrdinal}`;
        display = info.names.length > 0 ? `export { ${info.names.join(", ")} }` : `export ${exportOrdinal}`;
      } else if (info.keyPrefix === "import") {
        keyBase = `import:${info.importSource ?? ""}`;
        display = `import ${info.importSource ?? ""}`;
      } else {
        keyBase = `${info.keyPrefix}:${info.names.join(",")}`;
        display = info.names.join(", ");
      }
      drafts.push(
        mk({
          key: uniqueKey(keyBase),
          section: "frontmatter",
          kind: info.kind,
          display,
          names: info.names,
          exported: info.exported,
          start: cursor,
          end,
          sig: base + first.getStart(sf),
        }),
      );
      cursor = end;
    }
    drafts.push(
      mk({
        key: uniqueKey("frontmatter:close"),
        section: "frontmatter",
        kind: "frontmatter_close",
        display: "frontmatter end",
        names: [],
        exported: false,
        start: cursor,
        end: fence.closeEnd,
        sig: fence.close,
      }),
    );
    tplStart = fence.closeEnd;
  }

  // Markup: template regions, `<style>` and `<script>` elements.
  const to = source.length;
  const counters = { template: 0, style: 0, script: 0 };
  const keyFor = (k: "template" | "style" | "script"): string => {
    counters[k]++;
    return uniqueKey(counters[k] === 1 ? k : `${k}#${counters[k]}`);
  };
  const pushTemplate = (start: number, end: number): void => {
    const key = keyFor("template");
    drafts.push(
      mk({ key, section: "template", kind: "template", display: key, names: [], exported: false, start, end, sig: firstNonWs(source, start, end) }),
    );
  };
  let cursor = tplStart;
  for (const b of findRawBlocks(source, tplStart, to)) {
    let cut = b.start;
    const ls = lineStart(source, b.start);
    if (ls >= cursor && isBlank(source.slice(ls, b.start))) cut = ls;
    if (!isBlank(source.slice(cursor, cut))) {
      pushTemplate(cursor, cut);
      cursor = cut;
    }
    let end = b.end;
    if (b.terminated) {
      const le = lineEnd(source, b.end, to);
      if (isBlank(source.slice(b.end, le))) end = le < to ? le + 1 : le;
    }
    const key = keyFor(b.tag);
    if (!b.terminated) {
      diagnostics.push({ line: lines.lineAt(b.start), message: `unterminated <${b.tag}>: missing </${b.tag}>`, symbol: key });
    }
    drafts.push(
      mk({
        key,
        section: b.tag,
        kind: b.tag,
        display: key,
        names: [],
        exported: false,
        start: cursor,
        end,
        sig: b.start,
        tag: b.tag,
        attrs: b.attrs,
        contentStart: b.contentStart,
        contentEnd: b.contentEnd,
      }),
    );
    cursor = end;
  }
  if (cursor < to) {
    const last = drafts[drafts.length - 1];
    if (last && isBlank(source.slice(cursor, to))) last.end = to;
    else pushTemplate(cursor, to);
  }

  const symbols = drafts.map((d): AstroSymbol => {
    const contentStart = d.contentStart ?? d.start;
    const contentEnd = d.contentEnd ?? d.end;
    const lang = d.attrs["lang"];
    return {
      key: d.key,
      section: d.section,
      kind: d.kind,
      display_name: d.display,
      names: d.names,
      namespace: d.namespace,
      exported: d.exported,
      start: d.start,
      end: d.end,
      text: source.slice(d.start, d.end),
      source_line: lines.lineAt(d.sig),
      start_line: lines.lineAt(d.start),
      end_line: lines.lineAt(Math.max(d.start, d.end - 1)),
      tag: d.tag,
      lang: typeof lang === "string" ? lang : null,
      attrs: d.attrs,
      content_start: contentStart,
      content_end: contentEnd,
      content_line: lines.lineAt(contentStart),
    };
  });
  for (const diag of diagnostics) {
    if (diag.symbol !== null) continue;
    const owner = symbols.find((s) => s.start_line <= diag.line && diag.line <= s.end_line);
    if (owner) diag.symbol = owner.key;
  }
  return { symbols, diagnostics };
}

/** Concatenate symbol texts back into the file (inverse of `partitionAstro`). */
export function reassembleAstro(symbols: readonly Pick<AstroSymbol, "text">[]): string {
  return symbols.map((s) => s.text).join("");
}

/** `SfcBlock`s of an `.astro` file: frontmatter, template regions, `<style>` and `<script>`. */
export function splitAstroBlocks(source: string): SfcBlock[] {
  const { symbols } = partitionAstro(source);
  const lines = new Lines(source);
  const blocks: SfcBlock[] = [];
  const fence = findFence(source);
  if (fence?.terminated) {
    blocks.push({
      kind: "frontmatter",
      tag: "---",
      lang: "ts",
      attrs: {},
      start: fence.open,
      end: fence.closeEnd,
      content_start: fence.contentStart,
      content_end: fence.close,
      content_line: lines.lineAt(fence.contentStart),
    });
  }
  for (const s of symbols) {
    if (s.section === "frontmatter") continue;
    const start = firstNonWs(source, s.start, s.end);
    blocks.push({
      kind: s.section === "script" ? "script" : s.section === "style" ? "style" : "template",
      tag: s.tag ?? "template",
      lang: s.lang,
      attrs: s.attrs,
      start,
      end: s.end,
      content_start: s.section === "template" ? start : s.content_start,
      content_end: s.section === "template" ? s.end : s.content_end,
      content_line: lines.lineAt(s.section === "template" ? start : s.content_start),
    });
  }
  return blocks;
}

// ---------------------------------------------------------------------------------------------
// Per-symbol analysis
// ---------------------------------------------------------------------------------------------

interface Use {
  name: string;
  line: number;
  edge: EdgeKind;
}

interface ImportInfo {
  source: string;
  bindings: AstroImportBinding[];
  type_only: boolean;
  side_effect: boolean;
  line: number;
}

interface TagUse {
  tag: string;
  root: string;
  directives: string[];
  selfClosing: boolean;
  line: number;
}

/** Everything one symbol body tells us; lines are 1-based within the body. */
export interface BodyAnalysis {
  kind: AstroSymbolKind;
  names: string[];
  exported: boolean;
  surface: string;
  doc: string;
  uses: Use[];
  imports: ImportInfo[];
  props: { source: "interface" | "type"; exported: boolean; extends: string[]; fields: AstroPropField[]; line: number } | null;
  propsBinding: { bindings: AstroPropsBinding[]; rest: string | null; line: number } | null;
  accesses: string[];
  slotChecks: { name: string; method: "has" | "render"; line: number }[];
  slots: { name: string; dynamic: boolean; has_fallback: boolean; line: number }[];
  slotFills: { name: string; tag: string; line: number }[];
  tags: TagUse[];
  errors: { line: number; message: string }[];
}

function emptyAnalysis(kind: AstroSymbolKind): BodyAnalysis {
  return {
    kind,
    names: [],
    exported: false,
    surface: kind,
    doc: "",
    uses: [],
    imports: [],
    props: null,
    propsBinding: null,
    accesses: [],
    slotChecks: [],
    slots: [],
    slotFills: [],
    tags: [],
    errors: [],
  };
}

function isDeclName(n: ts.Identifier): boolean {
  const p = n.parent;
  if (!p) return false;
  if (ts.isPropertyAccessExpression(p) && p.name === n) return true;
  if (ts.isQualifiedName(p) && p.right === n) return true;
  if (ts.isBindingElement(p)) return p.name === n || p.propertyName === n;
  if (ts.isExportSpecifier(p)) return p.propertyName ? p.name === n : false;
  if (ts.isImportSpecifier(p) || ts.isImportClause(p) || ts.isNamespaceImport(p)) return true;
  if (ts.isPropertyAssignment(p) || ts.isPropertySignature(p) || ts.isPropertyDeclaration(p)) return p.name === n;
  if (ts.isMethodDeclaration(p) || ts.isMethodSignature(p) || ts.isGetAccessor(p) || ts.isSetAccessor(p)) return p.name === n;
  if (ts.isLabeledStatement(p) || ts.isBreakOrContinueStatement(p)) return true;
  if (ts.isJsxAttribute(p)) return true;
  if (ts.isMetaProperty(p)) return true;
  if (
    ts.isVariableDeclaration(p) ||
    ts.isFunctionDeclaration(p) ||
    ts.isFunctionExpression(p) ||
    ts.isClassDeclaration(p) ||
    ts.isClassExpression(p) ||
    ts.isInterfaceDeclaration(p) ||
    ts.isTypeAliasDeclaration(p) ||
    ts.isEnumDeclaration(p) ||
    ts.isEnumMember(p) ||
    ts.isModuleDeclaration(p) ||
    ts.isParameter(p) ||
    ts.isTypeParameterDeclaration(p) ||
    ts.isImportEqualsDeclaration(p) ||
    ts.isNamespaceExport(p)
  ) {
    return (p as { name?: ts.Node }).name === n;
  }
  return false;
}

function edgeKindOf(n: ts.Identifier): EdgeKind {
  let p: ts.Node = n.parent;
  if (ts.isCallExpression(p) && p.expression === n) return "Calls";
  if (ts.isNewExpression(p) && p.expression === n) return "Instantiates";
  if (ts.isExpressionWithTypeArguments(p) && ts.isHeritageClause(p.parent)) {
    return p.parent.token === ts.SyntaxKind.ImplementsKeyword ? "Implements" : "Extends";
  }
  while (ts.isQualifiedName(p)) p = p.parent;
  if (ts.isTypeReferenceNode(p) || ts.isTypeQueryNode(p) || ts.isImportTypeNode(p)) return "TypeRef";
  if (ts.isJsxOpeningLikeElement(p) && p.tagName === n) return "Instantiates";
  return "References";
}

function jsDocOf(node: ts.Node): string {
  const docs = (node as { jsDoc?: ts.JSDoc[] }).jsDoc;
  const last = docs?.[docs.length - 1];
  if (!last) return "";
  return last
    .getText()
    .replace(/^\/\*\*/, "")
    .replace(/\*\/$/, "")
    .split("\n")
    .map((l) => l.replace(/^\s*\* ?/, "").trimEnd())
    .join("\n")
    .trim();
}

function propFields(members: readonly ts.TypeElement[], sf: ts.SourceFile): AstroPropField[] {
  const out: AstroPropField[] = [];
  for (const m of members) {
    const line = sf.getLineAndCharacterOfPosition(m.getStart(sf)).line + 1;
    const readonly = (ts.canHaveModifiers(m) ? ts.getModifiers(m) ?? [] : []).some((x) => x.kind === ts.SyntaxKind.ReadonlyKeyword);
    if (ts.isPropertySignature(m)) {
      out.push({
        name: m.name.getText(sf).replace(/^["']|["']$/g, ""),
        type: m.type ? norm(stripComments(m.type.getText(sf))) : "any",
        optional: !!m.questionToken,
        readonly,
        source_line: line,
      });
    } else if (ts.isMethodSignature(m)) {
      const params = m.parameters.map((p) => norm(stripComments(p.getText(sf)))).join(", ");
      const ret = m.type ? norm(stripComments(m.type.getText(sf))) : "void";
      out.push({ name: m.name.getText(sf), type: `(${params}) => ${ret}`, optional: !!m.questionToken, readonly, source_line: line });
    } else if (ts.isIndexSignatureDeclaration(m)) {
      const params = m.parameters.map((p) => norm(stripComments(p.getText(sf)))).join(", ");
      out.push({ name: `[${params}]`, type: norm(stripComments(m.type.getText(sf))), optional: false, readonly, source_line: line });
    }
  }
  return out;
}

function propsSurface(extendsList: readonly string[], fields: readonly AstroPropField[]): string {
  const ext = extendsList.length > 0 ? ` extends ${[...extendsList].sort().join(", ")}` : "";
  const body = [...fields]
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    .map((f) => `${f.readonly ? "readonly " : ""}${f.name}${f.optional ? "?" : ""}: ${f.type}`)
    .join("; ");
  return `props${ext} {${body}}`;
}

function importSurface(imp: ImportInfo): string {
  if (imp.side_effect) return `import "${imp.source}"`;
  const b = imp.bindings.map((x) => `${x.type_only ? "type " : ""}${x.imported === x.local ? x.local : `${x.imported} as ${x.local}`}`);
  return `import${imp.type_only ? " type" : ""} {${b.join(", ")}} from "${imp.source}"`;
}

function importOf(node: ts.ImportDeclaration, sf: ts.SourceFile, line: number): ImportInfo {
  const source = ts.isStringLiteralLike(node.moduleSpecifier) ? node.moduleSpecifier.text : node.moduleSpecifier.getText(sf);
  const clause = node.importClause;
  const bindings: AstroImportBinding[] = [];
  const typeOnly = !!clause?.isTypeOnly;
  if (clause?.name) bindings.push({ imported: "default", local: clause.name.text, type_only: typeOnly });
  const nb = clause?.namedBindings;
  if (nb && ts.isNamespaceImport(nb)) bindings.push({ imported: "*", local: nb.name.text, type_only: typeOnly });
  if (nb && ts.isNamedImports(nb)) {
    for (const el of nb.elements) {
      bindings.push({ imported: (el.propertyName ?? el.name).text, local: el.name.text, type_only: typeOnly || el.isTypeOnly });
    }
  }
  return { source, bindings, type_only: typeOnly, side_effect: !clause, line };
}

function headerTextOf(node: ts.Node, body: ts.Node | undefined, sf: ts.SourceFile): string {
  const start = node.getStart(sf);
  const end = body ? body.getStart(sf) : node.end;
  return norm(stripComments(sf.text.slice(start, end))).replace(/[;{]\s*$/, "").trim();
}

function statementSurface(node: ts.Statement, info: StmtInfo, sf: ts.SourceFile, group: readonly ts.Statement[]): string {
  if (ts.isFunctionDeclaration(node)) {
    return group.map((g) => headerTextOf(g, (g as ts.FunctionDeclaration).body, sf)).join(" | ");
  }
  if (ts.isVariableStatement(node)) {
    const kw = node.declarationList.flags & ts.NodeFlags.Const ? "const" : node.declarationList.flags & ts.NodeFlags.Let ? "let" : "var";
    const parts = node.declarationList.declarations.map((d) => {
      const name = norm(stripComments(d.name.getText(sf)));
      const init = d.initializer ? unwrapExpr(d.initializer) : undefined;
      if (init && (ts.isArrowFunction(init) || ts.isFunctionExpression(init))) {
        return `${name}${d.type ? `: ${norm(d.type.getText(sf))}` : ""} = ${headerTextOf(init, init.body, sf)}`;
      }
      const type = d.type ? `: ${norm(stripComments(d.type.getText(sf)))}` : "";
      const value = info.exported && d.initializer ? ` = ${norm(stripComments(d.initializer.getText(sf)))}` : "";
      return `${name}${type}${value}`;
    });
    return `${info.exported ? "export " : ""}${kw} ${parts.join(", ")}`;
  }
  if (ts.isClassDeclaration(node)) {
    const head = headerTextOf(node, node.members[0] ?? undefined, sf).replace(/\{.*$/, "").trim();
    const members = node.members.map((m) => {
      const body = (m as { body?: ts.Node }).body;
      return headerTextOf(m, body, sf);
    });
    return `${head} {${members.join("; ")}}`;
  }
  if (info.kind === "statement") return "statement";
  return norm(stripComments(node.getText(sf)));
}

/** Analyze frontmatter TypeScript text (one or more statements). */
function analyzeTsText(text: string, fallbackKind: AstroSymbolKind): BodyAnalysis {
  const sf = createTs(text);
  const out = emptyAnalysis(fallbackKind);
  const lineOf = (pos: number): number => sf.getLineAndCharacterOfPosition(pos).line + 1;
  for (const d of parseDiagnosticsOf(sf)) {
    out.errors.push({ line: lineOf(d.start ?? 0), message: ts.flattenDiagnosticMessageText(d.messageText, "\n") });
  }
  const surfaces: string[] = [];
  const groups = groupStatements(sf.statements);
  let firstDecl = true;
  for (const g of groups) {
    const node = g[0];
    if (!node) continue;
    const info = classifyStatement(node);
    const line = lineOf(node.getStart(sf));
    if (ts.isImportDeclaration(node)) {
      const imp = importOf(node, sf, line);
      out.imports.push(imp);
      out.names.push(...imp.bindings.map((b) => b.local));
      surfaces.push(importSurface(imp));
      continue;
    }
    if (firstDecl) {
      out.kind = info.kind;
      out.exported = info.exported;
      out.doc = jsDocOf(node);
      firstDecl = false;
    }
    out.names.push(...info.names);
    if (info.kind === "props" && ts.isInterfaceDeclaration(node)) {
      const ext = (node.heritageClauses ?? []).flatMap((h) => h.types.map((t) => norm(stripComments(t.getText(sf)))));
      const fields = propFields(node.members, sf);
      out.props = { source: "interface", exported: info.exported, extends: ext, fields, line };
      surfaces.push(propsSurface(ext, fields));
    } else if (info.kind === "props" && ts.isTypeAliasDeclaration(node)) {
      const ext: string[] = [];
      const fields: AstroPropField[] = [];
      const parts = ts.isIntersectionTypeNode(node.type) ? node.type.types : [node.type];
      for (const p of parts) {
        const inner = ts.isParenthesizedTypeNode(p) ? p.type : p;
        if (ts.isTypeLiteralNode(inner)) fields.push(...propFields(inner.members, sf));
        else ext.push(norm(stripComments(inner.getText(sf))));
      }
      out.props = { source: "type", exported: info.exported, extends: ext, fields, line };
      surfaces.push(propsSurface(ext, fields));
    } else if (info.kind === "props_binding" && ts.isVariableStatement(node)) {
      const decl = node.declarationList.declarations[0];
      const bindings: AstroPropsBinding[] = [];
      let rest: string | null = null;
      if (decl && ts.isObjectBindingPattern(decl.name)) {
        for (const el of decl.name.elements) {
          const elLine = lineOf(el.getStart(sf));
          if (el.dotDotDotToken) {
            rest = el.name.getText(sf);
            continue;
          }
          const key = el.propertyName ? el.propertyName.getText(sf).replace(/^["']|["']$/g, "") : el.name.getText(sf);
          const local = ts.isIdentifier(el.name) ? el.name.text : norm(el.name.getText(sf));
          bindings.push({ key, local, default: el.initializer ? norm(el.initializer.getText(sf)) : null, source_line: elLine });
        }
      } else if (decl && ts.isIdentifier(decl.name)) {
        rest = decl.name.text;
      }
      out.propsBinding = { bindings, rest, line };
      const parts = [...bindings]
        .sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0))
        .map((b) => `${b.key}${b.default !== null ? "?" : ""}${b.local !== b.key ? `: ${b.local}` : ""}`);
      if (rest !== null) parts.push(`...${rest}`);
      surfaces.push(`Astro.props {${parts.join(", ")}}`);
    } else {
      surfaces.push(statementSurface(node, info, sf, g));
    }
  }
  if (firstDecl && out.imports.length > 0) out.kind = fallbackKind === "frontmatter_open" ? "frontmatter_open" : "import";
  out.surface = surfaces.join("\n") || fallbackKind;

  const accesses = new Set<string>();
  const visit = (n: ts.Node): void => {
    if (ts.isIdentifier(n)) {
      if (!isDeclName(n) && n.text !== "Astro") out.uses.push({ name: n.text, line: lineOf(n.getStart(sf)), edge: edgeKindOf(n) });
    } else if (ts.isPropertyAccessExpression(n) && isAstroMember(n.expression, "props")) {
      accesses.add(n.name.text);
    } else if (ts.isElementAccessExpression(n) && isAstroMember(n.expression, "props") && ts.isStringLiteralLike(n.argumentExpression)) {
      accesses.add(n.argumentExpression.text);
    } else if (
      ts.isCallExpression(n) &&
      ts.isPropertyAccessExpression(n.expression) &&
      isAstroMember(n.expression.expression, "slots") &&
      (n.expression.name.text === "has" || n.expression.name.text === "render")
    ) {
      const arg = n.arguments[0];
      if (arg && ts.isStringLiteralLike(arg)) {
        out.slotChecks.push({ name: arg.text, method: n.expression.name.text, line: lineOf(n.getStart(sf)) });
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
  out.accesses = [...accesses].sort();
  return out;
}

const DIRECTIVE_RE = /^(client|server):/;
const ASTRO_PROPS_ACCESS_RE = /Astro\.props(?:\.([A-Za-z_$][\w$]*)|\[\s*(["'])([^"']*)\2\s*\])/g;
const ASTRO_SLOT_CHECK_RE = /Astro\.slots\.(has|render)\(\s*(["'`])([^"'`]*)\2/g;

/** Analyze markup text: tags, slots, slot fills, `{expression}` identifiers. */
function analyzeMarkupText(text: string): BodyAnalysis {
  const out = emptyAnalysis("template");
  const lines = new Lines(text);
  const to = text.length;
  const accesses = new Set<string>();
  let covered = 0;
  let i = 0;
  while (i < to) {
    if (text.startsWith("<!--", i)) {
      const c = text.indexOf("-->", i + 4);
      i = c < 0 ? to : c + 3;
      continue;
    }
    const c = text[i];
    if (c === "{" && i >= covered) {
      const scan = scanExpression(text, i, to);
      for (const id of scan.idents) {
        if (id.name !== "Astro") out.uses.push({ name: id.name, line: lines.lineAt(id.pos), edge: id.edge });
      }
      const expr = text.slice(i, scan.end);
      for (const m of expr.matchAll(ASTRO_PROPS_ACCESS_RE)) accesses.add(m[1] ?? m[3] ?? "");
      for (const m of expr.matchAll(ASTRO_SLOT_CHECK_RE)) {
        out.slotChecks.push({ name: m[3] ?? "", method: m[1] === "has" ? "has" : "render", line: lines.lineAt(i + (m.index ?? 0)) });
      }
      covered = scan.end;
      i++;
      continue;
    }
    if (c === "<" && /[A-Za-z]/.test(text[i + 1] ?? "")) {
      const tag = readTag(text, i, to);
      const line = lines.lineAt(i);
      const slotAttr = tag.attrs["slot"];
      if (typeof slotAttr === "string") out.slotFills.push({ name: slotAttr, tag: tag.name, line });
      if (tag.name === "slot") {
        const nameAttr = tag.attrs["name"];
        const dynamic = typeof nameAttr === "string" && nameAttr.startsWith("{");
        const name = typeof nameAttr === "string" ? nameAttr : "default";
        out.slots.push({ name, dynamic, has_fallback: !tag.selfClosing, line });
      } else if (/^[A-Z]/.test(tag.name) || tag.name.includes(".")) {
        const root = tag.name.split(".")[0] ?? tag.name;
        const directives = Object.keys(tag.attrs)
          .filter((k) => DIRECTIVE_RE.test(k))
          .sort();
        out.tags.push({ tag: tag.name, root, directives, selfClosing: tag.selfClosing, line });
        if (root !== "Astro" && root !== "Fragment") out.uses.push({ name: root, line, edge: "Instantiates" });
      }
      i = tag.nameEnd;
      continue;
    }
    i++;
  }
  out.accesses = [...accesses].filter((a) => a !== "").sort();
  const slotNames = [...new Set(out.slots.map((s) => s.name))].sort();
  out.surface = `template slots[${slotNames.join(", ")}]`;
  return out;
}

function attrsSurface(attrs: Record<string, string | true>): string {
  return Object.keys(attrs)
    .sort()
    .map((k) => {
      const v = attrs[k];
      return v === true || v === undefined ? k : `${k}=${JSON.stringify(v)}`;
    })
    .join(" ");
}

/** Analyze one symbol body of the given kind (`kind` decides the section). */
export function analyzeAstroBody(body: string, kind: AstroSymbolKind): BodyAnalysis {
  const section = sectionOf(kind);
  if (section === "template") return analyzeMarkupText(body);
  if (section === "style" || section === "script") {
    const blocks = findRawBlocks(body, 0, body.length);
    const b = blocks[0];
    const out = emptyAnalysis(kind);
    if (!b) {
      out.errors.push({ line: 1, message: `expected a <${section}> element` });
      return out;
    }
    const lines = new Lines(body);
    if (!b.terminated) out.errors.push({ line: lines.lineAt(b.start), message: `unterminated <${b.tag}>: missing </${b.tag}>` });
    out.surface = `${b.tag}${Object.keys(b.attrs).length > 0 ? ` ${attrsSurface(b.attrs)}` : ""}`;
    if (b.tag === "script" && b.contentEnd > b.contentStart && b.attrs["is:inline"] === undefined) {
      const contentLine = lines.lineAt(b.contentStart) - 1;
      const inner = analyzeTsText(body.slice(b.contentStart, b.contentEnd), "script");
      out.imports = inner.imports.map((imp) => ({ ...imp, line: imp.line + contentLine }));
    }
    return out;
  }
  if (kind === "frontmatter_close") {
    const out = emptyAnalysis(kind);
    out.surface = "frontmatter_close";
    return out;
  }
  let text = body;
  if (kind === "frontmatter_open") {
    const open = firstNonWs(body, 0, body.length);
    if (body.startsWith("---", open)) {
      const le = lineEnd(body, open);
      text = body.slice(0, le).replace(/[^\n]/g, " ") + body.slice(le);
    }
  }
  const out = analyzeTsText(text, kind);
  if (kind === "frontmatter_open") {
    out.kind = "frontmatter_open";
    out.surface = out.imports.length > 0 ? out.surface : "frontmatter_open";
  }
  return out;
}

// ---------------------------------------------------------------------------------------------
// Contracts
// ---------------------------------------------------------------------------------------------

/** Canonical component contract text. */
export function astroContractSurface(c: Pick<AstroContracts, "props" | "slots" | "exports">): string {
  const props = c.props.source === "none" ? "props none" : `${propsSurface(c.props.extends, c.props.fields)} (${c.props.source})`;
  const slots = [...new Set(c.slots.map((s) => s.name))].sort();
  const exports = [...new Set(c.exports.map((e) => e.name))].sort();
  return `${props}\nslots [${slots.join(", ")}]\nexports [${exports.join(", ")}]`;
}

interface AnalyzedPartition extends AstroPartition {
  analyses: Map<string, BodyAnalysis>;
}

function analyzePartition(source: string): AnalyzedPartition {
  const part = partitionAstro(source);
  const analyses = new Map<string, BodyAnalysis>();
  for (const s of part.symbols) analyses.set(s.key, analyzeAstroBody(s.text, s.kind));
  return { ...part, analyses };
}

function contractsOf(part: AnalyzedPartition): AstroContracts {
  const imports: AstroImport[] = [];
  const clientImports: AstroImport[] = [];
  const slots: AstroSlot[] = [];
  const slotChecks: AstroSlotCheck[] = [];
  const slotFills: AstroSlotFill[] = [];
  const exports: AstroExport[] = [];
  const tagUses: { sym: AstroSymbol; tag: TagUse }[] = [];
  const accesses = new Set<string>();
  const localDecls = new Set<string>();
  let props: AstroPropsContract = { source: "none", exported: false, extends: [], fields: [], symbol: null, source_line: null };
  let astroProps: AstroPropsUsage = { bindings: [], rest: null, accesses: [], symbol: null, source_line: null };

  for (const s of part.symbols) {
    const a = part.analyses.get(s.key);
    if (!a) continue;
    const off = s.start_line - 1;
    for (const imp of a.imports) {
      const entry: AstroImport = {
        source: imp.source,
        kind: importKindOf(imp.source),
        bindings: imp.bindings,
        type_only: imp.type_only,
        side_effect: imp.side_effect,
        source_line: imp.line + off,
        symbol: s.key,
        scope: s.section === "script" ? "client" : "frontmatter",
      };
      (s.section === "script" ? clientImports : imports).push(entry);
    }
    if (s.section === "frontmatter" && s.kind !== "frontmatter_open" && s.kind !== "import") for (const n of s.names) localDecls.add(n);
    if (a.props && props.source === "none") {
      props = {
        source: a.props.source,
        exported: a.props.exported,
        extends: a.props.extends,
        fields: a.props.fields.map((f) => ({ ...f, source_line: f.source_line + off })),
        symbol: s.key,
        source_line: a.props.line + off,
      };
    }
    if (a.propsBinding && astroProps.symbol === null) {
      astroProps = {
        bindings: a.propsBinding.bindings.map((b) => ({ ...b, source_line: b.source_line + off })),
        rest: a.propsBinding.rest,
        accesses: [],
        symbol: s.key,
        source_line: a.propsBinding.line + off,
      };
    }
    for (const x of a.accesses) accesses.add(x);
    for (const c of a.slotChecks) slotChecks.push({ name: c.name, method: c.method, source_line: c.line + off, symbol: s.key });
    for (const sl of a.slots) slots.push({ name: sl.name, dynamic: sl.dynamic, has_fallback: sl.has_fallback, source_line: sl.line + off, symbol: s.key });
    for (const f of a.slotFills) slotFills.push({ name: f.name, tag: f.tag, source_line: f.line + off, symbol: s.key });
    for (const t of a.tags) tagUses.push({ sym: s, tag: { ...t, line: t.line + off } });
    if (s.exported) for (const n of s.names) exports.push({ name: n, kind: s.kind, source_line: s.source_line, symbol: s.key });
  }
  astroProps.accesses = [...accesses].sort();

  if (props.source === "none" && (astroProps.symbol !== null || astroProps.accesses.length > 0)) {
    const fields = new Map<string, AstroPropField>();
    for (const b of astroProps.bindings) {
      fields.set(b.key, { name: b.key, type: "unknown", optional: b.default !== null, readonly: false, source_line: b.source_line });
    }
    for (const x of astroProps.accesses) {
      if (!fields.has(x)) fields.set(x, { name: x, type: "unknown", optional: true, readonly: false, source_line: astroProps.source_line ?? 0 });
    }
    props = { source: "inferred", exported: false, extends: [], fields: [...fields.values()], symbol: astroProps.symbol, source_line: astroProps.source_line };
  }

  const byLocal = new Map<string, { imp: AstroImport; binding: AstroImportBinding }>();
  for (const imp of imports) for (const b of imp.bindings) byLocal.set(b.local, { imp, binding: b });
  const components: AstroComponentUsage[] = tagUses.map(({ sym, tag }) => {
    const hit = byLocal.get(tag.root);
    const builtin = tag.root === "Fragment" || tag.root === "Astro";
    const localDecl = !hit && localDecls.has(tag.root);
    return {
      tag: tag.tag,
      local: tag.root,
      source: hit ? hit.imp.source : null,
      import_kind: hit ? hit.imp.kind : null,
      imported: hit ? hit.binding.imported : null,
      builtin,
      local_decl: localDecl,
      resolved: !!hit || builtin || localDecl,
      directives: tag.directives,
      self_closing: tag.selfClosing,
      source_line: tag.line,
      symbol: sym.key,
    };
  });

  const partial = { props, slots, exports };
  return {
    props,
    astro_props: astroProps,
    slots,
    slot_checks: slotChecks,
    slot_fills: slotFills,
    imports,
    client_imports: clientImports,
    components,
    exports,
    surface: astroContractSurface(partial),
  };
}

/** Component contracts of an `.astro` file. Never throws. */
export function extractAstroContracts(source: string): AstroContracts {
  return contractsOf(analyzePartition(source));
}

/** Partition plus contracts in one pass. Never throws. */
export function extractAstro(source: string): AstroExtraction {
  const part = analyzePartition(source);
  return { symbols: part.symbols, diagnostics: part.diagnostics, contracts: contractsOf(part) };
}

export function isAstroPath(p: string): boolean {
  return p.toLowerCase().endsWith(".astro");
}

// ---------------------------------------------------------------------------------------------
// SACE records
// ---------------------------------------------------------------------------------------------

function makeContract(surface: string): Contract {
  return { contract_hash: sha256Hex(`${ASTRO_LANGUAGE}\0${surface}`), language: ASTRO_LANGUAGE, surface };
}

/** `sym_<12 hex>` id of the symbol `key` of file `relPath`. */
export function astroSymbolId(relPath: string, key: string): string {
  return `sym_${sha256Hex(`${relPath}:${ASTRO_LANGUAGE}:${key}`).slice(0, 12)}`;
}

/** `ctr_<12 hex>` id of the container for `relPath` (same scheme as the TypeScript adapter). */
export function astroContainerId(relPath: string): string {
  return `ctr_${sha256Hex(relPath).slice(0, 12)}`;
}

function withHashes(sv: Omit<SymbolVersion, "body_hash" | "version_hash"> & { source_line?: number }): SymbolVersion {
  const body_hash = sha256Hex(`body:${sv.language}\0${sv.body}`);
  const payload = `ver:${sv.symbol_id}\0${sv.alive}\0${body_hash}\0${sv.kind}\0${sv.display_name}\0${sv.namespace}\0${sv.container_id}\0${sv.parent_id ?? ""}\0${sv.visibility}\0${sv.doc}\0${sv.contract.contract_hash}\0${sv.order_rank}`;
  return { ...sv, body_hash, version_hash: sha256Hex(payload) };
}

function containerHash(c: Omit<Container, "container_hash">): string {
  return sha256Hex(
    JSON.stringify([c.container_id, c.language, c.kind, c.path_meta, c.members, c.dep_order, c.external_imports ?? [], c.ordering_sensitive, c.order_ver]),
  );
}

const RESOLVE_SUFFIXES = ["", ".ts", ".tsx", ".js", ".mjs", ".jsx", ".mts", ".astro", ".vue", ".svelte", "/index.ts", "/index.js", "/index.astro"];

function resolveContainer(snapshot: Snapshot, fromPath: string, spec: string): Container | null {
  if (!spec.startsWith(".") && !spec.startsWith("/")) return null;
  const clean = spec.replace(/[?#].*$/, "");
  const joined = spec.startsWith("/") ? clean.slice(1) : path.posix.join(path.posix.dirname(fromPath), clean);
  const target = path.posix.normalize(joined);
  const byPath = new Map<string, Container>();
  for (const c of Object.values(snapshot.containers)) byPath.set(c.path_meta, c);
  for (const suffix of RESOLVE_SUFFIXES) {
    const hit = byPath.get(target + suffix);
    if (hit) return hit;
  }
  // `./x.js` written for a `./x.ts` source.
  const swapped = target.replace(/\.(m?)js$/, ".$1ts");
  return byPath.get(swapped) ?? null;
}

function liveMembers(snapshot: Snapshot, ctr: Container): SymbolVersion[] {
  return ctr.members
    .map((id) => snapshot.symbols[id])
    .filter((s): s is SymbolVersion => !!s && s.alive && s.container_id === ctr.container_id)
    .sort((a, b) => a.order_rank - b.order_rank || (a.symbol_id < b.symbol_id ? -1 : 1));
}

/** Symbol a cross-container import binding points at. */
function importTarget(snapshot: Snapshot, ctr: Container, imported: string): SymbolVersion | null {
  const members = liveMembers(snapshot, ctr);
  const isComponent = ctr.language === "astro" || ctr.language === "vue" || ctr.language === "svelte";
  if (imported === "default" && isComponent) {
    return (
      members.find((m) => m.kind === "props") ??
      members.find((m) => m.kind.includes("props")) ??
      members.find((m) => m.kind === "template") ??
      members[0] ??
      null
    );
  }
  if (imported === "*" || imported === "default") {
    return members.find((m) => m.visibility === "exported" && (imported === "*" || m.display_name === "default")) ?? null;
  }
  return (
    members.find((m) => m.visibility === "exported" && m.display_name.split(/,\s*/).includes(imported)) ??
    members.find((m) => m.display_name.split(/,\s*/).includes(imported)) ??
    null
  );
}

interface Scope {
  /** Local declaration name -> declaring symbol id. */
  decls: Map<string, string>;
  /** Import local -> holder symbol id + import info. */
  imports: Map<string, { holder: string; source: string; imported: string }>;
}

function buildScope(snapshot: Snapshot, members: readonly SymbolVersion[]): Scope {
  const decls = new Map<string, string>();
  const imports = new Map<string, { holder: string; source: string; imported: string }>();
  for (const m of members) {
    const kind = m.kind as AstroSymbolKind;
    if (sectionOf(kind) !== "frontmatter") continue;
    const a = analyzeAstroBody(m.body, kind);
    for (const imp of a.imports) {
      for (const b of imp.bindings) imports.set(b.local, { holder: m.symbol_id, source: imp.source, imported: b.imported });
    }
    if (kind !== "frontmatter_open" && kind !== "import") for (const n of a.names) if (!decls.has(n)) decls.set(n, m.symbol_id);
  }
  void snapshot;
  return { decls, imports };
}

function refsFor(snapshot: Snapshot, ctr: Container, sv: SymbolVersion, a: BodyAnalysis, scope: Scope): DependencyEdge[] {
  const edges = new Map<string, DependencyEdge>();
  const add = (to: string, kind: EdgeKind): void => {
    if (to === sv.symbol_id) return;
    edges.set(`${to}\0${kind}`, { to, kind });
  };
  for (const u of a.uses) {
    const decl = scope.decls.get(u.name);
    if (decl) {
      add(decl, u.edge);
      continue;
    }
    const imp = scope.imports.get(u.name);
    if (!imp) continue;
    add(imp.holder, "References");
    const target = resolveContainer(snapshot, ctr.path_meta, imp.source);
    if (target && target.container_id !== ctr.container_id) {
      const t = importTarget(snapshot, target, imp.imported);
      if (t) add(t.symbol_id, u.edge === "Calls" && t.kind === "props" ? "Instantiates" : u.edge);
    } else if (!target && !imp.source.startsWith(".") && !imp.source.startsWith("/")) {
      // Bare package / virtual module (`astro:content`): nothing in the graph to point at.
    } else if (!target) {
      add(`${imp.source}#${imp.imported}`, "Unresolved");
    }
  }
  // Component usages with children also depend on the child's slot definitions.
  for (const t of a.tags) {
    if (t.selfClosing) continue;
    const imp = scope.imports.get(t.root);
    if (!imp || imp.imported !== "default") continue;
    const target = resolveContainer(snapshot, ctr.path_meta, imp.source);
    if (!target || target.language !== ASTRO_LANGUAGE) continue;
    for (const m of liveMembers(snapshot, target)) {
      if (m.kind === "template" && /<slot[\s/>]/.test(m.body)) add(m.symbol_id, "References");
    }
  }
  return [...edges.values()].sort((x, y) => (x.to < y.to ? -1 : x.to > y.to ? 1 : x.kind < y.kind ? -1 : x.kind > y.kind ? 1 : 0));
}

function importsFile(repoRoot: string, rel: string): string | null {
  try {
    return fs.readFileSync(path.join(repoRoot, ...rel.split("/")), "utf8");
  } catch {
    return null;
  }
}

function importAstroFiles(repoRoot: string, relPaths: readonly string[]): Snapshot {
  const symbols: Record<string, SymbolVersion> = {};
  const containers: Record<string, Container> = {};
  const parsed: { rel: string; ctrId: string; part: AnalyzedPartition; ids: string[] }[] = [];

  // Pass 1: partition every file; containers first so imports can resolve across files.
  for (const rel of relPaths) {
    const source = importsFile(repoRoot, rel);
    if (source === null) continue;
    const part = analyzePartition(source);
    const ctrId = astroContainerId(rel);
    const ids = part.symbols.map((s) => astroSymbolId(rel, s.key));
    parsed.push({ rel, ctrId, part, ids });
    part.symbols.forEach((s, idx) => {
      const a = part.analyses.get(s.key);
      const id = ids[idx] ?? astroSymbolId(rel, s.key);
      symbols[id] = withHashes({
        symbol_id: id,
        alive: true,
        language: ASTRO_LANGUAGE,
        kind: s.kind,
        display_name: s.display_name,
        namespace: s.namespace,
        container_id: ctrId,
        parent_id: null,
        visibility: s.exported ? "exported" : "private",
        body: s.text,
        doc: a?.doc ?? "",
        contract: makeContract(a?.surface ?? s.kind),
        refs: [],
        order_rank: idx + 1,
        source_line: s.source_line,
        body_commit: "",
        meta_commit: "",
        last_commit: "",
        sym_ver: 0,
      });
    });
    const base = {
      container_id: ctrId,
      language: ASTRO_LANGUAGE,
      kind: "component",
      path_meta: rel,
      members: ids,
      dep_order: [] as DepOrderEntry[],
      external_imports: [] as string[],
      ordering_sensitive: true,
      order_ver: 0,
    };
    containers[ctrId] = { ...base, container_hash: containerHash(base) };
  }

  const snapshot: Snapshot = { snapshot_id: "", symbols, containers };
  // Pass 2: refs, dep order, external imports.
  for (const p of parsed) {
    const ctr = containers[p.ctrId];
    if (!ctr) continue;
    const members = liveMembers(snapshot, ctr);
    const scope = buildScope(snapshot, members);
    for (const m of members) {
      const a = p.part.analyses.get(p.part.symbols[p.ids.indexOf(m.symbol_id)]?.key ?? "");
      if (!a) continue;
      symbols[m.symbol_id] = withHashes({ ...m, refs: refsFor(snapshot, ctr, m, a, scope) });
    }
    const depOrder: DepOrderEntry[] = [];
    const external = new Set<string>();
    const contracts = contractsOf(p.part);
    for (const imp of contracts.imports) {
      const target = resolveContainer(snapshot, p.rel, imp.source);
      if (target && target.container_id !== p.ctrId) {
        if (!depOrder.some((d) => d.container_id === target.container_id)) {
          depOrder.push({ container_id: target.container_id, side_effect_only: imp.side_effect });
        }
      } else if (!target) {
        external.add(imp.source);
      }
    }
    const rest: Omit<Container, "container_hash"> = {
      container_id: ctr.container_id,
      language: ctr.language,
      kind: ctr.kind,
      path_meta: ctr.path_meta,
      members: ctr.members,
      dep_order: depOrder,
      external_imports: [...external].sort(),
      ordering_sensitive: ctr.ordering_sensitive,
      order_ver: ctr.order_ver,
    };
    containers[p.ctrId] = { ...rest, container_hash: containerHash(rest) };
  }
  return { snapshot_id: "", symbols, containers };
}

// ---------------------------------------------------------------------------------------------
// parse_symbol
// ---------------------------------------------------------------------------------------------

/** Classify one free-standing symbol body (as sent by `create_symbol`). */
export function classifyAstroBody(body: string): AstroSymbolKind {
  const sig = firstNonWs(body, 0, body.length);
  const significant = body.split("\n").map((l) => l.trim()).filter((l) => l !== "");
  if (body.startsWith("---", sig)) {
    // A lone fence: `---\n...` opens; trivia (a leading newline) before a final fence closes.
    return significant.length === 1 && sig > 0 ? "frontmatter_close" : "frontmatter_open";
  }
  if (significant.length > 0 && significant[significant.length - 1] === "---") return "frontmatter_close";
  if (/^<style[\s/>]/i.test(body.slice(sig))) return "style";
  if (/^<script[\s/>]/i.test(body.slice(sig))) return "script";
  if (body[sig] === "<" || body[sig] === "{") return "template";
  const sf = createTs(body);
  const first = sf.statements[0];
  if (!first) return isBlank(body) ? "template" : "statement";
  if (parseDiagnosticsOf(sf).length > 0 && /<\/?[A-Za-z]/.test(body)) return "template";
  if (ts.isImportDeclaration(first) && sf.statements.every((s) => ts.isImportDeclaration(s))) return "import";
  return classifyStatement(first).kind;
}

function parseAstroSymbol(body: string): ParsedSymbol {
  const kind = classifyAstroBody(body);
  const a = analyzeAstroBody(body, kind);
  const err = a.errors[0];
  if (err) return { ok: false, syntax_error: { line: err.line, message: err.message } };
  if (sectionOf(kind) === "template") {
    const blocks = findRawBlocks(body, 0, body.length);
    const open = blocks.find((b) => !b.terminated);
    if (open) {
      return { ok: false, syntax_error: { line: new Lines(body).lineAt(open.start), message: `unterminated <${open.tag}>` } };
    }
  }
  return {
    ok: true,
    kind: a.kind,
    namespace: namespaceOf(a.kind),
    display_name: a.names.length > 0 && sectionOf(a.kind) === "frontmatter" && a.kind !== "frontmatter_open" ? a.names.join(", ") : a.kind,
    visibility: a.exported ? "exported" : "private",
    contract: makeContract(a.surface),
    doc: a.doc,
  };
}

// ---------------------------------------------------------------------------------------------
// Dialect
// ---------------------------------------------------------------------------------------------

function isAstroKind(kind: string): kind is AstroSymbolKind {
  return [
    "frontmatter_open",
    "frontmatter_close",
    "import",
    "props",
    "props_binding",
    "function",
    "variable",
    "class",
    "interface",
    "type",
    "enum",
    "namespace",
    "export",
    "statement",
    "template",
    "style",
    "script",
  ].includes(kind);
}

function analyzeAstroSymbol(snapshot: Snapshot, symbolId: string): SymbolAnalysis {
  const sv = snapshot.symbols[symbolId];
  if (!sv) throw new Error(`astro: unknown symbol ${symbolId}`);
  const kind = isAstroKind(sv.kind) ? sv.kind : classifyAstroBody(sv.body);
  const a = analyzeAstroBody(sv.body, kind);
  const ctr = snapshot.containers[sv.container_id];
  if (!ctr) return { refs: [], contract: makeContract(a.surface), doc: a.doc };
  const members = liveMembers(snapshot, ctr);
  const scope = buildScope(snapshot, members.some((m) => m.symbol_id === sv.symbol_id) ? members : [...members, sv]);
  return { refs: refsFor(snapshot, ctr, sv, a, scope), contract: makeContract(a.surface), doc: a.doc };
}

export const astroDialect: SfcDialect = {
  id: "astro",
  splitBlocks(source: string): SfcBlock[] {
    try {
      return splitAstroBlocks(source);
    } catch {
      return [];
    }
  },
  importFiles(repoRoot: string, relPaths: readonly string[], _ctx: SfcContext): Snapshot {
    return importAstroFiles(repoRoot, relPaths.filter(isAstroPath));
  },
  parseSymbol(body: string, _ctx: SfcContext): ParsedSymbol {
    return parseAstroSymbol(body);
  },
  analyzeSymbol(snapshot: Snapshot, symbolId: string, _ctx: SfcContext): SymbolAnalysis {
    return analyzeAstroSymbol(snapshot, symbolId);
  },
};
