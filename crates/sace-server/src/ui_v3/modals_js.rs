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

  async function request(path, method = "GET", payload, signal) {
    const headers = { ...app.authHeaders() };
    if (payload) headers["Content-Type"] = "application/json";
    const response = await fetch(path, {
      method, headers, body: payload && JSON.stringify(payload), cache: "no-store", redirect: "error", signal
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok) {
      const error = new Error(data.error?.message || "Server returned HTTP " + response.status + ".");
      error.status = response.status;
      throw error;
    }
    return data;
  }

  // Pre-flight filter: decided from path + size metadata only, before any file bytes are read.
  const skippedParts = new Set([
    ".git", "node_modules", "target", "dist", "build", "out", ".next", ".nuxt", ".turbo", ".venv",
    "venv", "env", "__pycache__", ".pytest_cache", ".mypy_cache", ".cache", "vendor", "Pods",
    "DerivedData", ".gradle", ".terraform", ".cargo", ".idea", ".vscode", "coverage", ".sace",
    ".DS_Store"
  ]);
  const skippedExtensions = new Set([
    "png", "jpg", "jpeg", "gif", "webp", "ico", "mp4", "mov", "avi", "mp3", "wav", "zip", "tar",
    "gz", "tgz", "zst", "7z", "rar", "pdf", "dmg", "pkg", "iso", "exe", "dll", "so", "dylib", "a",
    "o", "rlib", "rmeta", "wasm", "pyc", "class", "jar", "sqlite", "db", "parquet", "bin", "pack",
    "idx"
  ]);
  const mib = 1024 * 1024;
  const maxFileBytes = 2 * mib;
  // Hard browser ceiling: beyond this the Git URL tab or the CLI is the safe path.
  const maxUploadBytes = 100 * mib;
  const maxUploadFiles = 10000;
  // Each request carries at most this much, so JS memory stays bounded (~15 MiB) per batch.
  const batchMaxFiles = 40;
  const batchMaxBytes = 2.5 * mib;
  const nextTick = () => new Promise(resolve => setTimeout(resolve, 0));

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

  function skipReason(path, size) {
    const parts = path.split("/");
    if (parts.some(part => skippedParts.has(part))) return "generated";
    const name = parts[parts.length - 1].toLowerCase();
    const dot = name.lastIndexOf(".");
    if (dot >= 0 && skippedExtensions.has(name.slice(dot + 1))) return "binary";
    return size > maxFileBytes ? "large" : "";
  }

  function addFile(folder, file, path) {
    const reason = path ? skipReason(path, file.size) : "generated";
    if (reason) {
      folder.skipped += 1;
      folder.skippedBytes += file.size;
      if (reason === "large") folder.large += 1;
      return;
    }
    folder.files.push({ file, path });
    folder.bytes += file.size;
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

  function encodeFile(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result).split(",", 2)[1]);
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(file);
    });
  }

  function newUploadId() {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");
  }

  function planBatches(files) {
    const batches = [];
    let current = [];
    let bytes = 0;
    for (const entry of files) {
      if (current.length && (current.length >= batchMaxFiles || bytes + entry.file.size > batchMaxBytes)) {
        batches.push(current);
        current = [];
        bytes = 0;
      }
      current.push(entry);
      bytes += entry.file.size;
    }
    if (current.length) batches.push(current);
    return batches;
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
      suggestName();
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
        + " files / " + formatBytes(maxUploadBytes) + " so the tab never runs out of memory. Use one of these instead:");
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
      const ready = line("Ready to upload: " + plural(next.files.length, "source file")
        + " (" + formatBytes(next.bytes) + ")", "preflight-ready");
      ready.style.fontWeight = "600";
      let skippedText = "Auto-skipped (build/deps/git/binary): " + plural(next.skipped, "file")
        + " (" + formatBytes(next.skippedBytes) + ")";
      if (next.skippedDirs) skippedText += " + " + plural(next.skippedDirs, "folder");
      preflight.append(ready, line(skippedText, "preflight-skipped muted"));
      if (next.large) {
        preflight.append(line("Includes " + plural(next.large, "file") + " over 2 MiB.", "muted"));
      }
      if (next.blocked) preflight.append(ceilingPanel(next));
      preflight.style.display = "grid";
    }

    function chooseFolder(next) {
      folder = next;
      summary.classList.add("tone-good");
      setMessage(summary, next.name, "good");
      renderPreflight(next);
      if (banner) setMessage(banner, "");
      suggestName();
      updateSubmit();
    }

    function emptyFolder(name) {
      return { name, files: [], bytes: 0, skipped: 0, skippedBytes: 0, skippedDirs: 0, large: 0, blocked: false };
    }

    function showProgress(visible) {
      progressBox.style.display = visible ? "grid" : "none";
      cancelUpload.disabled = false;
    }

    function renderProgress(batch, batches, files, totalFiles, bytes, totalBytes) {
      progressBar.max = Math.max(totalBytes, 1);
      progressBar.value = bytes;
      progressText.textContent = "Uploading batch " + batch + " / " + batches + " · " + formatCount(files)
        + " / " + formatCount(totalFiles) + " files · " + (bytes / mib).toFixed(1) + " / "
        + (totalBytes / mib).toFixed(1) + " MiB";
    }

    // Reads and base64-encodes one small batch at a time, so only one batch is ever in memory.
    async function uploadFolder(upload, repoId, interval) {
      const batches = planBatches(upload.files);
      const uploadId = newUploadId();
      const controller = new AbortController();
      activeUpload = controller;
      let sentFiles = 0;
      let sentBytes = 0;
      let finished = false;
      showProgress(true);
      try {
        for (let index = 0; index < batches.length; index += 1) {
          const batch = batches[index];
          const last = index === batches.length - 1;
          renderProgress(index + 1, batches.length, sentFiles, upload.files.length, sentBytes, upload.bytes);
          const files = [];
          for (const { path, file } of batch) {
            if (controller.signal.aborted) throw new Error("Upload cancelled.");
            files.push({ path, content_base64: await encodeFile(file) });
          }
          const payload = {
            repo_id: repoId, files, upload_id: uploadId, chunk_index: index, final_chunk: last, init_git: true
          };
          if (last && interval > 0) payload.auto_sync_interval_seconds = interval;
          if (last) cancelUpload.disabled = true;
          await request("/v1/repos/upload", "POST", payload, controller.signal);
          finished = last;
          sentFiles += batch.length;
          sentBytes += batch.reduce((sum, entry) => sum + entry.file.size, 0);
          renderProgress(index + 1, batches.length, sentFiles, upload.files.length, sentBytes, upload.bytes);
          await nextTick();
        }
      } catch (error) {
        if (!finished) {
          const cancel = { repo_id: repoId, files: [], upload_id: uploadId, cancel: true };
          void request("/v1/repos/upload", "POST", cancel).catch(() => {});
        }
        if (controller.signal.aborted) throw new Error("Upload cancelled. Partial files were discarded on the server.");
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
        setMode("git");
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
          await uploadFolder(upload, repoId, interval);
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
      activeUpload.abort();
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
      if (!busy) input?.click();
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
      const currentSelection = ++selection;
      const next = emptyFolder(entries[0].name);
      scanning = true;
      updateSubmit();
      try {
        const reader = entries[0].createReader();
        for (;;) {
          const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
          if (!batch.length || selection !== currentSelection) break;
          for (const entry of batch) await readEntry(next, entry);
        }
        if (selection === currentSelection) chooseFolder(next);
      } catch {
        if (selection === currentSelection) showError("The browser could not read the dropped folder.");
      } finally {
        if (selection === currentSelection) {
          scanning = false;
          updateSubmit();
        }
      }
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
            "/v1/repos/upload",
            "/import-status",
            "/git/resolve",
            "/branches/",
        ] {
            assert!(JS.contains(endpoint), "missing endpoint {endpoint}");
        }
    }

    #[test]
    fn preflight_filter_skips_heavy_paths_before_reading_bytes() {
        for needle in [
            "\"node_modules\"",
            "\"DerivedData\"",
            "\".terraform\"",
            "\".sace\"",
            "\"parquet\"",
            "\"rmeta\"",
            "const maxFileBytes = 2 * mib;",
            "Ready to upload: ",
            "Auto-skipped (build/deps/git/binary): ",
        ] {
            assert!(JS.contains(needle), "missing pre-flight rule {needle}");
        }
        assert!(!JS.contains("arrayBuffer"));
    }

    #[test]
    fn oversized_folders_fall_back_to_git_or_cli() {
        for needle in [
            "const maxUploadBytes = 100 * mib;",
            "const maxUploadFiles = 10000;",
            "Clone from Git URL",
            "sace up /path/to/",
            "Copy command",
        ] {
            assert!(JS.contains(needle), "missing browser ceiling {needle}");
        }
    }

    #[test]
    fn folder_upload_streams_small_cancellable_batches() {
        for needle in [
            "const batchMaxFiles = 40;",
            "const batchMaxBytes = 2.5 * mib;",
            "upload_id: uploadId",
            "chunk_index: index",
            "final_chunk: last",
            "cancel: true",
            "new AbortController()",
            "await nextTick()",
            "Cancel upload",
            "Uploading batch ",
        ] {
            assert!(JS.contains(needle), "missing chunked upload step {needle}");
        }
    }
}
