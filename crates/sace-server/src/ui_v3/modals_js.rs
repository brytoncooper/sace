pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  const app = window.__saceV3 ||= {};
  const byId = id => document.getElementById(id);
  const on = (id, event, listener) => byId(id)?.addEventListener(event, listener);
  const repoPath = id => "/v1/repos/" + encodeURIComponent(id);

  function element(tag, value, className) {
    const node = document.createElement(tag);
    node.textContent = value;
    if (className) node.className = className;
    return node;
  }

  function setMessage(node, message, tone) {
    node.textContent = message;
    node.hidden = !message;
    if (tone) node.dataset.tone = tone;
  }

  function httpError(response, data) {
    const error = new Error(data?.error?.message || "Server returned HTTP " + response.status + ".");
    error.status = response.status;
    return error;
  }

  async function request(path, method = "GET", payload, signal) {
    const headers = { ...app.authHeaders() };
    if (payload) headers["Content-Type"] = "application/json";
    const response = await fetch(path, {
      method, headers, body: payload && JSON.stringify(payload), cache: "no-store", redirect: "error", signal
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok) throw httpError(response, data);
    return data;
  }

  // Sends one raw binary slice: no base64, no JSON wrapper, only the bytes of this chunk in memory.
  async function putChunk(path, body, signal) {
    const response = await fetch(path, {
      method: "PUT",
      headers: { ...app.authHeaders(), "Content-Type": "application/octet-stream" },
      body, cache: "no-store", redirect: "error", signal
    });
    if (!response.ok) throw httpError(response, await response.json().catch(() => ({})));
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

  function formatCount(count) {
    return count.toLocaleString("en-US");
  }

  function formatBytes(bytes) {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
      value /= 1024;
      unit += 1;
    }
    return (unit ? value.toFixed(1) : String(value)) + " " + units[unit];
  }

  function plural(count, noun) {
    return formatCount(count) + " " + noun + (count === 1 ? "" : "s");
  }

  function formatChunk(bytes) {
    return Number.isInteger(bytes / mib) ? bytes / mib + " MiB" : formatBytes(bytes);
  }

  function isSkippedPath(path) {
    return path.split("/").some(part => skippedParts.has(part));
  }

  function addFile(folder, file, path) {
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
  async function readHandle(folder, handle, prefix, isCurrent) {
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

  async function readEntry(folder, entry, prefix = "") {
    if (skippedParts.has(entry.name)) {
      if (entry.isDirectory) folder.skippedDirs += 1;
      else folder.skipped += 1;
      return;
    }
    const path = prefix + entry.name;
    if (entry.isFile) {
      const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
      addFile(folder, file, path);
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      for (;;) {
        const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
        if (!batch.length) break;
        for (const child of batch) await readEntry(folder, child, path + "/");
      }
    }
  }

  function slug(raw) {
    return (raw || "").toLowerCase().replace(/\.git$/, "").replace(/[^a-z0-9._-]+/g, "-")
      .replace(/^[.-]+|-+$/g, "").slice(0, 64);
  }

  // Best-effort description of where uploaded bytes land; empty when the endpoint is unavailable.
  async function blobStatusText() {
    try {
      const data = await request("/v1/blobs/status");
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

  async function copyText(text, host) {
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

  async function importFinished(repoId, progress) {
    const deadline = Date.now() + 30 * 60 * 1000;
    while (Date.now() < deadline) {
      try {
        const data = await request(repoPath(repoId) + "/import-status");
        const status = data.import;
        if (status?.state === "succeeded") return;
        if (status?.state === "failed") throw new Error(status.error || "The import failed.");
        if (status?.phase === "importing") progress("Importing into SACE symbol graph…");
      } catch (error) {
        if (error.status !== 404) throw error;
      }
      await new Promise(resolve => setTimeout(resolve, 1200));
    }
    throw new Error("The import is still running. Check the repository list shortly.");
  }

  function initAdd() {
    const dialog = byId("add-dialog");
    if (!dialog) return;
    const form = byId("add-form") ?? dialog.querySelector("form");
    const submit = byId("add-submit");
    const input = byId("folder-input");
    const summary = byId("folder-summary");
    const banner = byId("add-status");
    const syncDeps = byId("folder-sync-deps");
    const syncDepsRow = syncDeps?.closest("label");
    if (syncDepsRow) {
      Object.assign(syncDepsRow.style, {
        display: "flex", gap: "8px", alignItems: "flex-start", marginTop: "10px", fontSize: "13px",
        cursor: "pointer"
      });
      syncDeps.style.marginTop = "2px";
    }
    summary.classList.add("folder-summary", "count-pill");
    summary.style.backgroundColor = "var(--sace-status-success-surface)";
    summary.style.color = "var(--sace-status-success)";
    byId("add-tab-git").textContent = "From Git / GitHub";
    byId("add-tab-folder").textContent = "Upload Local Folder";
    const tabs = ["git", "folder"];
    let mode = "git";
    let folder;
    let customName = false;
    let busy = false;
    let scanning = false;
    let selection = 0;
    let activeUpload;
    let blobStatusLoaded = false;

    const storeLine = element("p", "", "blob-store-status muted");
    storeLine.hidden = true;
    Object.assign(storeLine.style, { margin: "6px 0 0", fontSize: "12px" });
    const limits = byId("folder-limits");
    if (limits) limits.after(storeLine);
    else summary.before(storeLine);

    const preflight = element("div", "", "preflight-card");
    preflight.setAttribute("role", "status");
    Object.assign(preflight.style, {
      display: "none", gap: "6px", marginTop: "10px", padding: "10px 12px", borderRadius: "8px",
      border: "1px solid var(--sace-border-subtle)", fontSize: "13px"
    });
    summary.after(preflight);
    const progressBox = element("div", "", "upload-progress");
    progressBox.setAttribute("role", "status");
    progressBox.setAttribute("aria-live", "polite");
    Object.assign(progressBox.style, { display: "none", gap: "6px", marginTop: "10px" });
    const progressBar = document.createElement("progress");
    progressBar.max = 1;
    progressBar.value = 0;
    Object.assign(progressBar.style, { width: "100%", accentColor: "var(--sace-accent-primary)" });
    const progressText = element("p", "", "upload-progress-text mono");
    progressText.style.margin = "0";
    const cancelUpload = element("button", "Cancel upload", "btn btn-quiet");
    cancelUpload.type = "button";
    cancelUpload.style.justifySelf = "start";
    progressBox.append(progressBar, progressText, cancelUpload);
    if (banner) banner.before(progressBox);
    else preflight.after(progressBox);

    function suggestName() {
      if (customName) return;
      const raw = mode === "git"
        ? byId("add-url").value.trim().split(/[?\x23]/, 1)[0].replace(/\/+$/, "").split(/[/:]/).pop()
        : folder?.name || byId("add-root")?.value.trim().replace(/[\\/]+$/, "").split(/[\\/]/).pop();
      byId("add-id").value = slug(raw);
    }

    function setMode(next) {
      mode = next;
      for (const tab of tabs) {
        const button = byId("add-tab-" + tab);
        if (!button) continue;
        const active = mode === tab;
        button.setAttribute("aria-selected", String(active));
        button.tabIndex = active ? 0 : -1;
        const panel = byId(button.getAttribute("aria-controls"));
        if (panel) {
          panel.hidden = !active;
          for (const field of panel.querySelectorAll("input, select, textarea")) field.disabled = !active;
        }
      }
      if (banner) setMessage(banner, "");
      if (mode === "folder") refreshBlobStatus();
      suggestName();
    }

    function refreshBlobStatus() {
      if (blobStatusLoaded) return;
      blobStatusLoaded = true;
      void blobStatusText().then(text => setMessage(storeLine, text, "info"));
    }

    function updateSubmit() {
      submit.disabled = busy || (mode === "folder" && (scanning || !!folder?.blocked));
    }

    function setProgress(message) {
      setMessage(banner, message, "info");
    }

    function showError(message) {
      setMessage(banner, message, "bad");
    }

    function line(text, className) {
      const node = element("p", text, className);
      node.style.margin = "0";
      return node;
    }

    function ceilingPanel(next) {
      const panel = element("div", "", "preflight-warning");
      panel.setAttribute("role", "alert");
      Object.assign(panel.style, {
        display: "grid", gap: "8px", marginTop: "4px", padding: "10px 12px", borderRadius: "8px",
        background: "var(--sace-status-warning-surface)", color: "var(--sace-status-warning)",
        borderInlineStart: "3px solid var(--sace-status-warning)"
      });
      const reason = line("Even after auto-skipping, this folder still has " + plural(next.files.length, "source file")
        + " (" + formatBytes(next.bytes) + "). Browser uploads are capped at " + formatCount(maxUploadFiles)
        + " files / " + formatBytes(maxUploadBytes) + " per upload. Use one of these instead:");
      const gitButton = element("button", "Clone from Git URL", "btn btn-primary");
      gitButton.type = "button";
      gitButton.style.justifySelf = "start";
      gitButton.addEventListener("click", () => {
        if (busy) return;
        setMode("git");
        updateSubmit();
        byId("add-url")?.focus();
      });
      const command = "sace up /path/to/" + (next.name || "repo");
      const code = element("code", command, "mono");
      Object.assign(code.style, {
        padding: "4px 8px", borderRadius: "6px", border: "1px solid var(--sace-border-subtle)",
        userSelect: "all", overflowWrap: "anywhere"
      });
      const copy = element("button", "Copy command", "btn btn-quiet");
      copy.type = "button";
      copy.addEventListener("click", async () => {
        const copied = await copyText(command, dialog);
        copy.textContent = copied ? "Copied!" : "Copy failed — select the command";
        setTimeout(() => { copy.textContent = "Copy command"; }, 2000);
      });
      const cli = element("div", "", "preflight-cli");
      Object.assign(cli.style, { display: "flex", flexWrap: "wrap", gap: "8px", alignItems: "center" });
      cli.append(code, copy);
      panel.append(element("strong", "Too large for a browser upload"), reason, gitButton, cli);
      return panel;
    }

    function renderPreflight(next) {
      preflight.replaceChildren();
      if (!next) {
        preflight.style.display = "none";
        return;
      }
      next.blocked = next.files.length > maxUploadFiles || next.bytes > maxUploadBytes;
      const ready = line("Ready to upload: " + plural(next.files.length, "file")
        + " (" + formatBytes(next.bytes) + ")", "preflight-ready");
      ready.style.fontWeight = "600";
      let skippedText = "Auto-skipped (regenerable/deps/git): " + plural(next.skipped, "file")
        + " (" + formatBytes(next.skippedBytes) + ")";
      if (next.skippedDirs) skippedText += " + " + plural(next.skippedDirs, "folder");
      preflight.append(ready, line(skippedText, "preflight-skipped muted"));
      if (next.manifests) {
        preflight.append(line("Found " + plural(next.manifests, "dependency manifest")
          + " or lockfile.", "muted"));
      }
      if (next.blocked) preflight.append(ceilingPanel(next));
      preflight.style.display = "grid";
    }

    function chooseFolder(next) {
      folder = next;
      summary.classList.add("tone-good");
      setMessage(summary, next.name, "good");
      renderPreflight(next);
      if (syncDeps) syncDeps.checked = next.manifests > 0;
      if (banner) setMessage(banner, "");
      suggestName();
      updateSubmit();
    }

    function emptyFolder(name) {
      return {
        name, files: [], bytes: 0, skipped: 0, skippedBytes: 0, skippedDirs: 0, manifests: 0, blocked: false
      };
    }

    // Shared by the directory picker and drag-and-drop: walks one folder, ignoring stale scans.
    async function scanFolder(name, walk) {
      const currentSelection = ++selection;
      const isCurrent = () => selection === currentSelection;
      const next = emptyFolder(name);
      scanning = true;
      updateSubmit();
      setMessage(summary, "Scanning " + name + "…");
      try {
        await walk(next, isCurrent);
        if (isCurrent()) chooseFolder(next);
      } catch {
        if (isCurrent()) {
          // Never leave the previous folder selected under a failed scan.
          folder = undefined;
          renderPreflight(undefined);
          setMessage(summary, "");
          showError("The browser could not read the selected folder.");
        }
      } finally {
        if (isCurrent()) {
          scanning = false;
          updateSubmit();
        }
      }
    }

    async function pickDirectory() {
      let handle;
      try {
        handle = await window.showDirectoryPicker({ mode: "read" });
      } catch (error) {
        if (error?.name === "AbortError") return;
        if (error?.name === "SecurityError" || error?.name === "TypeError") {
          input?.click();
          return;
        }
        showError("The browser could not open the folder picker.");
        return;
      }
      if (busy) return;
      await scanFolder(handle.name, (next, isCurrent) => readHandle(next, handle, "", isCurrent));
    }

    function showProgress(visible) {
      progressBox.style.display = visible ? "grid" : "none";
      cancelUpload.disabled = false;
    }

    function renderProgress(stats) {
      const seconds = Math.max((performance.now() - stats.started) / 1000, 0.001);
      progressBar.max = Math.max(stats.totalBytes, 1);
      progressBar.value = stats.bytes;
      progressText.textContent = formatCount(stats.files) + " / " + formatCount(stats.totalFiles) + " files · "
        + (stats.bytes / mib).toFixed(1) + " / " + (stats.totalBytes / mib).toFixed(1) + " MiB · "
        + (stats.bytes / mib / seconds).toFixed(1) + " MiB/s";
    }

    // Streams every file as raw binary slices: a session is opened, up to `fileConcurrency` files
    // stream at once (chunks of one file go in order), then the server assembles and imports.
    async function uploadFolder(upload, repoId, interval, syncDepsOn) {
      const controller = new AbortController();
      const signal = controller.signal;
      let cancelled = false;
      activeUpload = () => {
        cancelled = true;
        controller.abort();
      };
      let uploadId;
      let completing = false;
      const stats = {
        files: 0, totalFiles: upload.files.length, bytes: 0, totalBytes: upload.bytes, started: performance.now()
      };
      let lastRender = 0;
      const progress = force => {
        const now = performance.now();
        if (!force && now - lastRender < 100) return;
        lastRender = now;
        renderProgress(stats);
      };
      showProgress(true);
      progress(true);
      try {
        const session = await request("/v1/repos/uploads", "POST", {
          repo_id: repoId,
          auto_sync_interval_seconds: interval > 0 ? interval : null,
          init_git: true,
          sync_deps: syncDepsOn
        }, signal);
        uploadId = session.upload_id || session.id;
        if (!uploadId) throw new Error("The server did not open an upload session.");
        const chunkSize = Math.max(1, Number(session.chunk_size_bytes) || defaultChunkBytes);
        const base = "/v1/repos/uploads/" + encodeURIComponent(uploadId);

        async function streamFile(entry) {
          const { file, path } = entry;
          const total = file.size;
          let offset = 0;
          // do/while so a 0-byte file still sends one empty final chunk.
          do {
            if (signal.aborted) throw new Error("Upload cancelled.");
            const end = Math.min(offset + chunkSize, total);
            const isFinal = end >= total;
            await putChunk(base + "/files?path=" + encodeURIComponent(path) + "&offset=" + offset
              + "&total=" + total + "&final=" + isFinal, file.slice(offset, end), signal);
            stats.bytes += end - offset;
            offset = end;
            progress(false);
          } while (offset < total);
          stats.files += 1;
          progress(false);
        }

        let nextIndex = 0;
        async function worker() {
          try {
            while (nextIndex < upload.files.length) {
              const entry = upload.files[nextIndex];
              nextIndex += 1;
              await streamFile(entry);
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
        await request(base + "/complete", "POST", {});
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

    function openAddDialog() {
      if (dialog.open) return;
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

    async function submitAdd(event) {
      event.preventDefault();
      if (busy || (mode === "folder" && scanning)) return;
      const repoId = byId("add-id").value.trim();
      if (!/^[A-Za-z0-9_-][A-Za-z0-9._-]*$/.test(repoId)) {
        showError("Enter a repository name using letters, numbers, dots, dashes or underscores.");
        return;
      }
      const fromGit = mode === "git";
      const gitUrl = byId("add-url").value.trim();
      const tokenInput = byId("add-git-token");
      const gitToken = tokenInput?.value.trim();
      const root = byId("add-root")?.value.trim();
      const sync = byId("add-interval").value;
      const interval = Number(sync);
      const upload = !fromGit && folder;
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
          const payload = { repo_id: repoId, import: true, async_import: true };
          if (interval > 0) payload.auto_sync_secs = interval;
          if (fromGit) {
            payload.git_url = gitUrl;
            if (gitToken) payload.git_token = gitToken;
          } else {
            payload.repo_root = root;
          }
          setProgress(fromGit ? "Cloning from Git…" : "Importing into SACE symbol graph…");
          await request("/v1/repos", "POST", payload);
          if (tokenInput) tokenInput.value = "";
        }
        await importFinished(repoId, setProgress);
        await app.poll();
        app.focusRepo(repoId);
        app.switchTab("activity");
        if (dialog.open) dialog.close();
      } catch (error) {
        setProgress("");
        showError(error.message);
      } finally {
        busy = false;
        updateSubmit();
      }
    }

    app.openAddDialog = openAddDialog;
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
    on("add-id", "input", () => { customName = !!byId("add-id").value.trim(); });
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
      if (busy || !input.files.length) return;
      selection += 1;
      scanning = false;
      const next = emptyFolder(input.files[0].webkitRelativePath.split("/")[0] || "folder");
      // Metadata only (path + size): no file bytes are read until the user submits.
      for (const file of input.files) {
        addFile(next, file, file.webkitRelativePath.split("/").slice(1).join("/") || file.name);
      }
      chooseFolder(next);
    });
    on("folder-dropzone", "dragover", event => {
      event.preventDefault();
      event.currentTarget.dataset.drag = String(!busy);
      if (event.dataTransfer) event.dataTransfer.dropEffect = busy ? "none" : "copy";
    });
    on("folder-dropzone", "dragleave", event => {
      if (!event.currentTarget.contains(event.relatedTarget)) delete event.currentTarget.dataset.drag;
    });
    on("folder-dropzone", "drop", async event => {
      event.preventDefault();
      delete event.currentTarget.dataset.drag;
      if (busy) return;
      const entries = Array.from(event.dataTransfer?.items ?? [], item => item.webkitGetAsEntry?.())
        .filter(Boolean);
      if (entries.length !== 1 || !entries[0].isDirectory) return showError("Drop one folder to upload.");
      await scanFolder(entries[0].name, async (next, isCurrent) => {
        const reader = entries[0].createReader();
        for (;;) {
          const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
          if (!batch.length || !isCurrent()) break;
          for (const entry of batch) await readEntry(next, entry);
        }
      });
    });
  }

  function initResolve() {
    const dialog = byId("resolve-dialog");
    if (!dialog) return;
    const summary = byId("resolve-summary");
    const submit = byId("resolve-submit");
    const message = byId("resolve-status");
    message.setAttribute("role", "status");
    const gitOption = byId("resolve-opt-git");
    const saceOption = byId("resolve-opt-sace");
    gitOption.labels?.[0]?.append(" (Recommended)");
    let repoId;
    let strategy;
    let busy = false;

    function select(next) {
      strategy = next;
      for (const [node, selected] of [[gitOption, next === "use_git"], [saceOption, next === "keep_sace"]]) {
        const radio = node.matches("input") ? node : node.querySelector("input");
        if (radio) radio.checked = selected;
        else node.setAttribute("aria-pressed", String(selected));
        node.closest(".resolve-option").dataset.selected = String(selected);
      }
    }

    app.openResolveDialog = function openResolveDialog() {
      if (dialog.open || busy) return;
      const repo = app.currentRepo();
      const sync = repo?.git_sync;
      if (!sync || !["conflict", "diverged"].includes(sync.state)) return;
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

    async function resolveSync(event) {
      event.preventDefault();
      if (submit.disabled || !repoId) return;
      busy = true;
      submit.disabled = true;
      setMessage(message, "Resolving Git sync…", "info");
      try {
        const result = await request(repoPath(repoId) + "/git/resolve", "POST", { strategy });
        setMessage(message, "Resolved! Saved backup as " + result.backup_ref, "good");
      } catch (error) {
        setMessage(message, error.message, "bad");
        submit.disabled = false;
        return;
      } finally {
        busy = false;
      }
      await app.poll();
    }

    if (submit.type === "submit" && submit.form) submit.form.addEventListener("submit", resolveSync);
    else submit.addEventListener("click", resolveSync);
  }

  function protection(branch) {
    if (branch.is_default || branch.name === "main") return "default";
    if (branch.is_tracking || branch.name === "origin-main") return "Git remote";
    if (branch.is_protected || branch.is_backup || branch.name.startsWith("backup/")) return "backup";
    return "";
  }

  function initBranches() {
    const drawer = byId("branches-drawer");
    if (!drawer) return;
    const list = byId("branches-list");
    const search = byId("branches-search");
    const bulk = byId("branches-bulk-delete");
    const notice = byId("branches-status");
    notice.setAttribute("role", "status");
    const checked = new Set();
    let repoId;
    let branches = [];
    let deleting = false;

    function updateBulk() {
      bulk.disabled = deleting || !checked.size;
    }

    async function deleteBranches(names) {
      if (deleting || !repoId) return;
      const allowed = new Set(branches.filter(branch => !protection(branch)).map(branch => branch.name));
      const targets = names.filter(name => allowed.has(name));
      if (!targets.length) return;
      deleting = true;
      let deleted = 0;
      const failures = [];
      setMessage(notice, "Deleting branches…", "info");
      renderBranches();
      for (const name of targets) {
        const encoded = name.split("/").map(encodeURIComponent).join("/");
        try {
          await request(repoPath(repoId) + "/branches/" + encoded, "DELETE");
          branches = branches.filter(branch => branch.name !== name);
          checked.delete(name);
          deleted += 1;
        } catch (error) {
          failures.push(name + " (" + error.message + ")");
        }
      }
      deleting = false;
      renderBranches();
      const count = "Deleted " + deleted + (deleted === 1 ? " branch." : " branches.");
      setMessage(notice, failures.length ? count + " Could not delete " + failures.join(", ") + "." : count,
        failures.length ? "bad" : "good");
      await app.poll();
    }

    function rowButton(label, action) {
      const button = element("button", label, "btn btn-quiet");
      button.type = "button";
      button.addEventListener("click", action);
      return button;
    }

    function branchRow(branch) {
      const badge = protection(branch);
      const row = element(list.matches("ul, ol") ? "li" : "div", "", "branch-row");
      const dot = element("span", "", "dot branch-dot");
      dot.style.backgroundColor = app.branchColor(branch.name);
      dot.setAttribute("aria-hidden", "true");
      const name = element("code", branch.name, "mono branch-name");
      const sha = element("code", branch.commit_id?.slice(0, 7) || "—", "mono branch-sha");
      const pill = element("span", badge || (branch.commits_ahead ?? 0) + " ahead", "count-pill branch-pill stat-ahead");
      const stats = element("span", "", "branch-stats");
      stats.append(
        element("span", "+" + (branch.symbols_added ?? 0), "stat-add"),
        " ", element("span", "~" + (branch.symbols_modified ?? 0), "stat-mod"),
        " ", element("span", "-" + (branch.symbols_removed ?? 0), "stat-del")
      );
      const activity = element("span", (branch.last_agent_id || "Unknown agent")
        + " · " + app.relTime(branch.last_commit_ms), "branch-meta");
      const actions = element("span", "", "branch-actions");
      const diff = rowButton("Diff", () => {
        closeDrawer();
        app.openBranchDiff(branch.name);
      });
      diff.setAttribute("aria-label", "Diff " + branch.name);
      actions.append(diff);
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

    function renderBranches() {
      byId("branches-count-title").textContent = "Branches (" + branches.length + ")";
      const filter = search.value.trim().toLowerCase();
      const visible = branches.filter(branch => branch.name.toLowerCase().includes(filter));
      if (visible.length) list.replaceChildren(...visible.map(branchRow));
      else list.replaceChildren(element(list.matches("ul, ol") ? "li" : "p",
        filter ? "No matching branches." : "No branches.", "muted"));
      updateBulk();
    }

    function closeDrawer() {
      if (typeof drawer.close === "function") drawer.close();
      else drawer.hidden = true;
    }

    app.openBranchesDrawer = function openBranchesDrawer() {
      const repo = app.currentRepo();
      if (!repo) return;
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

  function init() {
    initAdd();
    initResolve();
    initBranches();
    on("repo-add-quick", "click", () => app.openAddDialog?.());
    on("sync-chip", "click", () => app.openResolveDialog?.());
    on("branches-open-btn", "click", () => app.openBranchesDrawer?.());
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", init, { once: true });
  else init();
})();
"#;

#[cfg(test)]
mod tests {
    use super::JS;

    #[test]
    fn embedded_script_contains_no_hash_characters() {
        assert!(!JS.contains('#'));
    }

    #[test]
    fn modal_actions_use_repo_endpoints() {
        for endpoint in [
            "\"/v1/repos/uploads\"",
            "\"/v1/repos/uploads/\" + encodeURIComponent(uploadId)",
            "\"/files?path=\" + encodeURIComponent(path)",
            "\"/complete\"",
            "\"/v1/blobs/status\"",
            "/import-status",
            "/git/resolve",
            "/branches/",
        ] {
            assert!(JS.contains(endpoint), "missing endpoint {endpoint}");
        }
    }

    #[test]
    fn preflight_filter_skips_only_regenerable_paths_before_reading_bytes() {
        for needle in [
            "\"node_modules\"",
            "\"DerivedData\"",
            "\".terraform\"",
            "\".sace\"",
            "\".git\"",
            "\"target\"",
            "Ready to upload: ",
            "Auto-skipped (regenerable/deps/git): ",
        ] {
            assert!(JS.contains(needle), "missing pre-flight rule {needle}");
        }
        // Large lockfiles and binary assets are real repository files and must be uploaded.
        for removed in [
            "skippedExtensions",
            "maxFileBytes",
            "\"parquet\"",
            "\"wasm\"",
            "over 2 MiB",
        ] {
            assert!(!JS.contains(removed), "stale skip rule {removed}");
        }
        assert!(!JS.contains("arrayBuffer"));
    }

    #[test]
    fn oversized_folders_fall_back_to_git_or_cli() {
        for needle in [
            "const maxUploadBytes = 10 * gib;",
            "const maxUploadFiles = 200000;",
            "Clone from Git URL",
            "sace up /path/to/",
            "Copy command",
        ] {
            assert!(JS.contains(needle), "missing browser ceiling {needle}");
        }
        assert!(!JS.contains("100 * mib"));
    }

    #[test]
    fn folder_upload_streams_raw_binary_chunks() {
        for needle in [
            "const defaultChunkBytes = 5 * mib;",
            "const fileConcurrency = 4;",
            "session.chunk_size_bytes",
            "file.slice(offset, end)",
            "\"Content-Type\": \"application/octet-stream\"",
            "\"&offset=\" + offset",
            "\"&total=\" + total",
            "\"&final=\" + isFinal",
            "} while (offset < total);",
            "sync_deps: syncDepsOn",
            "init_git: true",
            "\"DELETE\"",
            "new AbortController()",
            "Cancel upload",
            " MiB/s",
        ] {
            assert!(
                JS.contains(needle),
                "missing streaming upload step {needle}"
            );
        }
        for legacy in [
            "content_base64",
            "readAsDataURL",
            "FileReader",
            "chunk_index",
            "\"/v1/repos/upload\"",
        ] {
            assert!(
                !JS.contains(legacy),
                "legacy base64 upload remains: {legacy}"
            );
        }
    }

    #[test]
    fn folder_picker_prefers_directory_handles_with_fallbacks() {
        for needle in [
            "window.showDirectoryPicker({ mode: \"read\" })",
            "handle.values()",
            "\"AbortError\"",
            "\"SecurityError\"",
            "\"TypeError\"",
            "input?.click()",
            "webkitGetAsEntry",
            "folder-sync-deps",
            "\"package.json\"",
            "\"Cargo.toml\"",
            "\"pyproject.toml\"",
            "\"composer.json\"",
        ] {
            assert!(JS.contains(needle), "missing folder picker step {needle}");
        }
    }
}
