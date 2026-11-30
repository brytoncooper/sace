/**
 * Quint type & effect validator for the SACE Quint adapter (issue #9).
 *
 * `QuintCheckMirror` keeps a persistent in-memory mirror of every projected `.qnt` file together
 * with its `SymbolMap`, and validates entry files with Quint's own front end:
 *
 *   1. parsing (phase 1, for the entry and every imported file),
 *   2. `import ... from "./other"` source resolution against the mirror (phase 2),
 *   3. name resolution and declaration toposort (phases 3–4),
 *   4. type inference, effect inference and mode checking (`analyzeModules`), which reports
 *      e.g. a `pure def` reading a `var` or calling an `action` (QNT200).
 *
 * The preferred backend loads `@informalsystems/quint` once, in-process, so a commit check costs a
 * few milliseconds instead of a cold Node + Quint start. When the library API cannot be loaded (or
 * no longer has the expected shape) the mirror falls back to the `quint typecheck --out` CLI over an
 * on-disk copy of the mirror that is rewritten incrementally.
 *
 * Every Quint location is mapped back to an exact SACE `symbol_id` and 1-based line within that
 * symbol through the file's `SymbolMap` (byte ranges). Locations in generated regions (module
 * header, closing brace, projected imports) map to `"__generated__"`.
 *
 * Results are cached per entry file and keyed on the versions of every file the entry touched
 * during resolution (including imports that failed to resolve), so unchanged entries are answered
 * from the cache and edits invalidate exactly the importers that depend on them.
 */

import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as os from "node:os";
import * as path from "node:path";
import { projectQuintContainer } from "./project.js";
import type { Snapshot } from "./protocol.js";

// ---------------------------------------------------------------------------------------------
// Wire types (structurally identical to `crates/sace-model` / `adapters/ts/src/protocol.ts`).
// ---------------------------------------------------------------------------------------------

export interface SymbolMapEntry {
  start_byte: number;
  end_byte: number;
  symbol_id: string | null;
  line_offset: number;
}

export interface Diagnostic {
  symbol_id: string;
  line: number;
  message: string;
  suggestion: string | null;
}

export interface ProjectedContainer {
  files: Record<string, string>;
  maps: Record<string, SymbolMapEntry[]>;
}

/** Symbol id used for diagnostics that land outside any symbol region. */
export const GENERATED_SYMBOL = "__generated__";

// ---------------------------------------------------------------------------------------------
// Minimal structural view of the `@informalsystems/quint` library API we rely on.
// ---------------------------------------------------------------------------------------------

interface QuintLoc {
  source: string;
  start: { line: number; col: number; index: number };
  end?: { line: number; col: number; index: number };
}

interface QuintErrorLike {
  code: string;
  message: string;
  reference?: bigint;
  trace?: bigint[];
  data?: { fix?: { kind: string; original: string; replacement: string } };
}

interface SourceLookupPath {
  normalizedPath: string;
  toSourceName: () => string;
}

interface EitherLike {
  isLeft(): boolean;
  isRight(): boolean;
  value: string;
}

interface SourceResolver {
  lookupPath: (stempath: string, importPath: string) => SourceLookupPath;
  load: (lookupPath: SourceLookupPath) => EitherLike;
  stempath: (lookupPath: SourceLookupPath) => string;
}

interface Phase1 {
  modules: unknown[];
  sourceMap: Map<bigint, QuintLoc>;
  errors: QuintErrorLike[];
}

interface Phase3 extends Phase1 {
  table: unknown;
}

interface IdGen {
  nextId(): bigint;
}

/** The subset of the Quint library used by the in-process backend. */
export interface QuintApi {
  newIdGenerator: () => IdGen;
  parsePhase1fromText: (idGen: IdGen, text: string, sourceLocation: string) => Phase1;
  parsePhase2sourceResolution: (
    idGen: IdGen,
    resolver: SourceResolver,
    mainPath: SourceLookupPath,
    phase1: Phase1,
  ) => Phase1;
  parsePhase3importAndNameResolution: (phase2: Phase1) => Phase3;
  parsePhase4toposort: (phase3: Phase3) => Phase3;
  analyzeModules: (table: unknown, modules: unknown[]) => [QuintErrorLike[], unknown];
  quintErrorToString: (err: QuintErrorLike) => string;
  left: (value: string) => EitherLike;
  right: (value: string) => EitherLike;
  /** Absolute path of the package's `cli.js`, used by the CLI fallback. */
  cliPath: string | null;
  version: string | null;
}

const QUINT_PACKAGE = "@informalsystems/quint";

function shimEither(isLeft: boolean, value: string): EitherLike {
  return { isLeft: () => isLeft, isRight: () => !isLeft, value };
}

/**
 * Load the Quint library in-process. Resolution order: explicit `modulePath`, the
 * `SACE_QUINT_MODULE` environment variable, then normal Node resolution from this adapter.
 * `modulePath` may be the package directory or any file inside it. Returns `null` when the
 * package cannot be loaded or lacks the expected API.
 */
export function loadQuintApi(modulePath?: string): QuintApi | null {
  const candidates: string[] = [];
  if (modulePath) candidates.push(modulePath);
  const fromEnv = process.env.SACE_QUINT_MODULE;
  if (fromEnv) candidates.push(fromEnv);
  candidates.push(QUINT_PACKAGE);

  const localRequire = createRequire(import.meta.url);
  for (const cand of candidates) {
    let entry: string;
    try {
      entry = localRequire.resolve(cand);
    } catch {
      continue;
    }
    try {
      const lib = localRequire(entry) as Record<string, unknown>;
      const fns = [
        "newIdGenerator",
        "parsePhase1fromText",
        "parsePhase2sourceResolution",
        "parsePhase3importAndNameResolution",
        "parsePhase4toposort",
        "analyzeModules",
        "quintErrorToString",
      ];
      if (!fns.every((f) => typeof lib[f] === "function")) continue;

      const pkgDir = findPackageDir(entry);
      const pkgRequire = createRequire(entry);
      let left: (v: string) => EitherLike = (v) => shimEither(true, v);
      let right: (v: string) => EitherLike = (v) => shimEither(false, v);
      try {
        const either = pkgRequire("@sweet-monads/either") as {
          left?: (v: string) => EitherLike;
          right?: (v: string) => EitherLike;
        };
        if (typeof either.left === "function" && typeof either.right === "function") {
          left = either.left;
          right = either.right;
        }
      } catch {
        // The shim implements everything phase 2 needs (`isLeft()` and `.value`).
      }

      let cliPath: string | null = null;
      let version: string | null = null;
      if (pkgDir) {
        const cli = path.join(pkgDir, "dist", "src", "cli.js");
        if (fs.existsSync(cli)) cliPath = cli;
        try {
          const pkg = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8")) as { version?: string };
          version = pkg.version ?? null;
        } catch {
          version = null;
        }
      }

      return {
        newIdGenerator: lib.newIdGenerator as QuintApi["newIdGenerator"],
        parsePhase1fromText: lib.parsePhase1fromText as QuintApi["parsePhase1fromText"],
        parsePhase2sourceResolution: lib.parsePhase2sourceResolution as QuintApi["parsePhase2sourceResolution"],
        parsePhase3importAndNameResolution:
          lib.parsePhase3importAndNameResolution as QuintApi["parsePhase3importAndNameResolution"],
        parsePhase4toposort: lib.parsePhase4toposort as QuintApi["parsePhase4toposort"],
        analyzeModules: lib.analyzeModules as QuintApi["analyzeModules"],
        quintErrorToString: lib.quintErrorToString as QuintApi["quintErrorToString"],
        left,
        right,
        cliPath,
        version,
      };
    } catch {
      continue;
    }
  }
  return null;
}

function findPackageDir(entry: string): string | null {
  let dir = path.dirname(entry);
  for (;;) {
    const pj = path.join(dir, "package.json");
    if (fs.existsSync(pj)) {
      try {
        const pkg = JSON.parse(fs.readFileSync(pj, "utf8")) as { name?: string };
        if (pkg.name === QUINT_PACKAGE) return dir;
      } catch {
        // keep walking
      }
    }
    const parent = path.dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

// ---------------------------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------------------------

/** Normalize a mirror path to a POSIX, root-relative form (`a/./b.qnt` → `a/b.qnt`). */
export function normalizeMirrorPath(p: string): string {
  let n = path.posix.normalize(p.replace(/\\/g, "/"));
  while (n.startsWith("./")) n = n.slice(2);
  if (n.startsWith("/")) n = n.slice(1);
  return n;
}

/**
 * Resolve the target of `import ... from "<importPath>"` written in a file under `stem`
 * (`"."` for the mirror root). Quint appends `.qnt` itself; an explicit `.qnt` suffix in the
 * source (`from "./other.qnt"`) is accepted as well.
 */
export function resolveImportPath(stem: string, importPath: string): string {
  let joined = path.posix.join(stem === "" ? "." : stem, importPath.replace(/\\/g, "/"));
  if (joined.endsWith(".qnt.qnt")) joined = joined.slice(0, -".qnt".length);
  else if (!joined.endsWith(".qnt")) joined = `${joined}.qnt`;
  return normalizeMirrorPath(joined);
}

// ---------------------------------------------------------------------------------------------
// SymbolMap location mapping
// ---------------------------------------------------------------------------------------------

/**
 * Byte offset in `text` (UTF-8) of 0-based `line` / `col`, where `col` counts Unicode code points
 * (ANTLR `CodePointCharStream` semantics, as used by Quint). Clamped to the text bounds.
 */
export function byteOffsetOfLineCol(text: string, line: number, col: number): number {
  let charPos = 0;
  for (let l = 0; l < line; l++) {
    const nl = text.indexOf("\n", charPos);
    if (nl < 0) {
      charPos = text.length;
      break;
    }
    charPos = nl + 1;
  }
  let remaining = Math.max(0, col);
  while (remaining > 0 && charPos < text.length && text[charPos] !== "\n") {
    const cp = text.codePointAt(charPos) ?? 0;
    charPos += cp > 0xffff ? 2 : 1;
    remaining--;
  }
  return Buffer.byteLength(text.slice(0, charPos), "utf8");
}

/**
 * Map a byte offset of a projected file to `(symbol_id, 1-based line within the symbol)`.
 * Offsets outside every symbol region map to `GENERATED_SYMBOL` with line 1.
 */
export function mapByteOffset(
  text: string,
  map: readonly SymbolMapEntry[],
  bytePos: number,
  snapToPreceding = false,
): { symbol_id: string; line: number } {
  let hit = map.find((m) => bytePos >= m.start_byte && bytePos < m.end_byte);
  if (!hit && map.length > 0) {
    // An "unexpected end of input" error points just past the last byte.
    const last = map[map.length - 1];
    if (bytePos === last.end_byte) hit = last;
  }
  const bytes = Buffer.from(text, "utf8");
  if ((!hit || hit.symbol_id === null) && snapToPreceding) {
    // A syntax error detected at generated text (typically the module's closing `}`) is caused by
    // the symbol just before it: report it on that symbol's last non-blank line.
    let prev: SymbolMapEntry | undefined;
    for (const m of map) {
      if (m.symbol_id !== null && m.end_byte <= bytePos && (!prev || m.end_byte >= prev.end_byte)) prev = m;
    }
    if (prev && prev.symbol_id !== null) {
      let end = Math.min(prev.end_byte, bytes.length);
      while (end > prev.start_byte && isAsciiSpace(bytes[end - 1])) end--;
      let line = 1;
      for (let i = prev.start_byte; i < end; i++) if (bytes[i] === 0x0a) line++;
      return { symbol_id: prev.symbol_id, line };
    }
  }
  if (!hit || hit.symbol_id === null) return { symbol_id: GENERATED_SYMBOL, line: 1 };
  const end = Math.min(Math.max(bytePos, hit.start_byte), bytes.length);
  let line = 1;
  for (let i = hit.start_byte; i < end; i++) if (bytes[i] === 0x0a) line++;
  return { symbol_id: hit.symbol_id, line };
}

/** Map a 0-based Quint `line` / code-point `col` location to a symbol and line. */
export function mapLineCol(
  text: string,
  map: readonly SymbolMapEntry[],
  line: number,
  col: number,
  snapToPreceding = false,
): { symbol_id: string; line: number } {
  return mapByteOffset(text, map, byteOffsetOfLineCol(text, line, col), snapToPreceding);
}

// ---------------------------------------------------------------------------------------------
// The persistent check mirror
// ---------------------------------------------------------------------------------------------

export type QuintBackend = "api" | "cli";

export interface QuintCheckOptions {
  /** `auto` (default) prefers the in-process API and falls back to the CLI. */
  backend?: "auto" | QuintBackend;
  /** Explicit path to the `@informalsystems/quint` package (directory or file inside it). */
  quintModulePath?: string;
  /** CLI command prefix for the fallback, e.g. `["quint"]` or `["node", "/x/cli.js"]`. */
  quintCli?: string[];
  /** Directory for the CLI backend's on-disk mirror (default: a fresh temp dir). */
  mirrorDir?: string;
  /** Read files absent from the mirror from this directory (off by default). */
  fallbackRoot?: string;
  /** CLI timeout per entry check, in milliseconds (default 60 000). */
  cliTimeoutMs?: number;
}

export interface CheckFilesOptions {
  /**
   * Restrict reported diagnostics to these symbol ids (plus `GENERATED_SYMBOL` diagnostics located in
   * the checked files). When omitted, every diagnostic located in a checked file is reported, plus
   * diagnostics in imported files.
   */
  symbols?: Iterable<string>;
}

export interface CheckStats {
  entryChecks: number;
  cacheHits: number;
  backend: QuintBackend | null;
}

interface MirrorFile {
  text: string;
  map: SymbolMapEntry[];
  version: number;
}

/** A diagnostic located in mirror coordinates; mapped to a symbol at report time. */
interface RawDiag {
  file: string | null;
  line0: number;
  col0: number;
  message: string;
  suggestion: string | null;
  /** Syntax error: when it lands in generated text, attribute it to the preceding symbol. */
  syntax: boolean;
}

interface EntryResult {
  /** Every mirror path touched while resolving the entry, with the version seen (-1 = absent). */
  deps: Map<string, number>;
  diags: RawDiag[];
  /** Global generation for the CLI backend, which cannot report its dependency set. */
  generation: number;
}

export class QuintCheckMirror {
  private readonly files = new Map<string, MirrorFile>();
  private readonly entryCache = new Map<string, EntryResult>();
  private readonly options: QuintCheckOptions;
  private api: QuintApi | null | undefined = undefined;
  private resolvedBackend: QuintBackend | null = null;
  private nextVersion = 1;
  private generation = 0;
  private entryChecks = 0;
  private cacheHits = 0;
  private diskMirror: { dir: string; owned: boolean; written: Map<string, number> } | null = null;

  constructor(options: QuintCheckOptions = {}) {
    this.options = options;
  }

  // ----- mirror maintenance -----------------------------------------------------------------

  /** Insert or replace a file. Returns `true` when its text or map changed. */
  setFile(filePath: string, text: string, map: readonly SymbolMapEntry[] = []): boolean {
    const key = normalizeMirrorPath(filePath);
    const prev = this.files.get(key);
    const mapCopy = map.map((m) => ({ ...m }));
    if (prev && prev.text === text && sameMap(prev.map, mapCopy)) return false;
    // A map-only change keeps the version: Quint results depend on text alone.
    const version = prev && prev.text === text ? prev.version : this.nextVersion++;
    if (!prev || prev.text !== text) this.generation++;
    this.files.set(key, { text, map: mapCopy, version });
    return true;
  }

  /** Apply every file of a `project_container` result. Returns the changed paths. */
  applyProjection(projected: ProjectedContainer): string[] {
    const changed: string[] = [];
    for (const [p, text] of Object.entries(projected.files)) {
      if (this.setFile(p, text, projected.maps[p] ?? [])) changed.push(normalizeMirrorPath(p));
    }
    return changed;
  }

  /** Remove a file from the mirror. Returns `true` when it was present. */
  removeFile(filePath: string): boolean {
    const key = normalizeMirrorPath(filePath);
    const existed = this.files.delete(key);
    if (existed) {
      this.generation++;
      this.entryCache.delete(key);
    }
    return existed;
  }

  hasFile(filePath: string): boolean {
    return this.files.has(normalizeMirrorPath(filePath));
  }

  getText(filePath: string): string | undefined {
    return this.files.get(normalizeMirrorPath(filePath))?.text;
  }

  paths(): string[] {
    return Array.from(this.files.keys()).sort();
  }

  /** Paths of mirror files whose `SymbolMap` contains any of `symbolIds`. */
  filesForSymbols(symbolIds: Iterable<string>): string[] {
    const wanted = new Set(symbolIds);
    const out: string[] = [];
    for (const [p, f] of this.files) {
      if (f.map.some((m) => m.symbol_id !== null && wanted.has(m.symbol_id))) out.push(p);
    }
    return out.sort();
  }

  /**
   * Mirror files that (transitively) import `filePath`, according to the dependency sets recorded
   * by previous checks. Use it to decide which importers to re-check after an edit.
   */
  dependentsOf(filePath: string): string[] {
    const target = normalizeMirrorPath(filePath);
    const out: string[] = [];
    for (const [entry, res] of this.entryCache) {
      if (entry !== target && res.deps.has(target)) out.push(entry);
    }
    return out.sort();
  }

  stats(): CheckStats {
    return { entryChecks: this.entryChecks, cacheHits: this.cacheHits, backend: this.resolvedBackend };
  }

  /** The backend that will be used, resolving it on first call. Throws when none is available. */
  backend(): QuintBackend {
    if (this.resolvedBackend) return this.resolvedBackend;
    const mode = this.options.backend ?? "auto";
    if (mode !== "cli") {
      const api = this.loadApi();
      if (api) {
        this.resolvedBackend = "api";
        return "api";
      }
      if (mode === "api") {
        throw new Error(`${QUINT_PACKAGE} could not be loaded in-process (set SACE_QUINT_MODULE or install it)`);
      }
    }
    if (this.cliCommand() === null) {
      throw new Error(`no Quint toolchain available: install ${QUINT_PACKAGE} or put \`quint\` on PATH`);
    }
    this.resolvedBackend = "cli";
    return "cli";
  }

  /** Remove the CLI backend's temporary on-disk mirror, if this instance created it. */
  dispose(): void {
    if (this.diskMirror?.owned) {
      fs.rmSync(this.diskMirror.dir, { recursive: true, force: true });
    }
    this.diskMirror = null;
  }

  // ----- checking ---------------------------------------------------------------------------

  /** Validate the given symbols: checks every mirror file that contains one of them. */
  checkSymbols(symbolIds: Iterable<string>): Diagnostic[] {
    const ids = Array.from(symbolIds);
    return this.checkFiles(this.filesForSymbols(ids), { symbols: ids });
  }

  /**
   * Run parse → import resolution → name resolution → type/effect/mode checking with each of
   * `filePaths` as the entry, and map every Quint error to a SACE diagnostic.
   */
  checkFiles(filePaths: Iterable<string>, options: CheckFilesOptions = {}): Diagnostic[] {
    const entries = Array.from(new Set(Array.from(filePaths, normalizeMirrorPath))).sort();
    const symbolFilter = options.symbols === undefined ? null : new Set(options.symbols);
    const entrySet = new Set(entries);
    const out: Diagnostic[] = [];
    const seen = new Set<string>();

    for (const entry of entries) {
      const raw = this.checkEntry(entry);
      for (const d of raw) {
        const diag = this.toDiagnostic(d, entry);
        if (symbolFilter !== null) {
          if (diag.symbol_id === GENERATED_SYMBOL) {
            if (d.file !== null && !entrySet.has(d.file)) continue;
          } else if (!symbolFilter.has(diag.symbol_id)) {
            continue;
          }
        }
        const key = `${diag.symbol_id}\u0000${diag.line}\u0000${diag.message}`;
        if (seen.has(key)) continue;
        seen.add(key);
        out.push(diag);
      }
    }
    return out;
  }

  private toDiagnostic(d: RawDiag, entry: string): Diagnostic {
    const file = d.file === null ? null : this.files.get(d.file);
    if (!file) {
      const where = d.file === null || d.file === entry ? "" : ` (in ${d.file})`;
      return { symbol_id: GENERATED_SYMBOL, line: 1, message: `${d.message}${where}`, suggestion: d.suggestion };
    }
    const hit = mapLineCol(file.text, file.map, d.line0, d.col0, d.syntax);
    return { symbol_id: hit.symbol_id, line: hit.line, message: d.message, suggestion: d.suggestion };
  }

  private checkEntry(entry: string): RawDiag[] {
    const backend = this.backend();
    const cached = this.entryCache.get(entry);
    if (cached && this.isFresh(cached, backend)) {
      this.cacheHits++;
      return cached.diags;
    }
    this.entryChecks++;
    const res = backend === "api" ? this.checkEntryApi(entry) : this.checkEntryCli(entry);
    this.entryCache.set(entry, res);
    return res.diags;
  }

  private isFresh(res: EntryResult, backend: QuintBackend): boolean {
    if (backend === "cli") return res.generation === this.generation;
    for (const [p, ver] of res.deps) {
      const f = this.files.get(p);
      const now = f ? f.version : this.fallbackVersion(p);
      if (now !== ver) return false;
    }
    return true;
  }

  /** Version marker for a file read through `fallbackRoot` (mtime-based), -1 when absent. */
  private fallbackVersion(p: string): number {
    const root = this.options.fallbackRoot;
    if (!root) return -1;
    try {
      return -2 - Math.floor(fs.statSync(path.join(root, p)).mtimeMs);
    } catch {
      return -1;
    }
  }

  private readSource(p: string): string | null {
    const f = this.files.get(p);
    if (f) return f.text;
    const root = this.options.fallbackRoot;
    if (!root) return null;
    try {
      return fs.readFileSync(path.join(root, p), "utf8");
    } catch {
      return null;
    }
  }

  private loadApi(): QuintApi | null {
    if (this.api === undefined) this.api = loadQuintApi(this.options.quintModulePath);
    return this.api;
  }

  // ----- in-process backend -----------------------------------------------------------------

  private checkEntryApi(entry: string): EntryResult {
    const api = this.loadApi();
    if (!api) throw new Error(`${QUINT_PACKAGE} is not loadable`);
    const deps = new Map<string, number>();
    const versionOf = (p: string): number => this.files.get(p)?.version ?? this.fallbackVersion(p);
    deps.set(entry, versionOf(entry));
    const result = (diags: RawDiag[]): EntryResult => ({ deps, diags, generation: this.generation });

    const text = this.readSource(entry);
    if (text === null) {
      return result([{ file: null, line0: 0, col0: 0, message: `file not in check mirror: ${entry}`, suggestion: null, syntax: false }]);
    }

    const loaded: string[] = [];
    const resolver: SourceResolver = {
      lookupPath: (stem: string, importPath: string): SourceLookupPath => {
        const p = resolveImportPath(stem, importPath);
        return { normalizedPath: p, toSourceName: () => p };
      },
      load: (lp: SourceLookupPath): EitherLike => {
        const p = lp.normalizedPath;
        deps.set(p, versionOf(p));
        const src = this.readSource(p);
        if (src === null) return api.left(`not found in check mirror: ${p}`);
        loaded.push(p);
        return api.right(src);
      },
      stempath: (lp: SourceLookupPath): string => path.posix.dirname(lp.normalizedPath),
    };

    try {
      return result(withQuietStdout(() => this.runApiPipeline(api, entry, text, resolver, loaded)));
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      return result([
        { file: entry, line0: 0, col0: 0, message: `quint internal error: ${msg}`, suggestion: null, syntax: false },
      ]);
    }
  }

  private runApiPipeline(
    api: QuintApi,
    entry: string,
    text: string,
    resolver: SourceResolver,
    loaded: readonly string[],
  ): RawDiag[] {
    {
      const idGen = api.newIdGenerator();
      const phase1 = api.parsePhase1fromText(idGen, text, entry);
      const mainPath: SourceLookupPath = { normalizedPath: entry, toSourceName: () => entry };
      const phase2 = api.parsePhase2sourceResolution(idGen, resolver, mainPath, phase1);

      // Phase 2 drops syntax errors of imported files; re-parse them to surface those errors.
      const errs: RawDiag[] = this.errorsToRaw(api, phase2.errors, phase2.sourceMap, true);
      for (const dep of loaded) {
        const depText = this.readSource(dep);
        if (depText === null) continue;
        const depParse = api.parsePhase1fromText(api.newIdGenerator(), depText, dep);
        errs.push(...this.errorsToRaw(api, depParse.errors, depParse.sourceMap, true));
      }
      if (errs.length > 0) return errs;

      const phase3 = api.parsePhase3importAndNameResolution(phase2);
      const phase4 = api.parsePhase4toposort(phase3);
      if (phase4.errors.length > 0) return this.errorsToRaw(api, phase4.errors, phase4.sourceMap);

      const [analysisErrors] = api.analyzeModules(phase4.table, phase4.modules);
      return this.errorsToRaw(api, analysisErrors, phase4.sourceMap);
    }
  }

  private errorsToRaw(
    api: QuintApi,
    errors: readonly QuintErrorLike[],
    sourceMap: Map<bigint, QuintLoc>,
    parseStage = false,
  ): RawDiag[] {
    return errors.map((err) => {
      const id = err.trace?.[0] ?? err.reference;
      const loc = id === undefined ? undefined : sourceMap.get(id);
      let message: string;
      try {
        message = api.quintErrorToString(err);
      } catch {
        message = `[${err.code}] ${err.message}`;
      }
      return {
        file: loc ? normalizeMirrorPath(loc.source) : null,
        line0: loc?.start.line ?? 0,
        col0: loc?.start.col ?? 0,
        message: message.trim(),
        suggestion: fixToSuggestion(err.data?.fix),
        // Parse-stage errors other than import resolution (QNT013/QNT408) are syntax errors.
        syntax: parseStage && err.code !== "QNT013" && err.code !== "QNT408",
      };
    });
  }

  // ----- CLI fallback backend ---------------------------------------------------------------

  private cliCommand(): string[] | null {
    if (this.options.quintCli && this.options.quintCli.length > 0) return this.options.quintCli;
    const api = this.loadApi();
    if (api?.cliPath) return [process.execPath, api.cliPath];
    const probe = spawnSync("quint", ["--version"], { encoding: "utf8", timeout: 30_000 });
    return probe.status === 0 ? ["quint"] : null;
  }

  private syncDiskMirror(): string {
    if (!this.diskMirror) {
      const configured = this.options.mirrorDir;
      const dir = configured ?? fs.mkdtempSync(path.join(os.tmpdir(), "sace-quint-check-"));
      fs.mkdirSync(dir, { recursive: true });
      this.diskMirror = { dir, owned: configured === undefined, written: new Map() };
    }
    const dm = this.diskMirror;
    for (const [p, f] of this.files) {
      if (dm.written.get(p) === f.version) continue;
      const abs = path.join(dm.dir, p);
      fs.mkdirSync(path.dirname(abs), { recursive: true });
      fs.writeFileSync(abs, f.text);
      dm.written.set(p, f.version);
    }
    for (const p of Array.from(dm.written.keys())) {
      if (this.files.has(p)) continue;
      fs.rmSync(path.join(dm.dir, p), { force: true });
      dm.written.delete(p);
    }
    return dm.dir;
  }

  private checkEntryCli(entry: string): EntryResult {
    const deps = new Map<string, number>([[entry, this.files.get(entry)?.version ?? -1]]);
    const result = (diags: RawDiag[]): EntryResult => ({ deps, diags, generation: this.generation });
    if (!this.files.has(entry)) {
      return result([{ file: null, line0: 0, col0: 0, message: `file not in check mirror: ${entry}`, suggestion: null, syntax: false }]);
    }
    const cmd = this.cliCommand();
    if (!cmd) throw new Error("quint CLI unavailable");
    const dir = this.syncDiskMirror();
    const outFile = path.join(dir, ".sace-quint-out.json");
    fs.rmSync(outFile, { force: true });
    const proc = spawnSync(cmd[0], [...cmd.slice(1), "typecheck", "--out", outFile, path.join(dir, entry)], {
      cwd: dir,
      encoding: "utf8",
      timeout: this.options.cliTimeoutMs ?? 60_000,
    });
    if (!fs.existsSync(outFile)) {
      const why = proc.error?.message ?? (proc.stderr || proc.stdout || `exit ${String(proc.status)}`);
      return result([{ file: entry, line0: 0, col0: 0, message: `quint typecheck failed: ${why.trim()}`, suggestion: null, syntax: false }]);
    }
    let parsed: { stage?: string; errors?: Array<{ explanation?: string; locs?: QuintLoc[] }> };
    try {
      parsed = JSON.parse(fs.readFileSync(outFile, "utf8")) as typeof parsed;
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      return result([{ file: entry, line0: 0, col0: 0, message: `unreadable quint output: ${msg}`, suggestion: null, syntax: false }]);
    }
    const diags: RawDiag[] = (parsed.errors ?? []).map((err) => {
      const loc = err.locs?.[0];
      let file: string | null = null;
      if (loc) {
        const rel = path.relative(dir, path.resolve(dir, loc.source));
        file = rel.startsWith("..") || path.isAbsolute(rel) ? null : normalizeMirrorPath(rel);
      }
      return {
        file,
        line0: loc?.start.line ?? 0,
        col0: loc?.start.col ?? 0,
        message: (err.explanation ?? "quint error").trim(),
        suggestion: null,
        syntax: parsed.stage === "parsing" && !/\[QNT(013|404|408)\]/.test(err.explanation ?? ""),
      };
    });
    return result(diags);
  }
}

// ---------------------------------------------------------------------------------------------
// `validate_scoped` (wire method)
// ---------------------------------------------------------------------------------------------

/**
 * Bring `mirror` in line with `snapshot`: (re)project every `quint` container, and drop mirror
 * files the snapshot no longer has. Returns the containers whose projection failed, keyed by
 * container id; their (stale) mirror files are dropped as well.
 */
export function syncMirrorWithSnapshot(mirror: QuintCheckMirror, snapshot: Snapshot): Map<string, string> {
  const keep = new Set<string>();
  const failed = new Map<string, string>();
  for (const cid of Object.keys(snapshot.containers).sort()) {
    const ctr = snapshot.containers[cid];
    if (ctr === undefined || (ctr.language !== "" && ctr.language !== "quint")) continue;
    try {
      const projected = projectQuintContainer(snapshot, cid);
      mirror.applyProjection(projected);
      for (const p of Object.keys(projected.files)) keep.add(normalizeMirrorPath(p));
    } catch (err) {
      failed.set(cid, err instanceof Error ? err.message : String(err));
    }
  }
  for (const p of mirror.paths()) if (!keep.has(p)) mirror.removeFile(p);
  return failed;
}

let sharedMirror: QuintCheckMirror | null = null;

/** The sidecar's persistent mirror (created on first use, disposed at process exit). */
export function sharedCheckMirror(): QuintCheckMirror {
  if (sharedMirror === null) {
    const mirror = new QuintCheckMirror();
    sharedMirror = mirror;
    process.once("exit", () => mirror.dispose());
  }
  return sharedMirror;
}

/**
 * `validate_scoped`: sync the persistent mirror with the (overlay) snapshot, then type/effect/mode
 * check every projected file that holds one of `toCheck`, reporting diagnostics attributed to those
 * symbols (plus generated-region diagnostics in the checked files). Empty means valid. A container
 * that cannot be projected fails every `toCheck` symbol it holds.
 */
export function validateScoped(
  snapshot: Snapshot,
  toCheck: string[],
  mirror: QuintCheckMirror = sharedCheckMirror(),
): Diagnostic[] {
  const failed = syncMirrorWithSnapshot(mirror, snapshot);
  const out: Diagnostic[] = [];
  for (const id of toCheck) {
    const sv = snapshot.symbols[id];
    const why = sv === undefined ? undefined : failed.get(sv.container_id);
    if (why !== undefined) out.push({ symbol_id: id, line: 1, message: `cannot project container: ${why}`, suggestion: null });
  }
  out.push(...mirror.checkSymbols(toCheck));
  return out;
}

/**
 * Run `fn` with `console.log/info/debug` diverted away from stdout: Quint's parser logs
 * `[DEBUG] ...` lines during error recovery, which would corrupt a stdio JSON-RPC sidecar.
 * `log`/`info` are redirected to stderr; `debug` is dropped.
 */
export function withQuietStdout<T>(fn: () => T): T {
  const saved = { log: console.log, info: console.info, debug: console.debug };
  const toStderr = (...args: unknown[]): void => console.error(...args);
  console.log = toStderr;
  console.info = toStderr;
  console.debug = (): void => {};
  try {
    return fn();
  } finally {
    console.log = saved.log;
    console.info = saved.info;
    console.debug = saved.debug;
  }
}

function isAsciiSpace(b: number): boolean {
  return b === 0x0a || b === 0x0d || b === 0x20 || b === 0x09;
}

function sameMap(a: readonly SymbolMapEntry[], b: readonly SymbolMapEntry[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      x.start_byte !== y.start_byte ||
      x.end_byte !== y.end_byte ||
      x.symbol_id !== y.symbol_id ||
      x.line_offset !== y.line_offset
    ) {
      return false;
    }
  }
  return true;
}

function fixToSuggestion(fix: { kind: string; original: string; replacement: string } | undefined): string | null {
  if (!fix || fix.kind !== "replace") return null;
  return `replace \`${fix.original}\` with \`${fix.replacement}\``;
}
