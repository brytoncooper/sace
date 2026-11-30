/**
 * Byte-exact projection for single-file components (`.vue`, `.svelte`, `.astro`) — issue #13.
 *
 * Two layers live here:
 *
 *  1. `projectContainer` (the `ProjectContainerFn` contract from `protocol.ts`): renders one SFC
 *     container from its live, ordered member symbols. The SFC dialects partition a file
 *     losslessly (every symbol body is an exact source slice including its leading trivia), so
 *     projection is a verbatim concatenation in `(order_rank, symbol_id)` order — block order,
 *     attributes (`lang="ts"`, `scoped`, `setup`, `context="module"`, `is:global`), whitespace,
 *     line endings and comments come back byte-for-byte. Each member gets one `SymbolMapEntry`
 *     with exact UTF-8 byte offsets and its 1-based start line in the projected file.
 *
 *  2. A dependency-free structural scanner shared with `rename.ts`: `splitSfc` cuts a raw SFC
 *     source into contiguous top-level regions (frontmatter / script / style / template / custom /
 *     comment / text), `projectSource` reassembles them with byte + line spans, and the low-level
 *     `lexJs` / `scanMarkup` / `parseTag` walkers understand JS/TS (strings, template literals,
 *     regexes, comments, Astro JSX) and HTML-ish markup (Vue `{{ }}`, Svelte/Astro `{ }`, Svelte
 *     block sigils) well enough to find every expression region without a full parser.
 *
 * Everything is pure and deterministic: no filesystem access, no global mutable state, no throws
 * on malformed input (unterminated tags / blocks extend to end of input and still round-trip).
 */
import type { ProjectedContainer, Snapshot, SfcContext, SfcDialectId, SymbolMapEntry, SymbolVersion } from "./protocol.js";

// ── Byte / line indexing ────────────────────────────────────────────────────────────────────────

/** UTF-8 byte length of a JS string (lone surrogates count as U+FFFD, 3 bytes, like `TextEncoder`). */
export function utf8Length(text: string): number {
  let bytes = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i);
    if (c < 0x80) bytes += 1;
    else if (c < 0x800) bytes += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < text.length && isLowSurrogate(text.charCodeAt(i + 1))) {
      bytes += 4;
      i++;
    } else bytes += 3;
  }
  return bytes;
}

function isLowSurrogate(c: number): boolean {
  return c >= 0xdc00 && c <= 0xdfff;
}

/** Number of `\n` in `text` (CRLF counts once; a lone `\r` is not a line break, matching the engine). */
export function countNewlines(text: string): number {
  let n = 0;
  for (let i = text.indexOf("\n"); i >= 0; i = text.indexOf("\n", i + 1)) n++;
  return n;
}

/** UTF-16 offset -> UTF-8 byte offset / 1-based line lookups over one immutable source. */
export class SourceIndex {
  readonly source: string;
  private readonly bytePrefix: Uint32Array;
  private readonly lineStarts: number[];

  constructor(source: string) {
    this.source = source;
    const prefix = new Uint32Array(source.length + 1);
    const starts = [0];
    let bytes = 0;
    for (let i = 0; i < source.length; i++) {
      prefix[i] = bytes;
      const c = source.charCodeAt(i);
      if (c === 10) starts.push(i + 1);
      if (c < 0x80) bytes += 1;
      else if (c < 0x800) bytes += 2;
      else if (c >= 0xd800 && c <= 0xdbff && i + 1 < source.length && isLowSurrogate(source.charCodeAt(i + 1))) {
        bytes += 4;
        i++;
        prefix[i] = bytes; // offsets never land mid-pair; keep the table monotone anyway
      } else bytes += 3;
    }
    prefix[source.length] = bytes;
    this.bytePrefix = prefix;
    this.lineStarts = starts;
  }

  /** UTF-8 byte offset of UTF-16 offset `i` (clamped to the source). */
  byteAt(i: number): number {
    const k = Math.max(0, Math.min(i, this.source.length));
    return this.bytePrefix[k] ?? 0;
  }

  /** 1-based line containing UTF-16 offset `i`. */
  lineAt(i: number): number {
    let lo = 0;
    let hi = this.lineStarts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if ((this.lineStarts[mid] ?? 0) <= i) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }

  /** 1-based line of the last character of `[start, end)` (`start`'s line when empty). */
  lastLineOf(start: number, end: number): number {
    return end > start ? this.lineAt(end - 1) : this.lineAt(start);
  }
}

// ── Container projection (ProjectContainerFn) ──────────────────────────────────────────────────

/**
 * Symbol kinds that are NOT part of a file's lossless partition (reference-only children whose
 * text is already inside a parent symbol's body). Vue `<slot>` children of the template symbol.
 */
export const NON_PARTITION_KINDS: ReadonlySet<string> = new Set(["vue_slot"]);

/**
 * Live members of `containerId` in projection order: `members` de-duplicated, restricted to live
 * partition symbols of this container, sorted by `(order_rank, symbol_id)` — the same rule as
 * the built-in HTML adapter, so projection never depends on JS object key order.
 */
export function orderedMembers(snapshot: Snapshot, containerId: string): SymbolVersion[] {
  const ctr = snapshot.containers[containerId];
  if (!ctr) return [];
  const seen = new Set<string>();
  const out: SymbolVersion[] = [];
  for (const id of ctr.members) {
    if (seen.has(id)) continue;
    seen.add(id);
    const sv = snapshot.symbols[id];
    if (sv && sv.alive && sv.container_id === containerId && !NON_PARTITION_KINDS.has(sv.kind)) out.push(sv);
  }
  out.sort((a, b) =>
    a.order_rank !== b.order_rank ? a.order_rank - b.order_rank : a.symbol_id < b.symbol_id ? -1 : a.symbol_id > b.symbol_id ? 1 : 0,
  );
  return out;
}

/** One projected piece: a symbol body (or generated text with `symbol_id: null`). */
export interface ProjectionPart {
  symbol_id: string | null;
  text: string;
}

/** Exact location of one projected part (UTF-16, UTF-8 byte, and 1-based line coordinates). */
export interface ProjectionSpan {
  symbol_id: string | null;
  start: number;
  end: number;
  start_byte: number;
  end_byte: number;
  /** 1-based line of the part's first character. */
  start_line: number;
  /** 1-based line of the part's last character (`start_line` when empty). */
  end_line: number;
}

export interface Projection {
  text: string;
  maps: SymbolMapEntry[];
  spans: ProjectionSpan[];
}

/**
 * Concatenate `parts` verbatim and compute their spans. Map entries tile the output exactly:
 * `maps[0].start_byte === 0`, each entry starts where the previous ended, and the last ends at
 * `utf8Length(text)`. `line_offset` is the 1-based line the part starts on.
 */
export function projectParts(parts: readonly ProjectionPart[]): Projection {
  const chunks: string[] = [];
  const maps: SymbolMapEntry[] = [];
  const spans: ProjectionSpan[] = [];
  let offset = 0;
  let byte = 0;
  let line = 1;
  for (const part of parts) {
    const len = part.text.length;
    const bytes = utf8Length(part.text);
    const newlines = countNewlines(part.text);
    const endsWithNewline = len > 0 && part.text.charCodeAt(len - 1) === 10;
    maps.push({ start_byte: byte, end_byte: byte + bytes, symbol_id: part.symbol_id, line_offset: line });
    spans.push({
      symbol_id: part.symbol_id,
      start: offset,
      end: offset + len,
      start_byte: byte,
      end_byte: byte + bytes,
      start_line: line,
      end_line: len === 0 ? line : line + newlines - (endsWithNewline ? 1 : 0),
    });
    chunks.push(part.text);
    offset += len;
    byte += bytes;
    line += newlines;
  }
  return { text: chunks.join(""), maps, spans };
}

/**
 * `project_container`: render one SFC container from its live ordered members. Bodies are
 * concatenated verbatim (the dialects store exact source slices), so an untouched container
 * reproduces its file byte-for-byte. Unknown container ids yield an empty projection.
 */
export function projectContainer(snapshot: Snapshot, containerId: string, _ctx?: SfcContext): ProjectedContainer {
  const ctr = snapshot.containers[containerId];
  if (!ctr) return { files: {}, maps: {} };
  const proj = projectParts(orderedMembers(snapshot, containerId).map((sv) => ({ symbol_id: sv.symbol_id, text: sv.body })));
  return { files: { [ctr.path_meta]: proj.text }, maps: { [ctr.path_meta]: proj.maps } };
}

// ── Raw-source regions (dialect-independent structural split) ───────────────────────────────────

/** Region kinds: the `protocol.ts` `SfcBlockKind`s plus inter-block `comment` / `text` gaps. */
export type SfcRegionKind =
  | "script"
  | "script_setup"
  | "script_module"
  | "frontmatter"
  | "template"
  | "style"
  | "custom"
  | "comment"
  | "text";

export interface SfcAttribute {
  /** Attribute name as written; `""` for a Svelte/Astro `{expr}` / `{...spread}` attribute. */
  name: string;
  /** Raw inner value (no quotes / braces), `null` for a boolean attribute. */
  value: string | null;
  /** Value delimiter: a quote, `{` for an expression value, `null` when unquoted or absent. */
  quote: '"' | "'" | "`" | "{" | null;
  start: number;
  end: number;
  nameStart: number;
  nameEnd: number;
  /** Inner value range; both `-1` for a boolean attribute. */
  valueStart: number;
  valueEnd: number;
}

export interface SfcTag {
  /** Tag name as written (`""` for an Astro JSX fragment `<>`). */
  name: string;
  closing: boolean;
  selfClosing: boolean;
  /** False when input ended before `>`. */
  terminated: boolean;
  start: number;
  end: number;
  nameStart: number;
  nameEnd: number;
  attrs: SfcAttribute[];
}

/** One contiguous top-level region of a raw SFC source. Offsets are UTF-16 indices. */
export interface SfcRegion {
  kind: SfcRegionKind;
  /** Stable, file-unique name: `script`, `script_setup`, `style`, `style#2`, `template`, `text#3`, ... */
  name: string;
  /** Tag name (`script`, `i18n`, ...), `"---"` for frontmatter, `null` for markup / gaps. */
  tag: string | null;
  lang: string | null;
  attrs: SfcAttribute[];
  start: number;
  end: number;
  contentStart: number;
  contentEnd: number;
}

export interface SfcSplit {
  flavor: SfcDialectId;
  source: string;
  /** Contiguous, in order, covering `[0, source.length)` exactly. */
  regions: SfcRegion[];
}

/** Dialect owning `path` by extension, else `null`. */
export function flavorOfPath(path: string): SfcDialectId | null {
  const lower = path.toLowerCase();
  if (lower.endsWith(".vue")) return "vue";
  if (lower.endsWith(".svelte")) return "svelte";
  if (lower.endsWith(".astro")) return "astro";
  return null;
}

/** Attribute lookup by exact name. */
export function attrOf(attrs: readonly SfcAttribute[], name: string): SfcAttribute | undefined {
  return attrs.find((a) => a.name === name);
}

/** Split a raw SFC source into contiguous top-level regions. Never throws. */
export function splitSfc(source: string, flavor: SfcDialectId): SfcSplit {
  const raw = flavor === "vue" ? splitVue(source) : splitMarkupFile(source, flavor);
  const counts = new Map<string, number>();
  const regions = raw.map((r): SfcRegion => {
    const base = r.kind === "custom" && r.tag ? r.tag.toLowerCase() : r.kind;
    const n = (counts.get(base) ?? 0) + 1;
    counts.set(base, n);
    const lang = attrOf(r.attrs, "lang")?.value ?? null;
    return { ...r, name: n === 1 && r.kind !== "text" && r.kind !== "comment" ? base : `${base}#${n}`, lang };
  });
  return { flavor, source, regions };
}

/** One projected region with exact spans (content spans locate the inner block body). */
export interface SfcRegionSpan extends ProjectionSpan {
  name: string;
  kind: SfcRegionKind;
  content_start_byte: number;
  content_end_byte: number;
  content_start_line: number;
}

export interface SfcSourceProjection {
  path: string;
  flavor: SfcDialectId;
  text: string;
  maps: SymbolMapEntry[];
  spans: SfcRegionSpan[];
}

export interface ProjectSourceOptions {
  flavor?: SfcDialectId;
  /** Symbol id per region name (or resolver); unresolved regions map to `null`. */
  symbolIds?: Readonly<Record<string, string>> | ((region: SfcRegion) => string | null);
}

/**
 * Split `source` into regions and project them back. The result text is byte-identical to
 * `source` and its maps tile it exactly; throws only when the flavor cannot be determined.
 */
export function projectSource(path: string, source: string, options: ProjectSourceOptions = {}): SfcSourceProjection {
  const flavor = options.flavor ?? flavorOfPath(path);
  if (flavor === null) throw new Error(`not an SFC path: ${path}`);
  const split = splitSfc(source, flavor);
  const ids = options.symbolIds;
  const resolve = (r: SfcRegion): string | null =>
    ids === undefined ? null : typeof ids === "function" ? ids(r) : (ids[r.name] ?? null);
  const proj = projectParts(split.regions.map((r) => ({ symbol_id: resolve(r), text: source.slice(r.start, r.end) })));
  const index = new SourceIndex(proj.text);
  const spans = split.regions.map((r, k): SfcRegionSpan => {
    const base = proj.spans[k] as ProjectionSpan;
    return {
      ...base,
      name: r.name,
      kind: r.kind,
      content_start_byte: index.byteAt(r.contentStart),
      content_end_byte: index.byteAt(r.contentEnd),
      content_start_line: index.lineAt(r.contentStart),
    };
  });
  return { path, flavor, text: proj.text, maps: proj.maps, spans };
}

/** Round-trip check: `{ ok, mismatchAt }` where `mismatchAt` is the first differing UTF-16 index or -1. */
export function verifyRoundTrip(source: string, flavor: SfcDialectId): { ok: boolean; regions: number; mismatchAt: number } {
  const split = splitSfc(source, flavor);
  const text = split.regions.map((r) => source.slice(r.start, r.end)).join("");
  let contiguous = true;
  let at = 0;
  for (const r of split.regions) {
    if (r.start !== at || r.end < r.start || r.contentStart < r.start || r.contentEnd > r.end || r.contentStart > r.contentEnd) contiguous = false;
    at = r.end;
  }
  if (at !== source.length) contiguous = false;
  let mismatchAt = -1;
  const n = Math.max(text.length, source.length);
  for (let i = 0; i < n; i++) {
    if (text.charCodeAt(i) !== source.charCodeAt(i)) {
      mismatchAt = i;
      break;
    }
  }
  return { ok: contiguous && mismatchAt === -1, regions: split.regions.length, mismatchAt };
}

type RawRegion = Omit<SfcRegion, "name" | "lang">;

function gapRegion(kind: "text" | "comment", start: number, end: number, contentStart = start, contentEnd = end): RawRegion {
  return { kind, tag: null, attrs: [], start, end, contentStart, contentEnd };
}

/** Index just past the `>` of the tag starting at `at`, or `end`. */
function endOfTag(src: string, at: number, end: number): number {
  const gt = src.indexOf(">", at);
  return gt < 0 || gt >= end ? end : gt + 1;
}

const closeTagCache = new Map<string, RegExp>();

/** Index of the case-insensitive closing tag `</name` (followed by space, `/` or `>`) at/after `from`, else `end`. */
export function findClosingTag(src: string, from: number, end: number, name: string): number {
  let re = closeTagCache.get(name);
  if (!re) {
    re = new RegExp(`</${name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(?=[\\s/>]|$)`, "gi");
    closeTagCache.set(name, re);
  }
  re.lastIndex = from;
  const m = re.exec(src);
  return m && m.index < end ? m.index : end;
}

function isHtmlLang(attrs: readonly SfcAttribute[]): boolean {
  const lang = attrOf(attrs, "lang")?.value;
  return lang === undefined || lang === null || lang === "" || lang.toLowerCase() === "html";
}

function vueBlockKind(tagName: string, attrs: readonly SfcAttribute[]): SfcRegionKind {
  const lname = tagName.toLowerCase();
  if (lname === "template") return "template";
  if (lname === "style") return "style";
  if (lname === "script") return attrOf(attrs, "setup") ? "script_setup" : "script";
  return "custom";
}

function splitVue(src: string): RawRegion[] {
  const out: RawRegion[] = [];
  const n = src.length;
  let gapStart = 0;
  let i = 0;
  const flush = (to: number): void => {
    if (to > gapStart) out.push(gapRegion("text", gapStart, to));
  };
  while (i < n) {
    const lt = src.indexOf("<", i);
    if (lt < 0) break;
    if (src.startsWith("<!--", lt)) {
      const close = src.indexOf("-->", lt + 4);
      const end = close < 0 ? n : close + 3;
      flush(lt);
      out.push(gapRegion("comment", lt, end, lt + 4, close < 0 ? n : close));
      i = gapStart = end;
      continue;
    }
    const tag = parseTag(src, lt, n, "vue");
    if (!tag || tag.closing || tag.name === "") {
      i = lt + 1;
      continue;
    }
    flush(lt);
    const kind = vueBlockKind(tag.name, tag.attrs);
    let contentEnd = tag.end;
    let blockEnd = tag.end;
    if (tag.terminated && !tag.selfClosing) {
      if (kind === "template" && isHtmlLang(tag.attrs)) {
        // Nested `<template v-if>` is legal inside the root template: match by depth.
        let depth = 1;
        let closeStart = n;
        let closeEnd = n;
        scanMarkup(src, tag.end, n, {
          flavor: "vue",
          onTag: (t) => {
            if (t.name.toLowerCase() !== "template") return false;
            if (t.closing) {
              depth--;
              if (depth === 0) {
                closeStart = t.start;
                closeEnd = t.end;
                return true;
              }
            } else if (!t.selfClosing) depth++;
            return false;
          },
        });
        contentEnd = closeStart;
        blockEnd = closeEnd;
      } else {
        const close = findClosingTag(src, tag.end, n, tag.name);
        contentEnd = close;
        blockEnd = close < n ? endOfTag(src, close, n) : n;
      }
    }
    out.push({ kind, tag: tag.name, attrs: tag.attrs, start: lt, end: blockEnd, contentStart: tag.end, contentEnd });
    i = gapStart = blockEnd;
  }
  flush(n);
  return out;
}

/** Astro frontmatter `[start, end)` fences plus content range, or `null`. */
function astroFrontmatter(src: string): { start: number; end: number; contentStart: number; contentEnd: number } | null {
  let k = src.charCodeAt(0) === 0xfeff ? 1 : 0;
  while (k < src.length && /[ \t\r\n]/.test(src[k] ?? "")) k++;
  if (!src.startsWith("---", k)) return null;
  const firstNl = src.indexOf("\n", k + 3);
  if (firstNl < 0 || src.slice(k + 3, firstNl).trim() !== "") return null;
  let lineStart = firstNl + 1;
  while (lineStart <= src.length) {
    const nl = src.indexOf("\n", lineStart);
    const lineEnd = nl < 0 ? src.length : nl;
    const line = src.slice(lineStart, lineEnd);
    if (line.startsWith("---") && line.slice(3).trim() === "") {
      return { start: k, end: lineStart + 3, contentStart: firstNl + 1, contentEnd: lineStart };
    }
    if (nl < 0) break;
    lineStart = nl + 1;
  }
  return null;
}

/** Svelte / Astro: top-level `<script>` / `<style>` (and Astro frontmatter) are blocks; the rest is markup. */
function splitMarkupFile(src: string, flavor: "svelte" | "astro"): RawRegion[] {
  const n = src.length;
  const blocks: RawRegion[] = [];
  let from = 0;
  if (flavor === "astro") {
    const fm = astroFrontmatter(src);
    if (fm) {
      blocks.push({ kind: "frontmatter", tag: "---", attrs: [], ...fm });
      from = fm.end;
    }
  }
  const stack: string[] = [];
  scanMarkup(src, from, n, {
    flavor,
    onTag: (tag, raw) => {
      if (tag.closing) {
        const at = stack.lastIndexOf(tag.name);
        if (at >= 0) stack.length = at;
        return false;
      }
      const lname = tag.name;
      if (stack.length === 0 && (lname === "script" || lname === "style")) {
        const contentEnd = raw ? raw.contentEnd : tag.end;
        const end = raw && raw.contentEnd < n ? endOfTag(src, raw.contentEnd, n) : raw ? n : tag.end;
        let kind: SfcRegionKind = lname === "style" ? "style" : "script";
        if (kind === "script" && flavor === "svelte") {
          const ctxAttr = attrOf(tag.attrs, "context");
          if (attrOf(tag.attrs, "module") || ctxAttr?.value === "module") kind = "script_module";
        }
        blocks.push({ kind, tag: tag.name, attrs: tag.attrs, start: tag.start, end, contentStart: tag.end, contentEnd });
        return false;
      }
      if (!tag.selfClosing && tag.terminated && !raw && !VOID_ELEMENTS.has(tag.name.toLowerCase())) stack.push(tag.name);
      return false;
    },
  });
  // Raw blocks are reported in source order and never overlap; fill gaps with markup.
  const out: RawRegion[] = [];
  let at = 0;
  const pushMarkup = (start: number, end: number): void => {
    if (end <= start) return;
    const text = src.slice(start, end);
    const lead = text.length - text.trimStart().length;
    const trail = text.length - text.trimEnd().length;
    if (lead === text.length) {
      out.push(gapRegion("text", start, end));
      return;
    }
    if (lead > 0) out.push(gapRegion("text", start, start + lead));
    out.push({ kind: "template", tag: null, attrs: [], start: start + lead, end: end - trail, contentStart: start + lead, contentEnd: end - trail });
    if (trail > 0) out.push(gapRegion("text", end - trail, end));
  };
  for (const b of blocks) {
    if (b.start < at) continue; // defensive: never emit overlapping regions
    pushMarkup(at, b.start);
    out.push(b);
    at = b.end;
  }
  pushMarkup(at, n);
  return out;
}

// ── Markup scanning ─────────────────────────────────────────────────────────────────────────────

export const VOID_ELEMENTS: ReadonlySet<string> = new Set([
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
]);

const RAW_TEXT_ELEMENTS: ReadonlySet<string> = new Set(["script", "style"]);

function isWs(c: number): boolean {
  return c === 32 || c === 9 || c === 10 || c === 13 || c === 12;
}

function isAsciiAlpha(c: number): boolean {
  return (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
}

/**
 * Parse the tag starting at `src[pos] === "<"`. Returns `null` when the text is not a tag
 * (`a < b`, `<3`). Quoted values, Svelte/Astro `{expr}` values (which may contain `>`), Astro
 * template-literal values and Svelte `{...}` interpolations inside quoted values are skipped
 * structurally.
 */
export function parseTag(src: string, pos: number, end: number, flavor: SfcDialectId): SfcTag | null {
  let i = pos + 1;
  let closing = false;
  if (src.charCodeAt(i) === 47 /* / */) {
    closing = true;
    i++;
  }
  const nameStart = i;
  const first = src.charCodeAt(i);
  if (!isAsciiAlpha(first)) {
    // Astro JSX fragments `<>` / `</>`.
    if (flavor === "astro" && first === 62 /* > */) {
      return { name: "", closing, selfClosing: false, terminated: true, start: pos, end: i + 1, nameStart, nameEnd: nameStart, attrs: [] };
    }
    return null;
  }
  while (i < end) {
    const c = src.charCodeAt(i);
    if (isWs(c) || c === 62 || (c === 47 && src.charCodeAt(i + 1) === 62)) break;
    if (c === 123 /* { */ && flavor !== "vue") break;
    i++;
  }
  const name = src.slice(nameStart, i);
  const attrs: SfcAttribute[] = [];
  let selfClosing = false;
  let terminated = false;
  while (i < end) {
    while (i < end && isWs(src.charCodeAt(i))) i++;
    if (i >= end) break;
    const c = src.charCodeAt(i);
    if (c === 62) {
      i++;
      terminated = true;
      break;
    }
    if (c === 47 && src.charCodeAt(i + 1) === 62) {
      selfClosing = true;
      i += 2;
      terminated = true;
      break;
    }
    if (closing || c === 47 || c === 61 /* = */ || c === 34 || c === 39) {
      i++;
      continue;
    }
    const attrStart = i;
    if (c === 123 && flavor !== "vue") {
      const close = lexJs(src, i + 1, { end, expression: true, stopAtUnmatchedBrace: true, jsx: flavor === "astro" });
      i = Math.min(close + 1, end);
      attrs.push({
        name: "", value: src.slice(attrStart + 1, close), quote: "{",
        start: attrStart, end: i, nameStart: attrStart, nameEnd: attrStart, valueStart: attrStart + 1, valueEnd: close,
      });
      continue;
    }
    while (i < end) {
      const d = src.charCodeAt(i);
      if (isWs(d) || d === 61 || d === 62 || (d === 47 && src.charCodeAt(i + 1) === 62)) break;
      i++;
    }
    const nameEnd = i;
    let j = i;
    while (j < end && isWs(src.charCodeAt(j))) j++;
    if (src.charCodeAt(j) !== 61) {
      attrs.push({
        name: src.slice(attrStart, nameEnd), value: null, quote: null,
        start: attrStart, end: nameEnd, nameStart: attrStart, nameEnd, valueStart: -1, valueEnd: -1,
      });
      continue;
    }
    j++;
    while (j < end && isWs(src.charCodeAt(j))) j++;
    const q = src[j];
    let valueStart: number;
    let valueEnd: number;
    let quote: SfcAttribute["quote"];
    if (q === '"' || q === "'") {
      valueStart = j + 1;
      let k = valueStart;
      while (k < end && src[k] !== q) {
        if (flavor === "svelte" && src.charCodeAt(k) === 123) {
          k = Math.min(lexJs(src, k + 1, { end, expression: true, stopAtUnmatchedBrace: true }) + 1, end);
          continue;
        }
        k++;
      }
      valueEnd = k;
      i = Math.min(k + 1, end);
      quote = q;
    } else if (q === "`" && flavor === "astro") {
      valueStart = j + 1;
      const close = skipTemplateLiteral(src, j, end);
      valueEnd = Math.max(valueStart, src.charCodeAt(close - 1) === 96 && close - 1 >= valueStart ? close - 1 : close);
      i = close;
      quote = "`";
    } else if (q === "{" && flavor !== "vue") {
      valueStart = j + 1;
      valueEnd = lexJs(src, valueStart, { end, expression: true, stopAtUnmatchedBrace: true, jsx: flavor === "astro" });
      i = Math.min(valueEnd + 1, end);
      quote = "{";
    } else {
      valueStart = j;
      let k = j;
      while (k < end && !isWs(src.charCodeAt(k)) && src.charCodeAt(k) !== 62) k++;
      valueEnd = k;
      i = k;
      quote = null;
    }
    attrs.push({
      name: src.slice(attrStart, nameEnd), value: src.slice(valueStart, valueEnd), quote,
      start: attrStart, end: i, nameStart: attrStart, nameEnd, valueStart, valueEnd,
    });
  }
  return { name, closing, selfClosing, terminated, start: pos, end: Math.min(i, end), nameStart, nameEnd: nameStart + name.length, attrs };
}

/** End index (just past the closing backtick) of the template literal opening at `src[pos] === "`"`. */
function skipTemplateLiteral(src: string, pos: number, end: number): number {
  let j = pos + 1;
  while (j < end) {
    const c = src.charCodeAt(j);
    if (c === 92) j += 2;
    else if (c === 96) return j + 1;
    else if (c === 36 && src.charCodeAt(j + 1) === 123) {
      j = Math.min(lexJs(src, j + 2, { end, expression: true, stopAtUnmatchedBrace: true }) + 1, end);
    } else j++;
  }
  return end;
}

export type MarkupExpressionKind = "interpolation" | "block";

export interface MarkupScanOptions {
  flavor: SfcDialectId;
  /** Scan exactly one element starting at `start` (Astro JSX inside an expression); return its end. */
  element?: boolean;
  /** Called for every tag. `raw` is the content range of a raw-text element (`<script>`/`<style>`). Return `true` to stop. */
  onTag?: (tag: SfcTag, raw: { contentStart: number; contentEnd: number } | null) => boolean;
  /**
   * Called for every text expression: Vue `{{ expr }}`, Svelte/Astro `{expr}` and Svelte block
   * tags (`{#if expr}`, `{:else if expr}`, `{@html expr}` — range starts after the keyword).
   */
  onExpression?: (start: number, end: number, kind: MarkupExpressionKind) => void;
}

/** Expression range of the Svelte/Astro `{...}` opening at `src[pos] === "{"`, plus the index past `}`. */
export function markupBraceExpression(
  src: string, pos: number, end: number, flavor: SfcDialectId,
): { exprStart: number; exprEnd: number; next: number; kind: MarkupExpressionKind } {
  let j = pos + 1;
  let kind: MarkupExpressionKind = "interpolation";
  if (flavor === "svelte") {
    let k = j;
    while (k < end && isWs(src.charCodeAt(k))) k++;
    const s = src[k];
    if (s === "/" && isAsciiAlpha(src.charCodeAt(k + 1))) {
      const close = src.indexOf("}", k);
      const c = close < 0 || close >= end ? end : close;
      return { exprStart: c, exprEnd: c, next: Math.min(c + 1, end), kind: "block" };
    }
    if (s === "#" || s === ":" || s === "@") {
      k++;
      const kwStart = k;
      while (k < end && isAsciiAlpha(src.charCodeAt(k))) k++;
      if (src.slice(kwStart, k) === "else") {
        let m = k;
        while (m < end && isWs(src.charCodeAt(m))) m++;
        if (src.startsWith("if", m) && !isIdentPartAt(src, m + 2)) k = m + 2;
      }
      j = k;
      kind = "block";
    }
  }
  const close = lexJs(src, j, { end, expression: true, stopAtUnmatchedBrace: true, jsx: flavor === "astro" });
  return { exprStart: j, exprEnd: close, next: Math.min(close + 1, end), kind };
}

/**
 * Walk HTML-ish markup in `[start, end)`, reporting tags and text expressions. Comments,
 * `<!doctype>` and raw-text element contents are skipped. Returns where scanning stopped.
 */
export function scanMarkup(src: string, start: number, end: number, opts: MarkupScanOptions): number {
  const { flavor } = opts;
  let i = start;
  let depth = 0;
  if (opts.element && src.charCodeAt(start) !== 60) return start;
  while (i < end) {
    const c = src.charCodeAt(i);
    if (c === 60 /* < */) {
      if (src.startsWith("<!--", i)) {
        const close = src.indexOf("-->", i + 4);
        i = close < 0 || close + 3 > end ? end : close + 3;
        continue;
      }
      const next = src.charCodeAt(i + 1);
      if (next === 33 /* ! */ || next === 63 /* ? */) {
        i = endOfTag(src, i, end);
        continue;
      }
      const tag = parseTag(src, i, end, flavor);
      if (!tag) {
        i++;
        continue;
      }
      i = tag.end;
      let raw: { contentStart: number; contentEnd: number } | null = null;
      if (!tag.closing && !tag.selfClosing && tag.terminated && RAW_TEXT_ELEMENTS.has(tag.name.toLowerCase())) {
        const close = findClosingTag(src, tag.end, end, tag.name);
        raw = { contentStart: tag.end, contentEnd: close };
        i = close;
      }
      if (opts.onTag?.(tag, raw)) return tag.end;
      if (opts.element) {
        if (tag.closing) depth--;
        else if (!tag.selfClosing && tag.terminated && !VOID_ELEMENTS.has(tag.name.toLowerCase())) depth++;
        if (depth <= 0) return raw ? endOfTag(src, raw.contentEnd, end) : i;
      }
      continue;
    }
    if (c === 123 /* { */) {
      if (flavor === "vue") {
        if (src.charCodeAt(i + 1) === 123) {
          const close = src.indexOf("}}", i + 2);
          if (close < 0 || close + 2 > end) return end;
          opts.onExpression?.(i + 2, close, "interpolation");
          i = close + 2;
          continue;
        }
        i++;
        continue;
      }
      const r = markupBraceExpression(src, i, end, flavor);
      opts.onExpression?.(r.exprStart, r.exprEnd, r.kind);
      i = r.next;
      continue;
    }
    i++;
  }
  return Math.min(i, end);
}

// ── JS / TS lexing ──────────────────────────────────────────────────────────────────────────────

/** What directly encloses a token. `object` covers object literals, destructuring patterns and type literals. */
export type JsContainer = "top" | "paren" | "bracket" | "block" | "object" | "class" | "enum" | "specifier" | "template";

export type JsTokenType = "ident" | "private" | "punct" | "string" | "template" | "number" | "regex" | "comment" | "jsx";

export interface JsToken {
  type: JsTokenType;
  start: number;
  end: number;
  value: string;
  container: JsContainer;
  /** A line break separates this token from the previous significant token. */
  newlineBefore: boolean;
  /** For `{` / `}`: the kind of brace opened / closed. */
  braceKind?: JsContainer;
}

export interface JsLexOptions {
  /** Exclusive end (default: `src.length`). */
  end?: number;
  /** Lex as an expression (a leading `{` is an object literal, not a block). */
  expression?: boolean;
  /** Stop at an unmatched `}` and return its index (Svelte/Astro `{...}` bodies). */
  stopAtUnmatchedBrace?: boolean;
  /** Recognise Astro JSX elements in expression position. */
  jsx?: boolean;
  onToken?: (tok: JsToken) => void;
  /** Called at a JSX `<`; must return the index just past the element. Default: skip it structurally. */
  onJsx?: (start: number) => number;
}

const ID_START = /[\p{ID_Start}$_]/u;
const ID_PART = /[\p{ID_Continue}$‌‍]/u;

function codePointAtStr(src: string, i: number): string {
  const cp = src.codePointAt(i);
  return cp === undefined ? "" : String.fromCodePoint(cp);
}

/** Is `src[i]` (code point) a valid identifier-part character? */
export function isIdentPartAt(src: string, i: number): boolean {
  if (i >= src.length) return false;
  const ch = codePointAtStr(src, i);
  return ID_PART.test(ch) || ch === "\\";
}

function isIdentStartAt(src: string, i: number): boolean {
  if (i >= src.length) return false;
  const ch = codePointAtStr(src, i);
  return ID_START.test(ch) || (ch === "\\" && src[i + 1] === "u");
}

/** True for a syntactically valid (non-escaped) JS identifier name. */
export function isIdentifierName(name: string): boolean {
  if (name.length === 0 || !isIdentStartAt(name, 0) || name.includes("\\")) return false;
  for (let i = 0; i < name.length; ) {
    const ch = codePointAtStr(name, i);
    if (i > 0 && !ID_PART.test(ch)) return false;
    i += ch.length;
  }
  return true;
}

function scanIdentEnd(src: string, i: number, end: number): number {
  let j = i;
  while (j < end) {
    if (src.charCodeAt(j) === 92 /* \ */ && src[j + 1] === "u") {
      if (src[j + 2] === "{") {
        const close = src.indexOf("}", j + 3);
        j = close < 0 || close >= end ? end : close + 1;
      } else j = Math.min(j + 6, end);
      continue;
    }
    const ch = codePointAtStr(src, j);
    if (!ID_PART.test(ch)) break;
    j += ch.length;
  }
  return j;
}

const PUNCTUATORS: readonly string[] = [
  ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=",
  "=>", "==", "!=", "<=", ">=", "&&", "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "**", "<<", ">>",
];

/** Keywords after which `/` starts a regex and `{` opens an object (expression position). */
const EXPR_KEYWORDS: ReadonlySet<string> = new Set([
  "return", "typeof", "instanceof", "in", "of", "new", "delete", "void", "throw", "case", "yield", "await",
  "as", "satisfies", "extends", "default", "keyof", "is", "readonly", "do", "else",
  // Declaration keywords: `const {` / `let [` open a destructuring pattern.
  "const", "let", "var", "using",
]);
const BLOCK_AFTER_KEYWORDS: ReadonlySet<string> = new Set(["do", "else", "try", "finally"]);

/**
 * Lex JS/TS (with optional Astro JSX) from `start`, calling `onToken` for every token (comments
 * included). Template literal `${}` bodies are lexed inline. Returns the index of the unmatched
 * `}` when `stopAtUnmatchedBrace`, else `end`. Never throws; unterminated constructs end at `end`.
 */
export function lexJs(src: string, start: number, opts: JsLexOptions = {}): number {
  const end = Math.min(opts.end ?? src.length, src.length);
  const stack: JsContainer[] = [];
  let prev: JsToken | null = null;
  let prev2: JsToken | null = null;
  let nl = false;
  let pendingClass: { kind: "class" | "enum"; depth: number } | null = null;
  let importClause = false;
  const top = (): JsContainer => stack[stack.length - 1] ?? "top";

  const emit = (type: JsTokenType, s: number, e: number, braceKind?: JsContainer): JsToken => {
    const tok: JsToken = { type, start: s, end: e, value: src.slice(s, e), container: top(), newlineBefore: nl };
    if (braceKind !== undefined) tok.braceKind = braceKind;
    if (type !== "comment") {
      nl = false;
      prev2 = prev;
      prev = tok;
    }
    opts.onToken?.(tok);
    return tok;
  };

  const regexAllowed = (): boolean => {
    const p = prev as JsToken | null;
    if (p === null) return true;
    switch (p.type) {
      case "ident":
        return EXPR_KEYWORDS.has(p.value) || p.value === "return";
      case "template":
        return p.value.endsWith("${");
      case "punct":
        if (p.value === ")" || p.value === "]" || p.value === "++" || p.value === "--") return false;
        if (p.value === "}") return p.braceKind === "block" || p.braceKind === "class" || p.braceKind === "enum";
        return true;
      default:
        return false;
    }
  };

  const decideBraceKind = (): JsContainer => {
    const p = prev as JsToken | null;
    const p2 = prev2 as JsToken | null;
    if (pendingClass && pendingClass.depth === stack.length && (p === null || p.type !== "punct" || p.value === ">" || p.value === ")" || p.value === "]")) {
      const k = pendingClass.kind;
      pendingClass = null;
      return k;
    }
    if (importClause && p && (p.value === "import" || p.value === "export" || p.value === "type" || p.value === ",")) {
      if (p.value !== "," || (p2 && p2.type === "ident")) return "specifier";
    }
    if (p === null) return opts.expression ? "object" : top() === "template" ? "object" : "block";
    switch (p.type) {
      case "punct":
        if (p.value === ";" || p.value === "{" || p.value === "}" || p.value === ")" || p.value === "=>") return "block";
        return "object";
      case "template":
        return "object";
      case "ident":
        if (BLOCK_AFTER_KEYWORDS.has(p.value)) return "block";
        return EXPR_KEYWORDS.has(p.value) ? "object" : "block";
      default:
        return "block";
    }
  };

  let i = start;
  while (i < end) {
    const c = src.charCodeAt(i);
    if (c === 10 || c === 13 || c === 0x2028 || c === 0x2029) {
      nl = true;
      i++;
      continue;
    }
    if (isWs(c) || c === 11 || c === 0xa0 || c === 0xfeff) {
      i++;
      continue;
    }
    const next = src.charCodeAt(i + 1);
    if (c === 47 /* / */) {
      if (next === 47) {
        const e = src.indexOf("\n", i);
        const j = e < 0 || e > end ? end : e;
        emit("comment", i, j);
        i = j;
        continue;
      }
      if (next === 42) {
        const e = src.indexOf("*/", i + 2);
        const j = e < 0 || e + 2 > end ? end : e + 2;
        if (src.slice(i, j).includes("\n")) nl = true;
        emit("comment", i, j);
        i = j;
        continue;
      }
      if (regexAllowed()) {
        let j = i + 1;
        let inClass = false;
        while (j < end) {
          const d = src.charCodeAt(j);
          if (d === 92) {
            j += 2;
            continue;
          }
          if (d === 10) break;
          if (d === 91) inClass = true;
          else if (d === 93) inClass = false;
          else if (d === 47 && !inClass) {
            j++;
            break;
          }
          j++;
        }
        while (j < end && isIdentPartAt(src, j)) j++;
        j = Math.min(j, end);
        emit("regex", i, j);
        i = j;
        continue;
      }
    }
    if (c === 34 || c === 39) {
      let j = i + 1;
      while (j < end) {
        const d = src.charCodeAt(j);
        if (d === 92) j += 2;
        else if (d === c) {
          j++;
          break;
        } else if (d === 10) break;
        else j++;
      }
      j = Math.min(j, end);
      emit("string", i, j);
      i = j;
      continue;
    }
    if (c === 96 /* ` */) {
      const r = scanTemplateChunk(src, i + 1, end);
      emit("template", i, r.end);
      if (r.opened) stack.push("template");
      i = r.end;
      continue;
    }
    if ((c >= 48 && c <= 57) || (c === 46 && next >= 48 && next <= 57)) {
      let j = i + 1;
      while (j < end) {
        const d = src.charCodeAt(j);
        if ((d >= 48 && d <= 57) || isAsciiAlpha(d) || d === 95 || d === 46) j++;
        else if ((d === 43 || d === 45) && /[eE]/.test(src[j - 1] ?? "") && !/^0[xX]/.test(src.slice(i, j))) j++;
        else break;
      }
      emit("number", i, j);
      i = j;
      continue;
    }
    if (isIdentStartAt(src, i)) {
      const j = scanIdentEnd(src, i, end);
      const p = prev as JsToken | null;
      const afterDot = p !== null && p.type === "punct" && (p.value === "." || p.value === "?.");
      const tok = emit("ident", i, j);
      if (!afterDot) {
        if (tok.value === "class" || tok.value === "interface") pendingClass = { kind: "class", depth: stack.length };
        else if (tok.value === "enum") pendingClass = { kind: "enum", depth: stack.length };
        else if (tok.value === "import" || tok.value === "export") {
          let k = j;
          while (k < end && isWs(src.charCodeAt(k))) k++;
          if (src[k] !== "(" && src[k] !== ".") importClause = true;
        } else if (tok.value === "from") importClause = false;
      }
      i = j;
      continue;
    }
    if (c === 35 /* # */ && isIdentStartAt(src, i + 1)) {
      const j = scanIdentEnd(src, i + 1, end);
      emit("private", i, j);
      i = j;
      continue;
    }
    if (c === 60 /* < */ && opts.jsx && regexAllowed() && (isAsciiAlpha(next) || next === 62)) {
      const j = Math.max(i + 1, Math.min((opts.onJsx ?? ((s: number) => scanMarkup(src, s, end, { flavor: "astro", element: true })))(i), end));
      emit("jsx", i, j);
      i = j;
      continue;
    }
    if (c === 123 /* { */) {
      const kind = decideBraceKind();
      emit("punct", i, i + 1, kind);
      stack.push(kind);
      i++;
      continue;
    }
    if (c === 125 /* } */) {
      while (stack.length > 0 && (top() === "paren" || top() === "bracket")) stack.pop();
      if (stack.length === 0) {
        if (opts.stopAtUnmatchedBrace) return i;
        emit("punct", i, i + 1, "block");
        i++;
        continue;
      }
      const closed = stack.pop() as JsContainer;
      if (closed === "template") {
        const r = scanTemplateChunk(src, i + 1, end);
        emit("template", i, r.end);
        if (r.opened) stack.push("template");
        i = r.end;
        continue;
      }
      emit("punct", i, i + 1, closed);
      i++;
      continue;
    }
    if (c === 40 || c === 91) {
      emit("punct", i, i + 1);
      stack.push(c === 40 ? "paren" : "bracket");
      i++;
      continue;
    }
    if (c === 41 || c === 93) {
      if (top() === (c === 41 ? "paren" : "bracket")) stack.pop();
      emit("punct", i, i + 1);
      i++;
      continue;
    }
    if (c === 59 /* ; */) {
      importClause = false;
      emit("punct", i, i + 1);
      i++;
      continue;
    }
    let len = 1;
    for (const p of PUNCTUATORS) {
      if (src.startsWith(p, i) && i + p.length <= end) {
        if (p === "?." && next !== 46 && src.charCodeAt(i + 2) >= 48 && src.charCodeAt(i + 2) <= 57) continue;
        len = p.length;
        break;
      }
    }
    emit("punct", i, i + len);
    i += len;
  }
  return end;
}

function scanTemplateChunk(src: string, from: number, end: number): { end: number; opened: boolean } {
  let j = from;
  while (j < end) {
    const c = src.charCodeAt(j);
    if (c === 92) j += 2;
    else if (c === 96) return { end: j + 1, opened: false };
    else if (c === 36 && src.charCodeAt(j + 1) === 123) return { end: j + 2, opened: true };
    else j++;
  }
  return { end, opened: false };
}
