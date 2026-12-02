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

  async function request(path, method = "GET", payload) {
    const headers = { ...app.authHeaders() };
    if (payload) headers["Content-Type"] = "application/json";
    const response = await fetch(path, {
      method, headers, body: payload && JSON.stringify(payload), cache: "no-store", redirect: "error"
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok) {
      const error = new Error(data.error?.message || "Server returned HTTP " + response.status + ".");
      error.status = response.status;
      throw error;
    }
    return data;
  }

  const skippedParts = new Set([
    "node_modules", "target", ".git", ".venv", "venv", "dist", "build", ".next",
    ".nuxt", "__pycache__", ".DS_Store", "coverage"
  ]);
  const mib = 1024 * 1024;

  function addFile(folder, file, path) {
    if (!path || file.size > 5 * mib || path.split("/").some(part => skippedParts.has(part))) {
      folder.skipped += 1;
      return;
    }
    folder.files.push({ file, path });
    folder.bytes += file.size;
  }

  async function readEntry(folder, entry, prefix = "") {
    if (skippedParts.has(entry.name)) {
      folder.skipped += 1;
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
      submit.disabled = busy || (mode === "folder" && scanning);
    }

    function setProgress(message) {
      setMessage(banner, message, "info");
    }

    function showError(message) {
      setMessage(banner, message, "bad");
    }

    function chooseFolder(next) {
      folder = next;
      summary.classList.add("tone-good");
      const count = next.files.length;
      setMessage(summary, next.name + " · " + count + (count === 1 ? " file" : " files")
        + " (" + (next.bytes / mib).toFixed(2) + " MiB) · " + next.skipped + " skipped", "good");
      if (banner) setMessage(banner, "");
      suggestName();
    }

    function emptyFolder(name) {
      return { name, files: [], bytes: 0, skipped: 0 };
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
      if (sync && (!Number.isInteger(interval) || interval < 0 || interval > 86400)) {
        return showError("Enter a sync interval from 1 to 86400 seconds, or choose manual sync.");
      }
      busy = true;
      updateSubmit();
      if (banner) setMessage(banner, "");
      try {
        if (upload) {
          setProgress("Preparing folder upload…");
          const files = [];
          for (const { path, file } of upload.files) {
            files.push({ path, content_base64: await encodeFile(file) });
          }
          setProgress("Uploading folder…");
          const payload = { repo_id: repoId, files, init_git: true };
          if (interval > 0) payload.auto_sync_interval_seconds = interval;
          await request("/v1/repos/upload", "POST", payload);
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
      for (const file of input.files) {
        addFile(next, file, file.webkitRelativePath.split("/").slice(1).join("/") || file.name);
      }
      chooseFolder(next);
      updateSubmit();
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
}
