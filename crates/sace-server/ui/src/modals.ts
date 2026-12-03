import { authHeaders, branchColor, byId, currentRepo, getLatestStatus, poll, relTime, setRepo, setTab } from "./core.js";
import { openBranchDiff } from "./inspector.js";
import type { BlobStoreStatus, BranchInfo, ExportPrPayload, ExportPrReply, ExportPrReport, ExportedPrSlice, UploadSession } from "./types.js";

type MessageTone = "info" | "good" | "bad";

type AddMode = "git" | "folder";

type ResolveStrategy = "use_git" | "keep_sace";

interface FolderFile {
  file: File;
  path: string;
}

/** Pre-flight result for one picked / dropped folder: only metadata, never file bytes. */
interface FolderScan {
  name: string;
  files: FolderFile[];
  bytes: number;
  skipped: number;
  skippedBytes: number;
  skippedDirs: number;
  manifests: number;
  blocked: boolean;
}

interface UploadStats {
  files: number;
  totalFiles: number;
  bytes: number;
  totalBytes: number;
  started: number;
}

interface BlobStatusReply extends BlobStoreStatus {
  blobs?: BlobStoreStatus;
  blob_store?: BlobStoreStatus;
  store?: BlobStoreStatus;
}

interface ImportStatusReply {
  import?: { state?: string; phase?: string; error?: string };
}

interface ResolveReply {
  backup_ref?: string;
}

interface ErrorReply {
  error?: { message?: string };
}

interface CreateRepoPayload {
  repo_id: string;
  import: boolean;
  async_import: boolean;
  auto_sync_secs?: number;
  git_url?: string;
  git_token?: string;
  repo_root?: string;
}

type FolderWalk = (folder: FolderScan, isCurrent: () => boolean) => Promise<void>;

interface DialogOpeners {
  openAdd?: () => void;
  openResolve?: () => void;
  openBranches?: () => void;
  openExportPr?: (branchName?: string) => void;
}

class HttpError extends Error {
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

function on<K extends keyof HTMLElementEventMap>(
  id: string, event: K, listener: (event: HTMLElementEventMap[K]) => void,
): void {
  byId(id)?.addEventListener(event, listener);
}

const repoPath = (id: string): string => "/v1/repos/" + encodeURIComponent(id);

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function textElement<K extends keyof HTMLElementTagNameMap>(
  tag: K, value: string, className?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.textContent = value;
  if (className) node.className = className;
  return node;
}

function setMessage(node: HTMLElement, message: string, tone?: MessageTone): void {
  node.textContent = message;
  node.hidden = !message;
  if (tone) node.dataset.tone = tone;
}

function httpError(response: Response, data: ErrorReply | null): HttpError {
  const fallback = response.status === 429
    ? "Too many requests. Try again later."
    : "Server returned HTTP " + response.status + ".";
  return new HttpError(data?.error?.message || fallback, response.status);
}

async function readJson<T>(response: Response): Promise<T | null> {
  return await response.json().catch(() => null) as T | null;
}

type ModalRetryNotice = (delayMs: number | null) => void;

function modalRetryDelay(header: string | null, retries: number): number {
  const value = header?.trim() ?? "";
  if (/^\d+$/.test(value)) return Number(value) * 1000;
  if (/^[A-Za-z]{3}/.test(value)) {
    const retryAt = Date.parse(value);
    if (Number.isFinite(retryAt)) return Math.max(0, retryAt - Date.now());
  }
  return 1000 * 2 ** retries;
}

function waitForModalRetry(delayMs: number, signal?: AbortSignal | null): Promise<void> {
  return new Promise((resolve, reject) => {
    signal?.throwIfAborted();
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", abort);
      resolve();
    }, delayMs);
    function abort(): void {
      clearTimeout(timer);
      reject(signal?.reason);
    }
    signal?.addEventListener("abort", abort, { once: true });
  });
}

function modalRetryMessage(delayMs: number): string {
  const seconds = Math.ceil(delayMs / 1000);
  return seconds > 0
    ? "Server is busy. Retrying in " + seconds + "s…"
    : "Server is busy. Retrying…";
}

async function fetchModal(path: string, init: RequestInit, onRetry?: ModalRetryNotice): Promise<Response> {
  const maxRetries = 3;
  const maxWaitMs = 15_000;
  for (let retries = 0; ; retries += 1) {
    const response = await fetch(path, init);
    if (response.status !== 429 || retries === maxRetries) return response;

    const delayMs = modalRetryDelay(response.headers.get("Retry-After"), retries);
    // Leave longer server-directed waits to the user instead of retrying before the deadline.
    if (delayMs > maxWaitMs) return response;
    void response.body?.cancel().catch(() => {});
    onRetry?.(delayMs);
    try {
      await waitForModalRetry(delayMs, init.signal);
    } finally {
      onRetry?.(null);
    }
  }
}

async function request<T>(
  path: string, method = "GET", payload?: object, signal?: AbortSignal, onRetry?: ModalRetryNotice,
): Promise<T> {
  const headers: Record<string, string> = { ...authHeaders() };
  if (payload) headers["Content-Type"] = "application/json";
  const response = await fetchModal(path, {
    method, headers, body: payload && JSON.stringify(payload), cache: "no-store", redirect: "error", signal: signal ?? null
  }, onRetry);
  const data = await readJson<T & ErrorReply>(response);
  if (!response.ok) throw httpError(response, data);
  return data ?? ({} as T);
}

// Sends one raw binary slice: no base64, no JSON wrapper, only the bytes of this chunk in memory.
async function putChunk(path: string, body: Blob, signal: AbortSignal, onRetry: ModalRetryNotice): Promise<void> {
  const response = await fetchModal(path, {
    method: "PUT",
    headers: { ...authHeaders(), "Content-Type": "application/octet-stream" },
    body, cache: "no-store", redirect: "error", signal
  }, onRetry);
  if (!response.ok) throw httpError(response, await readJson<ErrorReply>(response));
}

// Pre-flight filter: only regenerable, VCS and dependency folders are skipped, decided from
// path metadata before any file bytes are read. Every real repository file is uploaded.
const skippedParts = new Set([
  ".git", "node_modules", "target", "dist", "build", "out", ".next", ".nuxt", ".turbo", ".venv",
  "venv", "env", "__pycache__", ".pytest_cache", ".mypy_cache", ".cache", "vendor", "Pods",
  "DerivedData", ".gradle", ".terraform", ".cargo", ".idea", ".vscode", "coverage", ".sace",
  ".DS_Store"
]);

// A folder containing any of these gets "Sync dependencies after import" checked.
const manifestNames = new Set([
  "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "Cargo.toml",
  "Cargo.lock", "pyproject.toml", "poetry.lock", "uv.lock", "requirements.txt", "composer.json",
  "composer.lock", "go.mod", "Gemfile"
]);

const mib = 1024 * 1024;

const gib = 1024 * mib;

// Safety guard matching the server streaming limit; beyond it use the Git URL tab or the CLI.
const maxUploadBytes = 10 * gib;

const maxUploadFiles = 200000;

// Used when the server does not announce its chunk size.
const defaultChunkBytes = 5 * mib;

// Files streamed in parallel; each file sends its chunks sequentially.
const fileConcurrency = 4;

function formatCount(count: number): string {
  return count.toLocaleString("en-US");
}

function formatBytes(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return (unit ? value.toFixed(1) : String(value)) + " " + units[unit];
}

function countNoun(count: number, noun: string): string {
  return formatCount(count) + " " + noun + (count === 1 ? "" : "s");
}

function formatChunk(bytes: number): string {
  return Number.isInteger(bytes / mib) ? bytes / mib + " MiB" : formatBytes(bytes);
}

function isSkippedPath(path: string): boolean {
  return path.split("/").some(part => skippedParts.has(part));
}

function addFile(folder: FolderScan, file: File, path: string): void {
  if (!path || isSkippedPath(path)) {
    folder.skipped += 1;
    folder.skippedBytes += file.size;
    return;
  }
  folder.files.push({ file, path });
  folder.bytes += file.size;
  if (manifestNames.has(path.slice(path.lastIndexOf("/") + 1))) folder.manifests += 1;
}

// Walks a File System Access directory handle, pruning skipped folders before descending,
// so a multi-gigabyte node_modules or target folder is never enumerated.
async function readHandle(
  folder: FolderScan, handle: FileSystemDirectoryHandle, prefix: string, isCurrent: () => boolean,
): Promise<void> {
  for await (const child of handle.values()) {
    if (!isCurrent()) return;
    if (skippedParts.has(child.name)) {
      if (child.kind === "directory") folder.skippedDirs += 1;
      else folder.skipped += 1;
      continue;
    }
    const path = prefix + child.name;
    if (child.kind === "file") addFile(folder, await child.getFile(), path);
    else if (child.kind === "directory") await readHandle(folder, child, path + "/", isCurrent);
  }
}

function readEntries(reader: FileSystemDirectoryReader): Promise<FileSystemEntry[]> {
  return new Promise((resolve, reject) => reader.readEntries(resolve, reject));
}

function isFileEntry(entry: FileSystemEntry): entry is FileSystemFileEntry {
  return entry.isFile;
}

function isDirectoryEntry(entry: FileSystemEntry): entry is FileSystemDirectoryEntry {
  return entry.isDirectory;
}

async function readEntry(folder: FolderScan, entry: FileSystemEntry, prefix = ""): Promise<void> {
  if (skippedParts.has(entry.name)) {
    if (entry.isDirectory) folder.skippedDirs += 1;
    else folder.skipped += 1;
    return;
  }
  const path = prefix + entry.name;
  if (isFileEntry(entry)) {
    const file = await new Promise<File>((resolve, reject) => entry.file(resolve, reject));
    addFile(folder, file, path);
  } else if (isDirectoryEntry(entry)) {
    const reader = entry.createReader();
    for (;;) {
      const batch = await readEntries(reader);
      if (!batch.length) break;
      for (const child of batch) await readEntry(folder, child, path + "/");
    }
  }
}

function slug(raw: string | null | undefined): string {
  return (raw || "").toLowerCase().replace(/\.git$/, "").replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^[.-]+|-+$/g, "").slice(0, 64);
}

// Best-effort description of where uploaded bytes land; empty when the endpoint is unavailable.
async function blobStatusText(): Promise<string> {
  try {
    const data = await request<BlobStatusReply>("/v1/blobs/status");
    const status = data.blobs || data.blob_store || data.store || data;
    const chunk = Number(status.chunk_size_bytes || data.chunk_size_bytes) || defaultChunkBytes;
    const backend = String(status.backend || status.kind || status.type || "").toLowerCase();
    const bucket = status.bucket || status.s3_bucket;
    const size = " in " + formatChunk(chunk) + " chunks";
    if (bucket) return "Streaming to S3 bucket \"" + bucket + "\"" + size;
    if (backend === "s3") return "Streaming to S3" + size;
    return "Streaming to local blob store" + size;
  } catch {
    return "";
  }
}

async function copyText(text: string, host: HTMLElement): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    Object.assign(area.style, { position: "fixed", opacity: "0", pointerEvents: "none" });
    host.append(area);
    area.select();
    let copied = false;
    try {
      copied = document.execCommand("copy");
    } catch {
      copied = false;
    }
    area.remove();
    return copied;
  }
}

async function importFinished(repoId: string, progress: (message: string) => void): Promise<void> {
  const deadline = Date.now() + 30 * 60 * 1000;
  while (Date.now() < deadline) {
    try {
      const data = await request<ImportStatusReply>(
        repoPath(repoId) + "/import-status", "GET", undefined, undefined,
        delayMs => progress(delayMs === null ? "Checking import status…" : modalRetryMessage(delayMs)),
      );
      const status = data.import;
      if (status?.state === "succeeded") return;
      if (status?.state === "failed") throw new Error(status.error || "The import failed.");
      if (status?.phase === "importing") progress("Importing into SACE symbol graph…");
    } catch (error) {
      if (!(error instanceof HttpError && error.status === 404)) throw error;
    }
    await new Promise(resolve => setTimeout(resolve, 1200));
  }
  throw new Error("The import is still running. Check the repository list shortly.");
}

function inputValue(id: string): string {
  return byId<HTMLInputElement>(id)?.value.trim() ?? "";
}

function initAdd(): void {
  const dialog = byId<HTMLDialogElement>("add-dialog");
  const summary = byId("folder-summary");
  const submit = byId<HTMLButtonElement>("add-submit");
  if (!dialog || !summary || !submit) return;
  const form = byId<HTMLFormElement>("add-form") ?? dialog.querySelector("form");
  const input = byId<HTMLInputElement>("folder-input");
  const banner = byId("add-status");
  const syncDeps = byId<HTMLInputElement>("folder-sync-deps");
  const syncDepsRow = syncDeps?.closest("label");
  if (syncDeps && syncDepsRow) {
    Object.assign(syncDepsRow.style, {
      display: "flex", gap: "8px", alignItems: "flex-start", marginTop: "10px", fontSize: "13px",
      cursor: "pointer"
    });
    syncDeps.style.marginTop = "2px";
  }
  summary.classList.add("folder-summary", "count-pill");
  summary.style.backgroundColor = "var(--sace-status-success-surface)";
  summary.style.color = "var(--sace-status-success)";
  const gitTab = byId("add-tab-git");
  if (gitTab) gitTab.textContent = "From Git / GitHub";
  const folderTab = byId("add-tab-folder");
  if (folderTab) folderTab.textContent = "Upload Local Folder";
  const tabs: readonly AddMode[] = ["git", "folder"];
  let mode: AddMode = "git";
  let folder: FolderScan | undefined;
  let customName = false;
  let busy = false;
  let scanning = false;
  let selection = 0;
  let activeUpload: (() => void) | undefined;
  let blobStatusLoaded = false;

  const storeLine = textElement("p", "", "blob-store-status muted");
  storeLine.hidden = true;
  Object.assign(storeLine.style, { margin: "6px 0 0", fontSize: "12px" });
  const limits = byId("folder-limits");
  if (limits) limits.after(storeLine);
  else summary.before(storeLine);

  const preflight = textElement("div", "", "preflight-card");
  preflight.setAttribute("role", "status");
  Object.assign(preflight.style, {
    display: "none", gap: "6px", marginTop: "10px", padding: "10px 12px", borderRadius: "8px",
    border: "1px solid var(--sace-border-subtle)", fontSize: "13px"
  });
  summary.after(preflight);
  const progressBox = textElement("div", "", "upload-progress");
  progressBox.setAttribute("role", "status");
  progressBox.setAttribute("aria-live", "polite");
  Object.assign(progressBox.style, { display: "none", gap: "6px", marginTop: "10px" });
  const progressBar = document.createElement("progress");
  progressBar.max = 1;
  progressBar.value = 0;
  Object.assign(progressBar.style, { width: "100%", accentColor: "var(--sace-accent-primary)" });
  const progressText = textElement("p", "", "upload-progress-text mono");
  progressText.style.margin = "0";
  const cancelUpload = textElement("button", "Cancel upload", "btn btn-quiet");
  cancelUpload.type = "button";
  cancelUpload.style.justifySelf = "start";
  progressBox.append(progressBar, progressText, cancelUpload);
  if (banner) banner.before(progressBox);
  else preflight.after(progressBox);

  function suggestName(): void {
    if (customName) return;
    const raw = mode === "git"
      ? inputValue("add-url").split(/[?\x23]/, 1)[0]?.replace(/\/+$/, "").split(/[/:]/).pop()
      : folder?.name || inputValue("add-root").replace(/[\\/]+$/, "").split(/[\\/]/).pop();
    const id = byId<HTMLInputElement>("add-id");
    if (id) id.value = slug(raw);
  }

  function setMode(next: AddMode): void {
    mode = next;
    for (const tab of tabs) {
      const button = byId("add-tab-" + tab);
      if (!button) continue;
      const active = mode === tab;
      button.setAttribute("aria-selected", String(active));
      button.tabIndex = active ? 0 : -1;
      const panel = byId(button.getAttribute("aria-controls") ?? "");
      if (panel) {
        panel.hidden = !active;
        for (const field of panel.querySelectorAll<HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement>(
          "input, select, textarea")) field.disabled = !active;
      }
    }
    if (banner) setMessage(banner, "");
    if (mode === "folder") refreshBlobStatus();
    suggestName();
  }

  function refreshBlobStatus(): void {
    if (blobStatusLoaded) return;
    blobStatusLoaded = true;
    void blobStatusText().then(text => setMessage(storeLine, text, "info"));
  }

  function updateSubmit(): void {
    if (submit) submit.disabled = busy || (mode === "folder" && (scanning || !!folder?.blocked));
  }

  function setProgress(message: string): void {
    if (banner) setMessage(banner, message, "info");
  }

  function showError(message: string): void {
    if (banner) setMessage(banner, message, "bad");
  }

  function line(text: string, className?: string): HTMLElement {
    const node = textElement("p", text, className);
    node.style.margin = "0";
    return node;
  }

  function ceilingPanel(next: FolderScan): HTMLElement {
    const panel = textElement("div", "", "preflight-warning");
    panel.setAttribute("role", "alert");
    Object.assign(panel.style, {
      display: "grid", gap: "8px", marginTop: "4px", padding: "10px 12px", borderRadius: "8px",
      background: "var(--sace-status-warning-surface)", color: "var(--sace-status-warning)",
      borderInlineStart: "3px solid var(--sace-status-warning)"
    });
    const reason = line("Even after auto-skipping, this folder still has " + countNoun(next.files.length, "source file")
      + " (" + formatBytes(next.bytes) + "). Browser uploads are capped at " + formatCount(maxUploadFiles)
      + " files / " + formatBytes(maxUploadBytes) + " per upload. Use one of these instead:");
    const gitButton = textElement("button", "Clone from Git URL", "btn btn-primary");
    gitButton.type = "button";
    gitButton.style.justifySelf = "start";
    gitButton.addEventListener("click", () => {
      if (busy) return;
      setMode("git");
      updateSubmit();
      byId("add-url")?.focus();
    });
    const command = "sace up /path/to/" + (next.name || "repo");
    const code = textElement("code", command, "mono");
    Object.assign(code.style, {
      padding: "4px 8px", borderRadius: "6px", border: "1px solid var(--sace-border-subtle)",
      userSelect: "all", overflowWrap: "anywhere"
    });
    const copy = textElement("button", "Copy command", "btn btn-quiet");
    copy.type = "button";
    copy.addEventListener("click", async () => {
      const copied = await copyText(command, dialog ?? document.body);
      copy.textContent = copied ? "Copied!" : "Copy failed — select the command";
      setTimeout(() => { copy.textContent = "Copy command"; }, 2000);
    });
    const cli = textElement("div", "", "preflight-cli");
    Object.assign(cli.style, { display: "flex", flexWrap: "wrap", gap: "8px", alignItems: "center" });
    cli.append(code, copy);
    panel.append(textElement("strong", "Too large for a browser upload"), reason, gitButton, cli);
    return panel;
  }

  function renderPreflight(next: FolderScan | undefined): void {
    preflight.replaceChildren();
    if (!next) {
      preflight.style.display = "none";
      return;
    }
    next.blocked = next.files.length > maxUploadFiles || next.bytes > maxUploadBytes;
    const ready = line("Ready to upload: " + countNoun(next.files.length, "file")
      + " (" + formatBytes(next.bytes) + ")", "preflight-ready");
    ready.style.fontWeight = "600";
    let skippedText = "Auto-skipped (regenerable/deps/git): " + countNoun(next.skipped, "file")
      + " (" + formatBytes(next.skippedBytes) + ")";
    if (next.skippedDirs) skippedText += " + " + countNoun(next.skippedDirs, "folder");
    preflight.append(ready, line(skippedText, "preflight-skipped muted"));
    if (next.manifests) {
      preflight.append(line("Found " + countNoun(next.manifests, "dependency manifest")
        + " or lockfile.", "muted"));
    }
    if (next.blocked) preflight.append(ceilingPanel(next));
    preflight.style.display = "grid";
  }

  function chooseFolder(next: FolderScan): void {
    folder = next;
    summary?.classList.add("tone-good");
    if (summary) setMessage(summary, next.name, "good");
    renderPreflight(next);
    if (syncDeps) syncDeps.checked = next.manifests > 0;
    if (banner) setMessage(banner, "");
    suggestName();
    updateSubmit();
  }

  function emptyFolder(name: string): FolderScan {
    return {
      name, files: [], bytes: 0, skipped: 0, skippedBytes: 0, skippedDirs: 0, manifests: 0, blocked: false
    };
  }

  // Shared by the directory picker and drag-and-drop: walks one folder, ignoring stale scans.
  async function scanFolder(name: string, walk: FolderWalk): Promise<void> {
    const currentSelection = ++selection;
    const isCurrent = (): boolean => selection === currentSelection;
    const next = emptyFolder(name);
    scanning = true;
    updateSubmit();
    if (summary) setMessage(summary, "Scanning " + name + "…");
    try {
      await walk(next, isCurrent);
      if (isCurrent()) chooseFolder(next);
    } catch {
      if (isCurrent()) {
        // Never leave the previous folder selected under a failed scan.
        folder = undefined;
        renderPreflight(undefined);
        if (summary) setMessage(summary, "");
        showError("The browser could not read the selected folder.");
      }
    } finally {
      if (isCurrent()) {
        scanning = false;
        updateSubmit();
      }
    }
  }

  async function pickDirectory(): Promise<void> {
    let handle: FileSystemDirectoryHandle;
    try {
      handle = await window.showDirectoryPicker({ mode: "read" });
    } catch (error) {
      const name = error instanceof Error ? error.name : "";
      if (name === "AbortError") return;
      if (name === "SecurityError" || name === "TypeError") {
        input?.click();
        return;
      }
      showError("The browser could not open the folder picker.");
      return;
    }
    if (busy) return;
    await scanFolder(handle.name, (next, isCurrent) => readHandle(next, handle, "", isCurrent));
  }

  function showProgress(visible: boolean): void {
    progressBox.style.display = visible ? "grid" : "none";
    cancelUpload.disabled = false;
  }

  function renderProgress(stats: UploadStats): void {
    const seconds = Math.max((performance.now() - stats.started) / 1000, 0.001);
    progressBar.max = Math.max(stats.totalBytes, 1);
    progressBar.value = stats.bytes;
    progressText.textContent = formatCount(stats.files) + " / " + formatCount(stats.totalFiles) + " files · "
      + (stats.bytes / mib).toFixed(1) + " / " + (stats.totalBytes / mib).toFixed(1) + " MiB · "
      + (stats.bytes / mib / seconds).toFixed(1) + " MiB/s";
  }

  // Streams every file as raw binary slices: a session is opened, up to `fileConcurrency` files
  // stream at once (chunks of one file go in order), then the server assembles and imports.
  async function uploadFolder(upload: FolderScan, repoId: string, interval: number, syncDepsOn: boolean): Promise<void> {
    const controller = new AbortController();
    const signal = controller.signal;
    let cancelled = false;
    activeUpload = () => {
      cancelled = true;
      controller.abort();
    };
    let uploadId: string | undefined;
    let completing = false;
    let waitingRequests = 0;
    const reportUploadRetry: ModalRetryNotice = delayMs => {
      waitingRequests += delayMs === null ? -1 : 1;
      setProgress(waitingRequests > 0 ? "Server is busy. Waiting to retry upload requests…" : "");
    };
    const stats: UploadStats = {
      files: 0, totalFiles: upload.files.length, bytes: 0, totalBytes: upload.bytes, started: performance.now()
    };
    let lastRender = 0;
    const progress = (force: boolean): void => {
      const now = performance.now();
      if (!force && now - lastRender < 100) return;
      lastRender = now;
      renderProgress(stats);
    };
    showProgress(true);
    progress(true);
    try {
      const session = await request<UploadSession>("/v1/repos/uploads", "POST", {
        repo_id: repoId,
        auto_sync_interval_seconds: interval > 0 ? interval : null,
        init_git: true,
        sync_deps: syncDepsOn
      }, signal, reportUploadRetry);
      uploadId = session.upload_id || session.id;
      if (!uploadId) throw new Error("The server did not open an upload session.");
      const chunkSize = Math.max(1, Number(session.chunk_size_bytes) || defaultChunkBytes);
      const base = "/v1/repos/uploads/" + encodeURIComponent(uploadId);

      async function streamFile(entry: FolderFile): Promise<void> {
        const { file, path } = entry;
        const total = file.size;
        let offset = 0;
        // do/while so a 0-byte file still sends one empty final chunk.
        do {
          if (signal.aborted) throw new Error("Upload cancelled.");
          const end = Math.min(offset + chunkSize, total);
          const isFinal = end >= total;
          await putChunk(base + "/files?path=" + encodeURIComponent(path) + "&offset=" + offset
            + "&total=" + total + "&final=" + isFinal, file.slice(offset, end), signal, reportUploadRetry);
          stats.bytes += end - offset;
          offset = end;
          progress(false);
        } while (offset < total);
        stats.files += 1;
        progress(false);
      }

      let nextIndex = 0;
      async function worker(): Promise<void> {
        try {
          while (nextIndex < upload.files.length) {
            const entry = upload.files[nextIndex];
            nextIndex += 1;
            if (entry) await streamFile(entry);
          }
        } catch (error) {
          // Stop sibling streams; the first failure is what Promise.all reports.
          controller.abort();
          throw error;
        }
      }
      const workers = Math.min(fileConcurrency, upload.files.length);
      await Promise.all(Array.from({ length: workers }, () => worker()));

      progress(true);
      completing = true;
      cancelUpload.disabled = true;
      progressText.textContent = "Finalizing upload…";
      await request(base + "/complete", "POST", {}, undefined, reportUploadRetry);
    } catch (error) {
      if (uploadId && !completing) {
        void request("/v1/repos/uploads/" + encodeURIComponent(uploadId), "DELETE").catch(() => {});
      }
      if (cancelled) throw new Error("Upload cancelled. Partial files were discarded on the server.");
      throw error;
    } finally {
      activeUpload = undefined;
      showProgress(false);
    }
  }

  function openAddDialog(): void {
    if (!dialog || dialog.open) return;
    if (!busy) {
      selection += 1;
      form?.reset();
      folder = undefined;
      scanning = false;
      customName = false;
      if (summary) setMessage(summary, "");
      renderPreflight(undefined);
      showProgress(false);
      setProgress("");
      blobStatusLoaded = false;
      setMode("git");
      refreshBlobStatus();
      updateSubmit();
    }
    dialog.showModal();
    if (!busy) byId("add-url")?.focus();
  }

  async function submitAdd(event: Event): Promise<void> {
    event.preventDefault();
    if (busy || (mode === "folder" && scanning)) return;
    const repoId = inputValue("add-id");
    if (!/^[A-Za-z0-9_-][A-Za-z0-9._-]*$/.test(repoId)) {
      showError("Enter a repository name using letters, numbers, dots, dashes or underscores.");
      return;
    }
    const fromGit = mode === "git";
    const gitUrl = inputValue("add-url");
    const tokenInput = byId<HTMLInputElement>("add-git-token");
    const gitToken = tokenInput?.value.trim();
    const root = inputValue("add-root");
    const sync = byId<HTMLInputElement | HTMLSelectElement>("add-interval")?.value ?? "";
    const interval = Number(sync);
    const upload = fromGit ? undefined : folder;
    if (fromGit && (!gitUrl || /\s/.test(gitUrl))) return showError("Enter a Git clone URL.");
    if (!fromGit && !upload && !root) return showError("Choose a folder or enter a server path.");
    if (upload && !upload.files.length) return showError("The selected folder has no eligible files.");
    if (upload?.blocked) {
      return showError("This folder is too large for a browser upload. Clone it from a Git URL or use the sace CLI.");
    }
    if (sync && (!Number.isInteger(interval) || interval < 0 || interval > 86400)) {
      return showError("Enter a sync interval from 1 to 86400 seconds, or choose manual sync.");
    }
    busy = true;
    updateSubmit();
    if (banner) setMessage(banner, "");
    try {
      if (upload) {
        await uploadFolder(upload, repoId, interval, !!syncDeps?.checked);
        setProgress("Importing into SACE symbol graph…");
      } else {
        const payload: CreateRepoPayload = { repo_id: repoId, import: true, async_import: true };
        if (interval > 0) payload.auto_sync_secs = interval;
        if (fromGit) {
          payload.git_url = gitUrl;
          if (gitToken) payload.git_token = gitToken;
        } else {
          payload.repo_root = root;
        }
        const progressMessage = fromGit ? "Cloning from Git…" : "Importing into SACE symbol graph…";
        setProgress(progressMessage);
        await request("/v1/repos", "POST", payload, undefined, delayMs => {
          setProgress(delayMs === null ? progressMessage : modalRetryMessage(delayMs));
        });
        if (tokenInput) tokenInput.value = "";
      }
      await importFinished(repoId, setProgress);
      await poll();
      setRepo(repoId);
      setTab("graph");
      if (dialog?.open) dialog.close();
    } catch (error) {
      setProgress("");
      showError(errorMessage(error));
    } finally {
      busy = false;
      updateSubmit();
    }
  }

  async function dropFolder(event: DragEvent): Promise<void> {
    event.preventDefault();
    if (zone) delete zone.dataset.drag;
    if (busy) return;
    const entries = Array.from(event.dataTransfer?.items ?? [], item => item.webkitGetAsEntry?.())
      .filter((entry): entry is FileSystemEntry => !!entry);
    const root = entries[0];
    if (entries.length !== 1 || !root || !isDirectoryEntry(root)) return showError("Drop one folder to upload.");
    await scanFolder(root.name, async (next, isCurrent) => {
      const reader = root.createReader();
      for (;;) {
        const batch = await readEntries(reader);
        if (!batch.length || !isCurrent()) break;
        for (const entry of batch) await readEntry(next, entry);
      }
    });
  }

  dialogs.openAdd = openAddDialog;
  cancelUpload.addEventListener("click", () => {
    if (!activeUpload) return;
    activeUpload();
    cancelUpload.disabled = true;
    progressText.textContent = "Cancelling upload…";
  });
  for (const tab of tabs) {
    on("add-tab-" + tab, "click", event => {
      event.preventDefault();
      if (!busy) {
        setMode(tab);
        updateSubmit();
      }
    });
    on("add-tab-" + tab, "keydown", event => {
      if (busy || !["ArrowLeft", "ArrowRight"].includes(event.key)) return;
      event.preventDefault();
      const next = tab === "git" ? "folder" : "git";
      setMode(next);
      updateSubmit();
      byId("add-tab-" + next)?.focus();
    });
  }
  on("add-close", "click", event => {
    event.preventDefault();
    dialog.close();
  });
  on("add-id", "input", () => { customName = !!inputValue("add-id"); });
  on("add-url", "input", suggestName);
  on("add-root", "input", suggestName);
  if (form) form.addEventListener("submit", submitAdd);
  if (!form || submit.type !== "submit" || submit.form !== form) on("add-submit", "click", submitAdd);
  on("folder-pick-btn", "click", event => {
    event.preventDefault();
    if (busy) return;
    // Feature-detect synchronously so non-Chromium browsers open the input within the click.
    if (typeof window.showDirectoryPicker === "function") void pickDirectory();
    else input?.click();
  });
  on("folder-input", "change", () => {
    const files = input?.files;
    const first = files?.[0];
    if (busy || !files || !first) return;
    selection += 1;
    scanning = false;
    const next = emptyFolder(first.webkitRelativePath.split("/")[0] || "folder");
    // Metadata only (path + size): no file bytes are read until the user submits.
    for (const file of files) {
      addFile(next, file, file.webkitRelativePath.split("/").slice(1).join("/") || file.name);
    }
    chooseFolder(next);
  });
  const zone = byId("folder-dropzone");
  zone?.addEventListener("dragover", event => {
    event.preventDefault();
    zone.dataset.drag = String(!busy);
    if (event.dataTransfer) event.dataTransfer.dropEffect = busy ? "none" : "copy";
  });
  zone?.addEventListener("dragleave", event => {
    if (!(event.relatedTarget instanceof Node && zone.contains(event.relatedTarget))) delete zone.dataset.drag;
  });
  zone?.addEventListener("drop", event => void dropFolder(event));
}

function initResolve(): void {
  const dialog = byId<HTMLDialogElement>("resolve-dialog");
  const summary = byId("resolve-summary");
  const submit = byId<HTMLButtonElement>("resolve-submit");
  const message = byId("resolve-status");
  const gitOption = byId("resolve-opt-git");
  const saceOption = byId("resolve-opt-sace");
  if (!dialog || !summary || !submit || !message || !gitOption || !saceOption) return;
  message.setAttribute("role", "status");
  const recommended = gitOption instanceof HTMLInputElement ? gitOption.labels?.[0] : undefined;
  recommended?.append(" (Recommended)");
  let repoId: string | undefined;
  let strategy: ResolveStrategy = "use_git";
  let busy = false;

  function select(next: ResolveStrategy): void {
    strategy = next;
    for (const [node, selected] of [[gitOption, next === "use_git"], [saceOption, next === "keep_sace"]] as const) {
      if (!node) continue;
      const radio = node instanceof HTMLInputElement ? node : node.querySelector("input");
      if (radio) radio.checked = selected;
      else node.setAttribute("aria-pressed", String(selected));
      const option = node.closest<HTMLElement>(".resolve-option");
      if (option) option.dataset.selected = String(selected);
    }
  }

  dialogs.openResolve = function openResolveDialog() {
    if (!dialog || !summary || !submit || !message || dialog.open || busy) return;
    const repo = currentRepo();
    const sync = repo?.git_sync;
    if (!repo || !sync || !["conflict", "diverged"].includes(sync.state ?? "")) return;
    repoId = repo.repo_id;
    summary.textContent = (sync.ahead ?? 0) + " ahead · " + (sync.behind ?? 0)
      + " behind origin-main · " + (sync.conflicts ?? 0) + " symbol conflicts";
    select("use_git");
    submit.disabled = false;
    setMessage(message, "");
    dialog.showModal();
  };

  gitOption.addEventListener("click", () => { if (!busy) select("use_git"); });
  saceOption.addEventListener("click", () => { if (!busy) select("keep_sace"); });
  on("resolve-close", "click", event => {
    event.preventDefault();
    dialog.close();
  });

  async function resolveSync(event: Event): Promise<void> {
    event.preventDefault();
    if (!submit || !message || submit.disabled || !repoId) return;
    busy = true;
    submit.disabled = true;
    setMessage(message, "Resolving Git sync…", "info");
    try {
      const result = await request<ResolveReply>(
        repoPath(repoId) + "/git/resolve", "POST", { strategy }, undefined,
        delayMs => setMessage(message, delayMs === null ? "Resolving Git sync…" : modalRetryMessage(delayMs), "info"),
      );
      setMessage(message, "Resolved! Saved backup as " + result.backup_ref, "good");
    } catch (error) {
      setMessage(message, errorMessage(error), "bad");
      submit.disabled = false;
      return;
    } finally {
      busy = false;
    }
    await poll();
  }

  if (submit.type === "submit" && submit.form) submit.form.addEventListener("submit", resolveSync);
  else submit.addEventListener("click", resolveSync);
}

function protection(branch: BranchInfo): string {
  if (branch.is_default || branch.name === "main") return "default";
  if (branch.is_tracking || branch.name === "origin-main") return "Git remote";
  if (branch.is_protected || branch.is_backup || branch.name.startsWith("backup/")) return "backup";
  return "";
}

function initBranches(): void {
  const drawer = byId<HTMLDialogElement>("branches-drawer");
  const list = byId("branches-list");
  const search = byId<HTMLInputElement>("branches-search");
  const bulk = byId<HTMLButtonElement>("branches-bulk-delete");
  const notice = byId("branches-status");
  if (!drawer || !list || !search || !bulk || !notice) return;
  notice.setAttribute("role", "status");
  const checked = new Set<string>();
  let repoId: string | undefined;
  let branches: BranchInfo[] = [];
  let deleting = false;

  function updateBulk(): void {
    if (bulk) bulk.disabled = deleting || !checked.size;
  }

  async function deleteBranches(names: readonly string[]): Promise<void> {
    if (deleting || !repoId || !notice) return;
    const allowed = new Set(branches.filter(branch => !protection(branch)).map(branch => branch.name));
    const targets = names.filter(name => allowed.has(name));
    if (!targets.length) return;
    deleting = true;
    let deleted = 0;
    const failures: string[] = [];
    setMessage(notice, "Deleting branches…", "info");
    renderBranches();
    for (const name of targets) {
      const encoded = name.split("/").map(encodeURIComponent).join("/");
      try {
        await request(
          repoPath(repoId) + "/branches/" + encoded, "DELETE", undefined, undefined,
          delayMs => setMessage(notice, delayMs === null ? "Deleting branches…" : modalRetryMessage(delayMs), "info"),
        );
        branches = branches.filter(branch => branch.name !== name);
        checked.delete(name);
        deleted += 1;
      } catch (error) {
        failures.push(name + " (" + errorMessage(error) + ")");
      }
    }
    deleting = false;
    renderBranches();
    const count = "Deleted " + deleted + (deleted === 1 ? " branch." : " branches.");
    setMessage(notice, failures.length ? count + " Could not delete " + failures.join(", ") + "." : count,
      failures.length ? "bad" : "good");
    await poll();
  }

  function rowButton(label: string, action: () => void): HTMLButtonElement {
    const button = textElement("button", label, "btn btn-quiet");
    button.type = "button";
    button.addEventListener("click", action);
    return button;
  }

  function rowTag(): "li" | "div" {
    return list?.matches("ul, ol") ? "li" : "div";
  }

  function branchRow(branch: BranchInfo): HTMLElement {
    const badge = protection(branch);
    const row = textElement(rowTag(), "", "branch-row");
    const dot = textElement("span", "", "dot branch-dot");
    dot.style.backgroundColor = branchColor(branch.name);
    dot.setAttribute("aria-hidden", "true");
    const name = textElement("code", branch.name, "mono branch-name");
    const sha = textElement("code", branch.commit_id?.slice(0, 7) || "—", "mono branch-sha");
    const pill = textElement("span", badge || (branch.commits_ahead ?? 0) + " ahead", "count-pill branch-pill stat-ahead");
    const stats = textElement("span", "", "branch-stats");
    stats.append(
      textElement("span", "+" + (branch.symbols_added ?? 0), "stat-add"),
      " ", textElement("span", "~" + (branch.symbols_modified ?? 0), "stat-mod"),
      " ", textElement("span", "-" + (branch.symbols_removed ?? 0), "stat-del")
    );
    const activity = textElement("span", (branch.last_agent_id || "Unknown agent")
      + " · " + relTime(branch.last_commit_ms), "branch-meta");
    const actions = textElement("span", "", "branch-actions");
    const diff = rowButton("Diff", () => {
      closeDrawer();
      void openBranchDiff(branch.name);
    });
    diff.setAttribute("aria-label", "Diff " + branch.name);
    actions.append(diff);
    if (badge !== "Git remote" && badge !== "backup") {
      const exportPr = rowButton("Export PR", () => {
        closeDrawer();
        dialogs.openExportPr?.(branch.name);
      });
      exportPr.setAttribute("aria-label", "Export PR for " + branch.name);
      actions.append(exportPr);
    }
    row.append(dot, name, sha, pill, stats, activity, actions);
    if (!badge) {
      const checkbox = document.createElement("input");
      checkbox.type = "checkbox";
      checkbox.checked = checked.has(branch.name);
      checkbox.disabled = deleting;
      checkbox.setAttribute("aria-label", "Select " + branch.name);
      checkbox.addEventListener("change", () => {
        if (checkbox.checked) checked.add(branch.name);
        else checked.delete(branch.name);
        updateBulk();
      });
      const remove = rowButton("✕", () => { void deleteBranches([branch.name]); });
      remove.disabled = deleting;
      remove.setAttribute("aria-label", "Delete " + branch.name);
      row.prepend(checkbox);
      remove.classList.add("branch-delete");
      actions.append(remove);
    }
    return row;
  }

  function renderBranches(): void {
    if (!list || !search) return;
    const title = byId("branches-count-title");
    if (title) title.textContent = "Branches (" + branches.length + ")";
    const filter = search.value.trim().toLowerCase();
    const visible = branches.filter(branch => branch.name.toLowerCase().includes(filter));
    if (visible.length) list.replaceChildren(...visible.map(branchRow));
    else list.replaceChildren(textElement(list.matches("ul, ol") ? "li" : "p",
      filter ? "No matching branches." : "No branches.", "muted"));
    updateBulk();
  }

  function closeDrawer(): void {
    if (!drawer) return;
    if (typeof drawer.close === "function") drawer.close();
    else drawer.hidden = true;
  }

  dialogs.openBranches = function openBranchesDrawer() {
    const repo = currentRepo();
    if (!repo || !drawer || !search || !notice) return;
    if (!deleting) {
      if (drawer.open || (typeof drawer.showModal !== "function" && !drawer.hidden && repoId === repo.repo_id)) return;
      repoId = repo.repo_id;
      branches = repo.branches ?? [];
      search.value = "";
      checked.clear();
      setMessage(notice, "");
      renderBranches();
    }
    if (typeof drawer.showModal === "function") {
      if (!drawer.open) drawer.showModal();
    } else {
      drawer.hidden = false;
    }
    search.focus();
  };

  search.addEventListener("input", renderBranches);
  bulk.addEventListener("click", event => {
    event.preventDefault();
    void deleteBranches(Array.from(checked));
  });
  on("branches-close", "click", closeDrawer);
}

function safeHttpUrl(raw: string | null | undefined): string | null {
  if (!raw) return null;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.href : null;
  } catch {
    return null;
  }
}

function exportableBranches(branches: readonly BranchInfo[], requested?: string): string[] {
  const names: string[] = [];
  const seen = new Set<string>();
  const add = (name: string | undefined): void => {
    if (!name || seen.has(name)) return;
    seen.add(name);
    names.push(name);
  };
  if (requested) add(requested);
  const defaultBranch = branches.find(branch => branch.is_default || branch.name === "main");
  if (defaultBranch) add(defaultBranch.name);
  for (const branch of branches) {
    const kind = protection(branch);
    if (kind === "Git remote" || kind === "backup") continue;
    add(branch.name);
  }
  if (!names.length) add("main");
  return names;
}

function renderExportSlice(slice: ExportedPrSlice): HTMLElement {
  const card = textElement("article", "", "export-pr-slice");
  const head = textElement("div", "", "export-pr-slice-head");
  head.append(
    textElement("code", slice.branch, "mono"),
    textElement("span", "→", "muted"),
    textElement("code", slice.base_branch, "mono"),
    textElement("code", slice.git_sha.slice(0, 8), "export-pr-slice-meta"),
  );
  const counts = [
    countNoun(slice.symbols.length, "symbol"),
    countNoun(slice.files_written.length, "file written"),
  ];
  if (slice.files_deleted.length) counts.push(countNoun(slice.files_deleted.length, "file deleted"));
  card.append(head, textElement("span", counts.join(" · "), "export-pr-slice-meta"));
  const prHref = safeHttpUrl(slice.pr_url);
  if (prHref) {
    const link = textElement("a", "Open PR: " + prHref, "export-pr-link");
    link.href = prHref;
    link.target = "_blank";
    link.rel = "noopener noreferrer";
    card.append(link);
  }
  const compareHref = safeHttpUrl(slice.compare_url);
  if (compareHref && compareHref !== prHref) {
    const link = textElement("a", "Compare branch: " + compareHref, "export-pr-link");
    link.href = compareHref;
    link.target = "_blank";
    link.rel = "noopener noreferrer";
    card.append(link);
  }
  if (slice.instructions) {
    card.append(textElement("p", slice.instructions, "export-pr-instructions"));
  }
  return card;
}

function initExportPr(): void {
  const dialog = byId<HTMLDialogElement>("export-pr-dialog");
  const form = byId<HTMLFormElement>("export-pr-form");
  const refSelect = byId<HTMLSelectElement>("export-pr-ref");
  const baseHint = byId("export-pr-base-hint");
  const roleNote = byId("export-pr-role-note");
  const titleInput = byId<HTMLInputElement>("export-pr-title-input");
  const prefixInput = byId<HTMLInputElement>("export-pr-branch-prefix");
  const draftCheck = byId<HTMLInputElement>("export-pr-draft");
  const stackCheck = byId<HTMLInputElement>("export-pr-stack");
  const pushCheck = byId<HTMLInputElement>("export-pr-push");
  const openPrCheck = byId<HTMLInputElement>("export-pr-open-pr");
  const dryRunCheck = byId<HTMLInputElement>("export-pr-dry-run");
  const status = byId("export-pr-status");
  const resultBox = byId("export-pr-result");
  const submit = byId<HTMLButtonElement>("export-pr-submit");
  if (!dialog || !form || !refSelect || !draftCheck || !stackCheck || !pushCheck || !openPrCheck || !dryRunCheck
    || !status || !resultBox || !submit) return;

  const modal = dialog;
  const exportForm = form;
  const refEl = refSelect;
  const draftEl = draftCheck;
  const stackEl = stackCheck;
  const pushEl = pushCheck;
  const openPrEl = openPrCheck;
  const dryRunEl = dryRunCheck;
  const statusEl = status;
  const resultEl = resultBox;
  const submitEl = submit;

  let repoId: string | undefined;
  let busy = false;

  function syncOptions(): void {
    const dry = dryRunEl.checked;
    pushEl.disabled = busy || dry;
    if (dry) {
      openPrEl.disabled = true;
    } else {
      if (!pushEl.checked) openPrEl.checked = false;
      openPrEl.disabled = busy || !pushEl.checked;
    }
    draftEl.disabled = busy;
    stackEl.disabled = busy;
    dryRunEl.disabled = busy;
    refEl.disabled = busy || !refEl.options.length;
    if (titleInput) titleInput.disabled = busy;
    if (prefixInput) prefixInput.disabled = busy;
    submitEl.disabled = busy || !repoId;
    submitEl.textContent = busy
      ? (dry ? "Running dry run…" : "Exporting PR…")
      : (dry ? "Preview export" : "Export PR");
  }

  function renderReport(report: ExportPrReport): void {
    resultEl.replaceChildren();
    if (!report.slices.length) {
      resultEl.hidden = true;
      setMessage(statusEl, "No changes ahead of base to export.", "info");
      return;
    }
    const summary = report.dry_run
      ? "Dry run prepared " + countNoun(report.slices.length, "PR slice") + "."
      : report.pushed
        ? "Exported and pushed " + countNoun(report.slices.length, "PR slice") + "."
        : "Prepared " + countNoun(report.slices.length, "local PR branch") + ".";
    setMessage(statusEl, summary, "good");
    resultEl.replaceChildren(...report.slices.map(renderExportSlice));
    resultEl.hidden = false;
  }

  function closeExportDialog(): void {
    if (modal.open) modal.close();
  }

  dialogs.openExportPr = function openExportPrDialog(branchName?: string): void {
    const repo = currentRepo();
    if (!repo) return;
    if (!busy) {
      repoId = repo.repo_id;
      exportForm.reset();
      pushEl.checked = true;
      openPrEl.checked = true;
      const choices = exportableBranches(repo.branches ?? [], branchName);
      refEl.replaceChildren(...choices.map(name => new Option(name, name)));
      refEl.value = branchName && choices.includes(branchName) ? branchName : (choices[0] ?? "main");
      if (baseHint) {
        const tracking = repo.git_sync?.tracking_ref || "origin-main";
        baseHint.textContent = "Repository: " + repo.repo_id + " · Base tracking ref: " + tracking;
      }
      if (roleNote) {
        const readOnly = getLatestStatus()?.auth_summary?.caller_role === "read";
        roleNote.textContent = readOnly
          ? "Read-only session: exporting a PR requires a commit or admin access key. Sign out and log in with a commit/admin token, or run sace pr in your terminal."
          : "";
        roleNote.hidden = !readOnly;
      }
      setMessage(statusEl, "");
      resultEl.replaceChildren();
      resultEl.hidden = true;
      syncOptions();
    }
    if (!modal.open) modal.showModal();
    refEl.focus();
  };

  async function submitExportPr(event: Event): Promise<void> {
    event.preventDefault();
    if (busy || !repoId) return;
    const selectedRef = refEl.value.trim();
    const title = titleInput?.value.trim() ?? "";
    const prefix = prefixInput?.value.trim() ?? "";
    const dryRun = dryRunEl.checked;
    const push = !dryRun && pushEl.checked;
    const openPr = push && openPrEl.checked;
    const payload: ExportPrPayload = {
      draft: draftEl.checked,
      stack: stackEl.checked,
      dry_run: dryRun,
      push,
      open_pr: openPr,
    };
    if (selectedRef) payload.ref = selectedRef;
    if (title) payload.title = title;
    if (prefix) payload.branch_prefix = prefix;

    busy = true;
    resultEl.replaceChildren();
    resultEl.hidden = true;
    const progressText = dryRun ? "Running PR export dry run…" : "Exporting PR…";
    setMessage(statusEl, progressText, "info");
    syncOptions();
    try {
      const reply = await request<ExportPrReply>(
        repoPath(repoId) + "/git/pr", "POST", payload, undefined,
        delayMs => setMessage(statusEl, delayMs === null ? progressText : modalRetryMessage(delayMs), "info"),
      );
      if (reply.report) {
        renderReport(reply.report);
        if (!reply.report.dry_run) await poll();
      } else {
        setMessage(statusEl, "Export completed.", "good");
      }
    } catch (error) {
      if (error instanceof HttpError && error.status === 403) {
        setMessage(statusEl, "Permission denied (read-only access key). Exporting a PR requires a commit or admin token — sign out and log in with a commit/admin key, or run sace pr in your terminal.", "bad");
      } else if (error instanceof HttpError && error.status === 401) {
        setMessage(statusEl, "Authentication required. Sign in with a commit or admin access key to export a PR.", "bad");
      } else {
        setMessage(statusEl, errorMessage(error), "bad");
      }
    } finally {
      busy = false;
      syncOptions();
    }
  }

  pushEl.addEventListener("change", syncOptions);
  dryRunEl.addEventListener("change", syncOptions);
  on("export-pr-close", "click", event => {
    event.preventDefault();
    closeExportDialog();
  });
  on("export-pr-cancel", "click", event => {
    event.preventDefault();
    closeExportDialog();
  });
  exportForm.addEventListener("submit", submitExportPr);
}

/** Openers registered by each dialog's init; they close over that dialog's DOM state. */
const dialogs: DialogOpeners = {};

export function openAddDialog(): void {
  dialogs.openAdd?.();
}

export function initModals(): void {
  initAdd();
  initResolve();
  initBranches();
  initExportPr();
  initHeaderSync();
  on("hdr-export-pr-btn", "click", () => dialogs.openExportPr?.());
  on("repo-add-quick", "click", openAddDialog);
  on("sync-chip", "click", () => dialogs.openResolve?.());
  on("branches-open-btn", "click", () => dialogs.openBranches?.());
}

function initHeaderSync(): void {
  const button = byId<HTMLButtonElement>("hdr-sync-git-btn");
  const status = byId("hdr-sync-status");
  if (!button) return;
  const label = button.textContent;
  let clearTimer: ReturnType<typeof setTimeout> | undefined;
  const setSyncNotice = (message: string, tone: MessageTone, autoHideMs?: number): void => {
    clearTimeout(clearTimer);
    if (status) {
      setMessage(status, message, tone);
      status.title = message;
      if (autoHideMs && message) {
        clearTimer = setTimeout(() => setMessage(status, ""), autoHideMs);
      }
    }
  };
  button.addEventListener("click", async () => {
    const repository = currentRepo();
    if (!repository || button.disabled) return;
    if (["conflict", "diverged"].includes(repository.git_sync?.state ?? "")) {
      dialogs.openResolve?.();
      return;
    }
    button.disabled = true;
    button.setAttribute("aria-busy", "true");
    button.textContent = "Syncing…";
    setSyncNotice("", "info");
    try {
      await request(repoPath(repository.repo_id) + "/git/pull", "POST", {});
      button.title = "Git sync complete";
      setSyncNotice("Synced", "good", 4000);
    } catch (error) {
      const detail = error instanceof HttpError && error.status === 403
        ? "Sync requires a commit/admin key"
        : errorMessage(error);
      button.title = detail;
      setSyncNotice(detail, "bad");
    } finally {
      await poll();
      button.textContent = label;
      button.disabled = false;
      button.removeAttribute("aria-busy");
    }
    if (currentRepo()?.repo_id === repository.repo_id) dialogs.openResolve?.();
  });
}