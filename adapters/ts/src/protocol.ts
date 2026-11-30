/**
 * Language-agnostic stdio JSON-RPC protocol for any SACE LanguageAdapter sidecar (spec §3.1).
 *
 * Matches `crates/sace-model/src/lib.rs` and `crates/sace-engine/src/adapter.rs` wire types 1:1.
 */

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
  | "rename_symbol_body";

export interface AdapterRequest {
  id: number;
  method: AdapterMethod;
  params: Record<string, unknown>;
}

export interface AdapterResponse {
  id: number;
  ok: boolean;
  result?: unknown;
  error?: string;
}

