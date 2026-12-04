// Shared payload and UI types for the embedded SACE status dashboard.
// Field names mirror the JSON served by `/v1/status`, `/v1/repos/{repo}/...` and the SSE event stream.

export type TabName = "graph" | "merge" | "activity" | "policy" | "server";

export type TelemetryWindow = "15m" | "1h" | "24h" | "7d" | "all";

export type Tone = "good" | "warn" | "bad" | "";

export type HistorySource = "combined" | "sace" | "git";

export interface CommitEntry {
  commit_id: string;
  kind?: string;
  git?: boolean;
  sha?: string;
  message?: string;
  summary?: string;
  subject?: string;
  parents?: string[];
  timestamp_ms?: number;
  timestamp?: number;
  agent_id?: string;
  agent?: string;
  author?: string;
  author_name?: string;
  host?: string;
  machine?: string;
  hostname?: string;
  branch?: string;
  branch_name?: string;
  changed_symbols?: number;
  symbol_count?: number;
  files_changed?: number;
  is_merge?: boolean;
  refs?: string[];
  repo_id?: string;
}

/** A `commit` event from `/v1/repos/{repo}/events` (SSE). */
export interface LiveCommitEvent {
  commit_id?: string;
  repo_id?: string;
  agent_id?: string;
  branch?: string;
  message?: string;
  changed_symbols?: unknown[];
}

export interface BranchInfo {
  name: string;
  commit_id?: string;
  sha?: string;
  oid?: string;
  target?: string;
  is_default?: boolean;
  is_protected?: boolean;
  is_tracking?: boolean;
  is_backup?: boolean;
  synthetic?: boolean;
  merged?: boolean;
  merged_into?: string;
  last_agent_id?: string;
  last_commit_ms?: number;
  commits_ahead?: number;
  symbols_added?: number;
  symbols_modified?: number;
  symbols_removed?: number;
}

export interface MergedBranch {
  id?: string;
  name?: string;
  branch?: string;
  commit_id?: string;
  head_commit_id?: string;
  source_tip?: string;
  tip?: string;
  into?: string;
  merged_into?: string;
  target_branch?: string;
}

export type GitSyncState = "up_to_date" | "ahead" | "behind" | "diverged" | "conflict" | string;

export interface GitSyncStatus {
  state?: GitSyncState;
  ahead?: number | null;
  behind?: number | null;
  conflicts?: number;
  /** The resolved `[bridges.git]` remote, branch and SACE tracking ref (issue 194). */
  remote?: string;
  branch?: string;
  tracking_ref?: string;
  config_error?: string;
  last_synced_at_ms?: number | null;
  last_synced_git_sha?: string | null;
  auto_sync_interval_seconds?: number | null;
  auto_sync_last_attempt_ms?: number | null;
  auto_sync_outcome?: string | null;
}

export interface AdapterStatus {
  language?: string;
  health?: string;
}

export interface RepoStatus {
  repo_id: string;
  branches?: BranchInfo[];
  recent_commits?: CommitEntry[];
  commits?: CommitEntry[];
  merged_branches?: MergedBranch[];
  last_commit?: CommitEntry | null;
  git_sync?: GitSyncStatus | null;
  active_agents?: string[];
  active_leases?: number;
  agent_hosts?: Record<string, string>;
  adapters?: AdapterStatus[];
  symbol_count?: number | null;
  container_count?: number | null;
  merges_count?: number;
  db_bytes?: number | null;
  wal_bytes?: number | null;
  db_health?: string;
  commit_count?: number;
  policy?: RepoPolicySummary | null;
}

export interface ToolTelemetry {
  tool: string;
  calls?: number;
  estimated_tokens?: number;
  p50_ms?: number | null;
}

export interface AgentTelemetry {
  agent: string;
  calls?: number;
  sessions?: number;
  estimated_tokens?: number;
  avg_calls_per_session?: number | null;
  p50_ms?: number | null;
  last_seen_ms?: number | null;
}

export interface TelemetryBucket {
  ts_ms?: number;
  start_ms?: number;
  bucket_ms?: number;
  calls?: number;
  estimated_tokens?: number;
  tokens?: number;
}

export interface TelemetrySummary {
  window?: string;
  calls?: number;
  estimated_tokens?: number;
  p50_ms?: number | null;
  p95_ms?: number | null;
  since_ms?: number | null;
  until_ms?: number | null;
  session_count?: number | null;
  agent_count?: number | null;
  identity_count?: number | null;
  avg_calls_per_session?: number | null;
  avg_tokens_per_session?: number | null;
  calls_per_commit?: number | null;
  tools?: ToolTelemetry[];
  agents?: AgentTelemetry[];
  buckets?: TelemetryBucket[];
}

export interface RecentClient {
  agent_id?: string;
  label?: string;
  session_id?: string;
  host?: string;
  ip?: string;
  calls?: number;
  last_seen_ms?: number;
}

export interface ConnectedMachine {
  host?: string;
  ips?: string[];
  agents?: string[];
  agent_count?: number;
  calls?: number;
  last_seen_ms?: number;
}

export interface StatusPayload {
  health?: string;
  sampled_at_ms: number;
  uptime_seconds?: number;
  repos: RepoStatus[];
  recent_clients?: RecentClient[];
  auth_summary?: AuthSummary | null;
  connected_machines?: ConnectedMachine[];
  telemetry?: TelemetrySummary;
  coordination?: {
    unique_sessions: number;
    ttfc_p50_ms: number | null;
    clean_rebase_rate: number | null;
    sibling_reuse_rate: number | null;
    written_symbols_p50: number | null;
    sgp_calls: number;
    sgp_first_try_valid_rate: number | null;
    auto_rebase_saves: number;
    seam_smell_rate: number | null;
    in_flight_overlap_warnings: number;
  };
  memory_budget?: MemoryBudget;
  process?: ProcessStatus;
  server?: ServerMemory;
  transactions?: TransactionStatus;
  commits?: { total?: number };
  compiler?: CompilerStatus;
}

export interface TransactionStatus {
  active?: number | null;
  leases?: number | null;
  complete?: boolean;
}

export interface ProcessStatus {
  rss_bytes?: number | null;
  cpu_micros_total?: number | null;
}

export interface AdapterGroup {
  name?: string;
  label?: string;
  command?: string;
  count?: number;
  process_count?: number;
  procs?: number;
  rss_bytes?: number | null;
  rss_mib?: number | null;
}

export interface ServerMemory {
  total_rss_bytes?: number | null;
  server_rss_bytes?: number | null;
  adapters_rss_bytes?: number | null;
  adapter_process_count?: number | null;
  adapter_groups?: AdapterGroup[];
  warm_adapters?: number | null;
}

export interface CompilerStatus {
  active_workers?: number;
  worker_capacity?: number;
  queue_depth?: number;
}

export interface MemoryLane {
  name?: string;
  admitted?: number;
  rejected?: number;
}

export interface MemoryBudget {
  pressure?: "green" | "yellow" | "red" | string;
  used_mib?: number | null;
  limit_mib?: number | null;
  lanes?: MemoryLane[];
}

export interface BlobStoreStatus {
  backend?: string;
  kind?: string;
  type?: string;
  chunk_size_bytes?: number;
  s3_bucket?: string | null;
  bucket?: string | null;
  error?: string | null;
}

export interface UploadSession {
  upload_id?: string;
  id?: string;
  chunk_size_bytes?: number;
}

/** A highlighted `[start, end)` character range, either as a tuple or an object. */
export type RawRange = [number, number] | { start?: number; end?: number };

/** One diff line as served: a unified-diff string or a structured row with legacy aliases. */
export type RawDiffLine = string | {
  type?: string;
  kind?: string;
  op?: string;
  tag?: string;
  text?: string;
  content?: string;
  line?: string;
  old?: number;
  old_line?: number;
  old_no?: number;
  old_lineno?: number;
  new?: number;
  new_line?: number;
  new_no?: number;
  new_lineno?: number;
  count?: number;
  skipped?: number;
  lines?: number;
  highlights?: RawRange[];
  hl?: RawRange[];
};

/** Anything that can carry its own line diff (symbols, callers, file rows). */
export interface DiffSource {
  diff_lines?: RawDiffLine[];
  lines?: RawDiffLine[];
  diff?: string;
  old_source?: string;
  new_source?: string;
  before?: string;
  after?: string;
}

export interface DiffCaller extends DiffSource {
  id?: string;
  symbol_id?: string;
  name?: string;
  display_name?: string;
  path?: string;
}

export type CallerRef = string | DiffCaller;

/** Refactor metadata attached to a moved / renamed / extracted symbol (legacy aliases included). */
export interface MoveInfo {
  kind?: string;
  related_symbol_id?: string;
  from_path?: string;
  old_path?: string;
  from_container?: string;
  from?: string;
  to_path?: string;
  new_path?: string;
  to_container?: string;
  to?: string;
  old_name?: string;
  from_name?: string;
  new_name?: string;
  to_name?: string;
  lines_removed?: number;
  removed?: number;
  caller_delta?: number;
  lines_added?: number;
  added?: number;
  helper_delta?: number;
  caller?: string;
  source_symbol?: string;
  from_symbol?: string;
  helper?: string;
  target_symbol?: string;
  to_symbol?: string;
  from_scope?: string;
  old_scope?: string;
  to_scope?: string;
  new_scope?: string;
  from_visibility?: string;
  old_visibility?: string;
  to_visibility?: string;
  new_visibility?: string;
  old_rank?: number;
  from_rank?: number;
  new_rank?: number;
  to_rank?: number;
  body_edits?: number;
}

export type ChangeCategory = "api" | "contract" | "moves" | "adapted" | "logic" | "ui" | "tests" | "chores";

/** One changed symbol (or file-level row / import chore) in a commit or branch diff. */
export interface DiffEntry extends DiffSource {
  symbol_id?: string;
  id?: string;
  name?: string;
  display_name?: string;
  kind?: string;
  path?: string;
  old_path?: string;
  status?: string;
  container_path?: string;
  conflict?: boolean;
  conflicted?: boolean;
  category?: string;
  change_category?: string;
  ui_cat?: ChangeCategory;
  is_public?: boolean;
  public_api?: boolean;
  visibility?: string;
  new_visibility?: string;
  contract_changed?: boolean;
  old_signature?: string;
  new_signature?: string;
  move?: MoveInfo;
  move_info?: MoveInfo;
  move_kind?: string;
  refactor_kind?: string;
  paired_symbol_id?: string;
  callers?: CallerRef[];
  adapted_callers?: CallerRef[];
  unchanged_callers?: CallerRef[];
  untouched_callers?: CallerRef[];
  caller_count?: number;
}

/** A file-level change from a Git (or file-only) diff. */
export interface DiffFile extends DiffSource {
  path?: string;
  new_path?: string;
  old_path?: string;
  previous_path?: string;
  status?: string;
  category?: string;
  patch?: string;
  symbols?: DiffEntry[];
  move_info?: MoveInfo;
}

/** A file in the refactor topology strip: a bare path or a path with edit statistics. */
export type TopologyFile = string | {
  path?: string;
  file?: string;
  from?: string;
  to?: string;
  edited?: number;
  edits?: number;
  edited_symbols?: number;
  body_edits?: number;
  identical?: boolean;
  status?: string;
  symbols?: number | unknown[];
  symbol_count?: number;
};

export interface FileSplit {
  source?: TopologyFile;
  from?: TopologyFile;
  path?: TopologyFile;
  targets?: TopologyFile[];
  to?: TopologyFile[];
  into?: TopologyFile[];
}

export interface FileMerge {
  sources?: TopologyFile[];
  from?: TopologyFile[];
  target?: TopologyFile;
  to?: TopologyFile;
  into?: TopologyFile;
  path?: TopologyFile;
}

export interface FileRelocation {
  from_path?: string;
  from?: string;
  old_path?: string;
  to_path?: string;
  to?: string;
  new_path?: string;
  body_edits?: number;
  edits?: number;
  symbols?: number;
  symbol_count?: number;
}

export interface Refactors {
  file_splits?: FileSplit[];
  splits?: FileSplit[];
  file_merges?: FileMerge[];
  merges?: FileMerge[];
  file_relocations?: FileRelocation[];
  relocations?: FileRelocation[];
  file_moves?: FileRelocation[];
}

export interface ImpactSummary {
  callers_impacted?: number;
  symbols_added?: number;
  symbols_modified?: number;
  symbols_removed?: number;
  mvcc_clean?: boolean;
  callers_verified?: number;
  broken_refs?: number;
}

/** Reply of `/commits/{id}/diff`, `/git/commits/{sha}/diff` and `/branches/diff`. */
export interface DiffPayload extends ImpactSummary {
  commit_id?: string;
  agent_id?: string;
  agent?: string;
  host?: string;
  timestamp_ms?: number;
  message?: string;
  summary?: string;
  branch?: string;
  truncated?: boolean;
  total_changes?: number;
  conflict_count?: number;
  conflicts?: DiffEntry[] | number;
  changes?: DiffEntry[];
  symbols?: DiffEntry[];
  files?: DiffFile[];
  imports?: DiffEntry[];
  refactors?: Refactors;
  impact?: ImpactSummary;
  impact_summary?: ImpactSummary;
  result?: DiffPayload;
}

export interface DashboardHooks {
  renderWorkbench?: (status: StatusPayload | undefined, repo: RepoStatus | undefined, tab: TabName) => void;
  renderGraph?: (repo: RepoStatus | undefined) => void;
  renderFeed?: (repo: RepoStatus | undefined) => void;
  renderServer?: (status: StatusPayload, cpu: number | null) => void;
  closeInspector?: () => void;
  onLiveCommit?: (commit: CommitEntry, repo: RepoStatus | undefined) => void;
  openAddDialog?: () => void;
}

// Browser APIs the dashboard feature-detects that are not (yet) in TypeScript's DOM lib.
declare global {
  interface Window {
    /** File System Access API (Chromium); callers feature-detect with `typeof` before use. */
    showDirectoryPicker(options?: { mode?: "read" | "readwrite" }): Promise<FileSystemDirectoryHandle>;
  }

  interface FileSystemDirectoryHandle {
    values(): AsyncIterableIterator<FileSystemFileHandle | FileSystemDirectoryHandle>;
  }
}

export type RepoPolicyRule =
  | { id: string; kind: "forbid_import"; from: string[]; to: string[] }
  | { id: string; kind: "forbid_pattern"; paths: string[]; exclude: string[]; patterns: string[] };

export interface RepoPolicySummary {
  has_policy: boolean;
  protected_paths: string[];
  deny_delete_symbol_kinds: string[];
  deny_test_weakening: boolean;
  rules: RepoPolicyRule[];
}

export interface AuthSummary {
  caller_agent_id: string;
  caller_role: string;
  active_tokens_count: number;
  tokens: {
    agent_id: string;
    role: string;
    repos: string[];
    allowed_paths: string[];
    denied_paths: string[];
  }[];
}

export interface ExportPrPayload {
  ref?: string;
  title?: string;
  branch_prefix?: string;
  draft: boolean;
  stack: boolean;
  dry_run: boolean;
  push: boolean;
  open_pr: boolean;
}

export interface ExportedPrSlice {
  branch: string;
  base_branch: string;
  git_sha: string;
  symbols: string[];
  files_written: string[];
  files_deleted: string[];
  compare_url?: string | null;
  pr_url?: string | null;
  instructions?: string | null;
}

export interface ExportPrReport {
  base_git_sha: string;
  base_commit_id: string;
  target_commit_id: string;
  dry_run: boolean;
  pushed: boolean;
  receipts_recorded: number;
  slices: ExportedPrSlice[];
}

export interface ExportPrReply {
  ok?: boolean;
  repo?: string;
  report?: ExportPrReport;
}
