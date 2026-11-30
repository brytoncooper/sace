/**
 * Wire types and module contracts for the SACE Single-File Component adapter (`.vue`, `.svelte`,
 * `.astro`), a stdio JSON-RPC `LanguageAdapter` sidecar (spec §3.1).
 *
 * The wire types match `crates/sace-model/src/lib.rs`, `crates/sace-engine/src/adapter.rs` and the
 * `crates/sace-adapter-stdio` client 1:1 (same shapes as `adapters/ts/src/protocol.ts`).
 *
 * Framing: one JSON object per line on stdin -> one JSON object per line on stdout, answered
 * strictly in request order. Requests are `{ id, method, params }`; a JSON-RPC 2.0 style
 * `"jsonrpc": "2.0"` member and string ids are accepted and echoed back. Responses use the SACE
 * envelope `{ id, ok, result? , error? }` with `error` a plain string: that is what the engine's
 * `RpcResponse` decodes, so a JSON-RPC 2.0 `{ code, message }` error object is never sent.
 *
 * The SFC-specific contracts below (`SfcDialect`, `ValidateScopedFn`, ...) are the boundaries
 * between `index.ts` (dispatch, owned here) and the modules that implement them:
 *
 * | module       | required export                                    |
 * |--------------|----------------------------------------------------|
 * | `vue.ts`     | `export const vueDialect: SfcDialect`              |
 * | `svelte.ts`  | `export const svelteDialect: SfcDialect`           |
 * | `astro.ts`   | `export const astroDialect: SfcDialect`            |
 * | `check.ts`   | `export const validateScoped: ValidateScopedFn`    |
 * | `project.ts` | `export const projectContainer: ProjectContainerFn`|
 * | `rename.ts`  | `export const renameSymbolBody: RenameSymbolBodyFn`|
 *
 * (`export function name(...)` with the same signature works too.) Each of those modules may also
 * export `dispose(): void`, called once when stdin closes (e.g. to remove scratch directories).
 */

// ── Engine wire types ───────────────────────────────────────────────────────────────────────────

export type EdgeKind =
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

export interface DependencyEdge {
  to: string;
  kind: EdgeKind;
}

export interface Contract {
  contract_hash: string;
  language: string;
  surface: string;
}

export interface SymbolVersion {
  symbol_id: string;
  alive: boolean;
  language: string;
  kind: string;
  display_name: string;
  namespace: string;
  container_id: string;
  parent_id: string | null;
  visibility: string;
  body: string;
  doc: string;
  contract: Contract;
  refs: DependencyEdge[];
  order_rank: number;
  body_hash: string;
  version_hash: string;
  body_commit: string;
  meta_commit: string;
  last_commit: string;
  sym_ver: number;
}

export interface DepOrderEntry {
  container_id: string;
  side_effect_only: boolean;
}

export interface Container {
  container_id: string;
  language: string;
  kind: string;
  path_meta: string;
  members: string[];
  dep_order: DepOrderEntry[];
  external_imports?: string[];
  ordering_sensitive: boolean;
  order_ver: number;
  container_hash: string;
}

export interface Snapshot {
  snapshot_id: string;
  symbols: Record<string, SymbolVersion>;
  containers: Record<string, Container>;
}

export interface Diagnostic {
  symbol_id: string;
  line: number;
  message: string;
  suggestion: string | null;
}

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

/** `sace_engine::SyntaxError` (renamed to avoid shadowing the global); `line` is 1-based within the body. */
export interface SymbolSyntaxError {
  line: number;
  message: string;
}

export interface ParsedSymbol {
  ok: boolean;
  kind?: string;
  namespace?: string;
  display_name?: string;
  visibility?: string;
  contract?: Contract;
  doc?: string;
  syntax_error?: SymbolSyntaxError;
}

/** `analyze_symbol` / `resolve_and_extract` reply. `doc` omitted = keep the stored doc. */
export interface SymbolAnalysis {
  refs: DependencyEdge[];
  contract: Contract;
  doc?: string;
}

/** `rename_symbol_body` reply: the rewritten body and how many identifier tokens changed. */
export interface RenameResult {
  body: string;
  replacements: number;
}

export type CompatClass = "Identical" | "Compatible" | "Breaking" | "Unknown";

export type AdapterMethod =
  | "import_repo"
  | "import_files"
  | "parse_symbol"
  | "analyze_symbol"
  | "resolve_and_extract"
  | "extract_contract"
  | "compute_derived_writes"
  | "classify_compat"
  | "impacted"
  | "validate_scoped"
  | "project_container"
  | "rename_symbol_body"
  | "plan_move_containers"
  | "describe";

export type RequestId = number | string;

export interface AdapterRequest {
  /** Optional JSON-RPC 2.0 marker; echoed on the response when present. */
  jsonrpc?: "2.0";
  id: RequestId;
  method: AdapterMethod;
  params: Record<string, unknown>;
}

export interface AdapterResponse {
  jsonrpc?: "2.0";
  id: RequestId;
  ok: boolean;
  result?: unknown;
  error?: string;
}

// ── SFC dialects ────────────────────────────────────────────────────────────────────────────────

export type SfcDialectId = "vue" | "svelte" | "astro";

/** Every dialect, in dispatch order. A dialect's id is also its SACE `language` string. */
export const SFC_DIALECTS: readonly SfcDialectId[] = ["vue", "svelte", "astro"];

/** File extensions owned by each dialect (lower case, with the dot). */
export const SFC_EXTENSIONS: Readonly<Record<SfcDialectId, readonly string[]>> = {
  vue: [".vue"],
  svelte: [".svelte"],
  astro: [".astro"],
};

export function isSfcDialectId(value: unknown): value is SfcDialectId {
  return value === "vue" || value === "svelte" || value === "astro";
}

/** Dialect owning a repo-relative path by extension (case-insensitive), else `null`. */
export function dialectOfPath(path: string): SfcDialectId | null {
  const lower = path.toLowerCase();
  for (const id of SFC_DIALECTS) {
    if (SFC_EXTENSIONS[id].some((ext) => lower.endsWith(ext))) return id;
  }
  return null;
}

/** Dialect of a symbol / container `language` string, else `null`. */
export function dialectOfLanguage(language: string): SfcDialectId | null {
  const lower = language.toLowerCase();
  return isSfcDialectId(lower) ? lower : null;
}

/** Top-level block categories shared by all three dialects. */
export type SfcBlockKind =
  /** `<script>` (Vue options / Svelte instance script). */
  | "script"
  /** Vue `<script setup>`. */
  | "script_setup"
  /** Svelte `<script context="module">` / `<script module>`. */
  | "script_module"
  /** Astro `---` frontmatter fence. */
  | "frontmatter"
  /** Vue `<template>`, or the Svelte / Astro markup outside other blocks. */
  | "template"
  | "style"
  /** Any other top-level block (Vue custom blocks such as `<i18n>`, `<docs>`). */
  | "custom";

/** One top-level block of an SFC file. Offsets are UTF-16 code-unit indices into the source. */
export interface SfcBlock {
  kind: SfcBlockKind;
  /** Tag name as written (`script`, `template`, `i18n`, ...); `"---"` for Astro frontmatter. */
  tag: string;
  /** `lang` attribute (`ts`, `scss`, ...) or `null` when absent. */
  lang: string | null;
  /** Opening-tag attributes; boolean attributes map to `true`. */
  attrs: Record<string, string | true>;
  /** Whole block, opening tag through closing tag (or fence through fence). */
  start: number;
  end: number;
  /** Inner content only. */
  content_start: number;
  content_end: number;
  /** 1-based line of `content_start` in the file. */
  content_line: number;
}

/** Context handed to every module call. */
export interface SfcContext {
  /** Absolute repo root (`import_repo` param, else `$SACE_REPO_ROOT`), or `null` when unknown. */
  readonly repoRoot: string | null;
  /** Dialects this sidecar serves (`--dialect` / `$SACE_SFC_DIALECTS`; default all three). */
  readonly active: readonly SfcDialectId[];
  /** Loaded dialect implementations, by id (only the active ones that loaded). */
  readonly dialects: Readonly<Partial<Record<SfcDialectId, SfcDialect>>>;
}

/** Contract implemented by `vue.ts`, `svelte.ts` and `astro.ts`. */
export interface SfcDialect {
  readonly id: SfcDialectId;
  /** Split one file's source into its top-level blocks, in source order. Never throws. */
  splitBlocks(source: string): SfcBlock[];
  /**
   * Import repo-relative POSIX paths (already filtered to this dialect's extensions, sorted) into
   * a snapshot of their containers and symbols. A path that no longer exists on disk is skipped.
   * Symbols and containers carry `language: this.id`. `snapshot_id` may be `""`: `index.ts`
   * recomputes it after merging dialects.
   */
  importFiles(repoRoot: string, relPaths: readonly string[], ctx: SfcContext): Snapshot;
  /** Classify ONE symbol body of this dialect (`create_symbol`). */
  parseSymbol(body: string, ctx: SfcContext): ParsedSymbol;
  /** Re-extract `refs` + `contract` (+ `doc`) of one (edited) symbol against `snapshot`. */
  analyzeSymbol(snapshot: Snapshot, symbolId: string, ctx: SfcContext): SymbolAnalysis;
}

// ── Cross-dialect module contracts ──────────────────────────────────────────────────────────────

/** `check.ts`: scoped validation of `toCheck` symbols (any active dialect) in `snapshot`. */
export type ValidateScopedFn = (
  snapshot: Snapshot,
  toCheck: readonly string[],
  ctx: SfcContext,
) => Diagnostic[];

/** `project.ts`: render one container back to file text plus its byte -> symbol maps. */
export type ProjectContainerFn = (
  snapshot: Snapshot,
  containerId: string,
  ctx: SfcContext,
) => ProjectedContainer;

/**
 * `rename.ts`: rename identifier tokens `oldName` -> `newName` inside one symbol body. `dialect`
 * is the body's dialect when known (request `language` hint or single active dialect), else `null`.
 */
export type RenameSymbolBodyFn = (
  body: string,
  oldName: string,
  newName: string,
  isDefinition: boolean,
  dialect: SfcDialectId | null,
  ctx: SfcContext,
) => RenameResult;

/** Optional `dispose` export of any module: release resources when stdin closes. */
export type DisposeFn = () => void;

/** Everything `index.ts` dispatches to. Absent members make their methods fail with a clear error. */
export interface SfcModules {
  dialects: Partial<Record<SfcDialectId, SfcDialect>>;
  validateScoped?: ValidateScopedFn;
  projectContainer?: ProjectContainerFn;
  renameSymbolBody?: RenameSymbolBodyFn;
  disposers: DisposeFn[];
  /** Module file -> load error, for modules that were expected but failed to load. */
  loadErrors: Record<string, string>;
}
