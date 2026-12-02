pub(crate) const HTML_BODY: &str = r#"
<header id="topbar" class="topbar">
  <div class="topbar-inner">
    <div class="topbar-start">
      <span class="brand">
        <svg class="brand-wordmark" xmlns="http://www.w3.org/2000/svg" viewBox="83.75 14.5 891.1 232" role="img" aria-label="SACE">
          <g fill="var(--sace-fg-primary)" transform="translate(-10 -12.5)">
            <path d="M195 51 H319 C332 51 342 60 338.5 72 L335 83 Q334 86 331 86 H305 Q301 86 302 82 L302.5 80 Q303.5 76 299.5 76 H202 C197 76 194 78.5 192.5 83 L188.5 97 C186.5 103 189 106 195 106 H298 C315 106 327 118 322 135 L314 162 C308 182.25 293 192 274 192 H155 C139 192 128 183 133 168 L137 156 Q138 154 141 154 H166 Q170 154 169 158 L168.5 160 Q167.75 163 172 163 H274 C279 163 282.5 160 284 155 L288.5 140 C290 135 288 132 282.5 132 H175 C159 132 149 120 154 104 L162 77 C167 60 180 51 195 51 Z"/>
            <path fill-rule="evenodd" transform="translate(-1 0)" d="M447.3 53.9 Q450 51 454 51 H485 Q488 51 489 54 L536.5 188 Q538 192 534 192 H503 Q500.5 192 499.5 189 L490 159 H388 L359 191 Q358 192 355.5 192 H325 Q321 192 324 188 Z M461 78 L411 134 H482 Z"/>
            <path transform="translate(2 0)" d="M615 51 H735 C750 51 760.5 61 756.5 75 L754 83 Q753 86 750 86 H725 Q721 86 722 82 L722.4 81 Q724 76 719 76 H623 C617 76 613.8 79 612 85 L591 155 C589.2 161 591 163 597 163 H691 C695 163 698 160 699 157 Q700 154 703 154 H729 Q734 154 732.5 158 L729.5 168 C725.3 182 712 192 696 192 H581 C564 192 551 181 556 164 L581 81 C586.7 62 600 51 615 51 Z"/>
            <path transform="translate(2 0)" d="M816 51 H955 Q960 51 958.5 56 L953.5 72 Q952.25 76 948 76 H823 C818 76 815 79 813.5 84 L807.5 104 Q807 106 810 106 H907 Q912 106 910.5 111 L905.5 128 Q904.3 132 900 132 H804 Q801 132 800 135 L793 158 Q791.5 163 797 163 H922 Q927 163 925.5 168 L919.5 188 Q918.3 192 914 192 H780 C764 192 752.4 181 757.5 164 L784 76 C788.5 61 800 51 816 51 Z"/>
          </g>
          <g transform="translate(-30 -12.5)">
            <path fill="var(--sace-stripe1)" d="M147 214 H389 Q393 214 392 218 L387 232 Q386 235 382 235 H140 Q137 235 138 231 L143 218 Q144 214 147 214 Z"/>
            <path fill="var(--sace-stripe2)" d="M416 214 H658 Q662 214 661 218 L656 232 Q655 235 651 235 H409 Q406 235 407 231 L412 218 Q413 214 416 214 Z"/>
            <path fill="var(--sace-stripe3)" d="M685 214 H927 Q931 214 930 218 L925 232 Q924 235 920 235 H678 Q675 235 676 231 L681 218 Q682 214 685 214 Z"/>
          </g>
        </svg>
      </span>
      <span class="slash" aria-hidden="true">/</span>
      <div class="repo-picker">
        <span class="dot repo-dot" aria-hidden="true"></span>
        <select id="repo-select" class="repo-select" aria-label="Repository"></select>
        <button id="repo-add-quick" class="repo-add" type="button" aria-label="Add repository">+</button>
      </div>
    </div>
    <nav class="tab-nav" role="tablist" aria-label="Dashboard view">
      <button id="tab-activity" class="tab-btn" role="tab" type="button" aria-selected="true" aria-controls="panel-activity">Activity</button>
      <button id="tab-server" class="tab-btn" role="tab" type="button" aria-selected="false" aria-controls="panel-server" tabindex="-1">Server</button>
    </nav>
    <div class="topbar-end">
      <span class="server-health-pill" role="status">
        <span id="heartbeat-dot" class="dot"></span><span id="heartbeat">Connecting…</span>
      </span>
      <button id="theme-button" class="btn btn-icon" type="button" aria-label="Toggle theme">☀</button>
      <button id="token-button" class="btn conn-pill" type="button" aria-controls="auth">Token</button>
    </div>
  </div>
</header>

<form id="auth" class="auth-bar" hidden>
  <div class="auth-inner">
    <label for="token">Bearer token</label>
    <input id="token" class="field-input" type="password" autocomplete="off" spellcheck="false" required>
    <button class="btn btn-primary" type="submit">Connect</button>
    <button id="clear-token" class="btn" type="button" hidden>Forget token</button>
    <span id="auth-message" class="auth-hint" role="status"></span>
  </div>
</form>

<section id="auth-gate" class="auth-gate" aria-labelledby="auth-gate-title" hidden>
  <button id="gate-theme-btn" class="btn btn-icon gate-theme-btn" type="button" aria-label="Toggle theme">☀</button>
  <div class="auth-card">
    <svg class="auth-wordmark" xmlns="http://www.w3.org/2000/svg" viewBox="83.75 14.5 891.1 232" role="img" aria-label="SACE">
      <g fill="var(--sace-fg-primary)" transform="translate(-10 -12.5)">
        <path d="M195 51 H319 C332 51 342 60 338.5 72 L335 83 Q334 86 331 86 H305 Q301 86 302 82 L302.5 80 Q303.5 76 299.5 76 H202 C197 76 194 78.5 192.5 83 L188.5 97 C186.5 103 189 106 195 106 H298 C315 106 327 118 322 135 L314 162 C308 182.25 293 192 274 192 H155 C139 192 128 183 133 168 L137 156 Q138 154 141 154 H166 Q170 154 169 158 L168.5 160 Q167.75 163 172 163 H274 C279 163 282.5 160 284 155 L288.5 140 C290 135 288 132 282.5 132 H175 C159 132 149 120 154 104 L162 77 C167 60 180 51 195 51 Z"/>
        <path fill-rule="evenodd" transform="translate(-1 0)" d="M447.3 53.9 Q450 51 454 51 H485 Q488 51 489 54 L536.5 188 Q538 192 534 192 H503 Q500.5 192 499.5 189 L490 159 H388 L359 191 Q358 192 355.5 192 H325 Q321 192 324 188 Z M461 78 L411 134 H482 Z"/>
        <path transform="translate(2 0)" d="M615 51 H735 C750 51 760.5 61 756.5 75 L754 83 Q753 86 750 86 H725 Q721 86 722 82 L722.4 81 Q724 76 719 76 H623 C617 76 613.8 79 612 85 L591 155 C589.2 161 591 163 597 163 H691 C695 163 698 160 699 157 Q700 154 703 154 H729 Q734 154 732.5 158 L729.5 168 C725.3 182 712 192 696 192 H581 C564 192 551 181 556 164 L581 81 C586.7 62 600 51 615 51 Z"/>
        <path transform="translate(2 0)" d="M816 51 H955 Q960 51 958.5 56 L953.5 72 Q952.25 76 948 76 H823 C818 76 815 79 813.5 84 L807.5 104 Q807 106 810 106 H907 Q912 106 910.5 111 L905.5 128 Q904.3 132 900 132 H804 Q801 132 800 135 L793 158 Q791.5 163 797 163 H922 Q927 163 925.5 168 L919.5 188 Q918.3 192 914 192 H780 C764 192 752.4 181 757.5 164 L784 76 C788.5 61 800 51 816 51 Z"/>
      </g>
      <g transform="translate(-30 -12.5)">
        <path fill="var(--sace-stripe1)" d="M147 214 H389 Q393 214 392 218 L387 232 Q386 235 382 235 H140 Q137 235 138 231 L143 218 Q144 214 147 214 Z"/>
        <path fill="var(--sace-stripe2)" d="M416 214 H658 Q662 214 661 218 L656 232 Q655 235 651 235 H409 Q406 235 407 231 L412 218 Q413 214 416 214 Z"/>
        <path fill="var(--sace-stripe3)" d="M685 214 H927 Q931 214 930 218 L925 232 Q924 235 920 235 H678 Q675 235 676 231 L681 218 Q682 214 685 214 Z"/>
      </g>
    </svg>
    <h1 id="auth-gate-title" class="auth-card-title">Sign in to SACE</h1>
    <p id="gate-message" class="auth-card-sub" role="status">Enter your bearer token to connect.</p>
    <form id="auth-gate-form" class="auth-card-form">
      <label for="gate-token">Bearer token</label>
      <input id="gate-token" class="field-input" type="password" autocomplete="off" spellcheck="false" required>
      <button class="btn btn-primary" type="submit">Sign in</button>
    </form>
    <p class="auth-tip">Run <code>sace ui --no-open</code> on the server host for a sign-in link.</p>
  </div>
</section>

<main id="details" class="shell" hidden>
  <div id="panel-activity" role="tabpanel" aria-labelledby="tab-activity">
    <div class="context-strip">
      <h1 id="ctx-repo" class="context-repo">—</h1>
      <span id="ctx-head" class="context-ref"></span>
      <span id="ctx-facts" class="context-facts"></span>
      <div id="sync-chip" class="sync-chip" hidden>
        <svg id="sync-ring" class="sync-ring" viewBox="0 0 18 18" aria-hidden="true">
          <circle class="sync-track" cx="9" cy="9" r="7"></circle>
          <circle id="sync-ring-progress" class="sync-progress" cx="9" cy="9" r="7"></circle>
        </svg>
        <span id="sync-ref"></span>
        <span id="sync-state"></span>
        <span id="sync-when"></span>
      </div>
    </div>
    <div class="kpi-grid">
      <article class="kpi-card">
        <h2 class="kpi-label">ACTIVE AGENTS</h2>
        <div class="kpi-value"><strong id="kpi-agents-num">—</strong><span id="kpi-agents-badge" class="kpi-badge"></span></div>
        <p id="kpi-agents-sub" class="kpi-subtitle"></p>
        <div id="kpi-agents-bars" class="kpi-bars" aria-hidden="true"></div>
      </article>
      <article class="kpi-card">
        <h2 class="kpi-label">COMMIT VELOCITY</h2>
        <div class="kpi-value"><strong id="kpi-velocity-num">—</strong><span id="kpi-velocity-badge" class="kpi-badge"></span></div>
        <p id="kpi-velocity-sub" class="kpi-subtitle"></p>
        <div id="kpi-velocity-bars" class="kpi-bars" aria-hidden="true"></div>
      </article>
      <article class="kpi-card">
        <h2 class="kpi-label">MCP LATENCY</h2>
        <div class="kpi-value"><strong id="kpi-latency-num">—</strong><span id="kpi-latency-badge" class="kpi-badge"></span></div>
        <p id="kpi-latency-sub" class="kpi-subtitle"></p>
        <div id="kpi-latency-bars" class="kpi-bars" aria-hidden="true"></div>
      </article>
      <article class="kpi-card">
        <h2 class="kpi-label">MCP TOKENS</h2>
        <div class="kpi-value"><strong id="kpi-compute-num">—</strong></div>
        <p id="kpi-compute-sub" class="kpi-subtitle"></p>
        <div id="kpi-compute-bars" class="kpi-bars" aria-hidden="true"></div>
      </article>
    </div>
    <div class="activity-split">
      <section class="graph-card" aria-labelledby="graph-title">
        <header class="card-head">
          <h2 id="graph-title">Branches &amp; merges</h2>
          <span id="graph-scroll-badge" class="scroll-badge" hidden></span>
          <div class="seg-toggle" role="group" aria-label="Show branches">
            <button id="graph-mode-active" type="button" aria-pressed="true">Active</button>
            <button id="graph-mode-all" type="button" aria-pressed="false" aria-label="All branches">All</button>
          </div>
          <button id="branches-open-btn" class="btn" type="button" aria-haspopup="dialog">Branches</button>
        </header>
        <div id="graph-viewport" class="graph-viewport">
          <div class="graph-rail-head">BRANCH (PINNED)</div>
          <div id="graph-time-axis" class="graph-time-axis"></div>
          <div id="graph-rail-main" class="graph-rail-main"></div>
          <div id="graph-main-sticky" class="graph-main-sticky"><svg id="graph-main-svg" aria-label="Pinned branch"></svg></div>
          <div id="graph-rail-lanes" class="graph-rail-lanes"></div>
          <div id="graph-seam" class="graph-seam" aria-hidden="true"></div>
          <div id="graph-scroll-body" class="graph-scroll-body">
            <svg id="graph-svg" aria-label="Branch history"></svg>
            <div id="dag-tooltip" role="tooltip" hidden></div>
            <div id="dag-empty" hidden>Waiting for branch history…</div>
          </div>
          <button id="graph-jump-latest" class="jump-latest-btn" type="button" hidden>Jump to latest →</button>
        </div>
        <footer class="graph-footer">
          <span>TIMELINE</span>
          <div id="minimap-track" class="minimap-track" aria-label="Commit timeline">
            <div id="minimap-ticks" aria-hidden="true"></div>
            <div id="minimap-window" class="minimap-window" aria-hidden="true"></div>
          </div>
          <span id="minimap-label" class="minimap-label"></span>
          <div id="legend-agents"></div>
        </footer>
      </section>

      <section class="feed-card" aria-labelledby="feed-title">
        <header class="feed-header">
          <h2 id="feed-title">Recent commits</h2>
          <span id="feed-count" class="feed-count"></span>
          <span class="feed-live" role="status">
            <span id="activity-dot" class="dot"></span><span id="activity-label"></span>
          </span>
          <button id="activity-auth-btn" class="btn" type="button" hidden>Connect</button>
        </header>
        <ol id="feed" class="feed-list"></ol>
        <div id="feed-empty" hidden>Waiting for commits…</div>
      </section>
    </div>
  </div>

  <div id="panel-server" class="server-page" role="tabpanel" aria-labelledby="tab-server" hidden>
    <div class="bento-top">
      <section class="bento-card" aria-labelledby="runtime-title">
        <header class="bento-header">
          <h2 id="runtime-title">Server process &amp; workers</h2>
          <span id="rt-uptime"></span>
        </header>
        <div class="metric-grid">
          <div class="metric-tile">
            <h3 class="tile-label">CPU</h3>
            <strong id="rt-cpu" class="tile-value">—</strong>
            <p id="rt-cpu-sub" class="tile-subtitle"></p>
            <svg id="cpu-spark" class="tile-spark" aria-hidden="true" viewBox="0 0 120 32"></svg>
          </div>
          <div class="metric-tile">
            <h3 class="tile-label">RAM</h3>
            <strong id="rt-ram" class="tile-value">—</strong>
            <p id="rt-ram-sub" class="tile-subtitle"></p>
            <svg id="ram-spark" class="tile-spark" aria-hidden="true" viewBox="0 0 120 32"></svg>
          </div>
          <div class="metric-tile">
            <h3 class="tile-label">Workers</h3>
            <strong id="rt-workers" class="tile-value">—</strong>
            <p id="rt-workers-sub" class="tile-subtitle"></p>
            <div id="worker-slots" aria-hidden="true"></div>
          </div>
          <div class="metric-tile">
            <h3 class="tile-label">Transactions</h3>
            <strong id="rt-tx" class="tile-value">—</strong>
            <p id="rt-tx-sub" class="tile-subtitle"></p>
            <svg id="tx-spark" class="tile-spark" aria-hidden="true" viewBox="0 0 120 32"></svg>
          </div>
        </div>
        <details id="ram-breakdown" class="ram-breakdown" hidden>
          <summary><span>Adapter memory breakdown</span><span class="ram-caret" aria-hidden="true">▾</span><span id="ram-breakdown-total" class="ram-breakdown-total"></span></summary>
          <ul id="ram-groups" class="ram-groups"></ul>
        </details>
      </section>

      <section class="bento-card" aria-labelledby="budget-title">
        <header class="bento-header">
          <h2 id="budget-title">Memory budget governor</h2>
          <span id="budget-pressure"></span>
        </header>
        <div class="memory-body">
          <div class="memory-summary"><strong id="budget-used" class="memory-value">—</strong> <span id="budget-of"></span></div>
          <div id="budget-bar" class="seg-meter-track" aria-hidden="true">
            <span id="budget-seg-fast" class="seg-fast"></span>
            <span id="budget-seg-compile" class="seg-compile"></span>
            <span id="budget-seg-test" class="seg-test"></span>
          </div>
          <ul id="lanes-list" class="lane-list"></ul>
        </div>
      </section>
    </div>

    <section class="machines-card" aria-labelledby="machines-title">
      <header class="machines-header">
        <h2 id="machines-title">Connected machines &amp; agents</h2>
        <span id="machines-count"></span>
      </header>
      <div id="machines-grid" class="machines-grid"></div>
    </section>

    <div class="bento-bottom">
      <section class="bento-card" aria-labelledby="repos-title">
        <header class="bento-header">
          <h2 id="repos-title">Repositories</h2>
          <button id="repo-add" class="btn" type="button" aria-haspopup="dialog">+ Add repository</button>
        </header>
        <div id="repos-list" class="repos-list"></div>
      </section>

      <section class="bento-card tools-card" aria-labelledby="tools-title">
        <header class="bento-header tools-header">
          <h2 id="tools-title">MCP tool calls</h2>
          <div id="tools-window" class="window-seg" role="group" aria-label="Telemetry window">
            <button id="tools-window-15m" type="button" aria-pressed="false">15m</button>
            <button id="tools-window-1h" type="button" aria-pressed="false">1h</button>
            <button id="tools-window-24h" type="button" aria-pressed="false">24h</button>
            <button id="tools-window-7d" type="button" aria-pressed="false">7d</button>
            <button id="tools-window-all" type="button" aria-pressed="true">All</button>
          </div>
        </header>
        <div class="tools-subhead">
          <p id="tools-span" class="tools-span"></p>
          <span id="tools-ratio" class="pill pill-neutral tools-ratio" hidden></span>
          <span id="tools-meta" class="tools-meta"></span>
        </div>
        <div id="tools-summary" class="tools-summary"></div>
        <div class="tools-activity-wrap">
          <div class="tools-activity-head">
            <span class="tools-stat-label">Activity over time</span>
            <span id="tools-activity-peak" class="tools-span"></span>
          </div>
          <div id="tools-activity" class="tools-activity" role="img" aria-label="Tool calls over time"></div>
        </div>
        <div class="tools-tabs" role="tablist" aria-label="Group tool calls">
          <button id="tools-view-tool" class="tools-tab" role="tab" type="button" aria-selected="true" aria-controls="tools-list">By tool</button>
          <button id="tools-view-agent" class="tools-tab" role="tab" type="button" aria-selected="false" aria-controls="agents-list" tabindex="-1">By agent</button>
        </div>
        <div id="tools-list" class="tools-list" role="tabpanel" aria-labelledby="tools-view-tool"></div>
        <div id="agents-list" class="agents-list" role="tabpanel" aria-labelledby="tools-view-agent" hidden></div>
      </section>
    </div>
  </div>
</main>

<div id="inspector-drawer" class="commit-drawer-wrap" hidden>
  <div id="commit-backdrop" class="commit-backdrop" aria-hidden="true"></div>
  <aside id="commit-drawer" class="commit-drawer" role="dialog" aria-modal="true" aria-labelledby="drawer-headline">
    <header class="drawer-head">
      <div class="drawer-head-top">
        <div class="drawer-breadcrumb">
          <button id="drawer-back" class="btn" type="button">← Back</button>
          <span id="drawer-sha"></span>
          <span id="drawer-parent-age"></span>
        </div>
        <div class="drawer-toolbar">
          <div class="segmented" role="group" aria-label="Diff view">
            <button id="diff-mode-unified" type="button" aria-pressed="true">Unified</button>
            <button id="diff-mode-split" type="button" aria-pressed="false">Split</button>
          </div>
          <button id="diff-wrap-btn" class="btn" type="button" aria-pressed="false">Wrap</button>
          <button id="drawer-prev" class="btn btn-icon" type="button" aria-label="Previous commit">←</button>
          <button id="drawer-next" class="btn btn-icon" type="button" aria-label="Next commit">→</button>
          <button id="drawer-close" class="btn btn-icon" type="button" aria-label="Close commit inspector">×</button>
        </div>
      </div>
      <div class="drawer-headline-row">
        <h2 id="drawer-headline" class="drawer-headline"></h2>
        <button id="drawer-notes-toggle" class="btn" type="button" aria-expanded="false" aria-controls="drawer-notes-body">Commit notes</button>
      </div>
      <div id="drawer-notes-body" class="drawer-notes-body" hidden></div>
      <div id="drawer-impact-strip" class="drawer-impact-strip"></div>
    </header>
    <div class="drawer-body">
      <nav class="outline-rail" aria-label="Changed symbols">
        <div class="outline-filters" role="group" aria-label="Filter changed symbols">
          <button id="outline-filter-all" type="button" aria-pressed="true">All</button>
          <button id="outline-filter-api" type="button" aria-pressed="false">API</button>
          <button id="outline-filter-logic" type="button" aria-pressed="false">Logic</button>
          <button id="outline-filter-tests" type="button" aria-pressed="false">Tests</button>
        </div>
        <div id="outline-list" class="outline-list"></div>
        <div id="outline-downstream" class="downstream-card"></div>
      </nav>
      <div id="diff-stage" class="diff-stage" role="region" aria-label="Commit diff"></div>
    </div>
  </aside>
</div>

<dialog id="add-dialog" class="dialog add-dialog" aria-labelledby="add-title">
  <form id="add-form">
    <header class="dialog-header">
      <h2 id="add-title">Add repository</h2>
      <button id="add-close" class="btn btn-icon" type="button" aria-label="Close add repository">×</button>
    </header>
    <div class="add-tabs" role="tablist" aria-label="Repository source">
      <button id="add-tab-git" role="tab" type="button" aria-selected="true" aria-controls="add-pane-git">Git URL</button>
      <button id="add-tab-folder" role="tab" type="button" aria-selected="false" aria-controls="add-pane-folder" tabindex="-1">Folder</button>
    </div>
    <div id="add-pane-git" role="tabpanel" aria-labelledby="add-tab-git">
      <label for="add-url">Git URL</label>
      <input id="add-url" class="field-input" type="text" spellcheck="false">
      <label for="add-git-token">Git token (optional)</label>
      <input id="add-git-token" class="field-input" type="password" autocomplete="off" spellcheck="false">
      <p>Converts this Git repo into a SACE database on the server.</p>
    </div>
    <div id="add-pane-folder" role="tabpanel" aria-labelledby="add-tab-folder" hidden>
      <div id="folder-dropzone" class="folder-dropzone">
        <p>Drop a repository folder here</p>
        <input id="folder-input" type="file" webkitdirectory multiple hidden>
        <button id="folder-pick-btn" class="btn" type="button">Choose folder</button>
      </div>
      <p id="folder-summary" role="status"></p>
      <p id="folder-limits">Skips only regenerable folders (.git, node_modules, target, .venv, dist, build). Streams all source files, large lockfiles, and binary assets in raw 5 MiB chunks to the server blob store (local or S3).</p>
      <label class="checkbox-row"><input id="folder-sync-deps" type="checkbox" checked><span>Sync dependencies after import (runs package manager so agents can search installed libraries)</span></label>
      <details class="server-path-details">
        <summary>Use a path on the server</summary>
        <label for="add-root">Repository path</label>
        <input id="add-root" class="field-input" type="text" spellcheck="false">
      </details>
    </div>
    <label for="add-id">Repository ID</label>
    <input id="add-id" class="field-input" type="text" spellcheck="false">
    <label for="add-interval">Sync interval</label>
    <select id="add-interval" class="field-input">
      <option value="0">Off (manual)</option>
      <option value="30">Every 30 seconds</option>
      <option value="120">Every 2 minutes</option>
      <option value="300">Every 5 minutes</option>
    </select>
    <p id="add-status" role="status"></p>
    <div class="dialog-actions">
      <button id="add-submit" class="btn btn-primary" type="submit">Add repository</button>
    </div>
  </form>
</dialog>

<dialog id="resolve-dialog" class="dialog resolve-dialog" aria-labelledby="resolve-title">
  <header class="dialog-header">
    <h2 id="resolve-title">Resolve sync conflict</h2>
    <button id="resolve-close" class="btn btn-icon" type="button" aria-label="Close conflict resolution">×</button>
  </header>
  <p id="resolve-summary" class="resolve-banner"></p>
  <fieldset class="resolve-options">
    <legend>Version to keep</legend>
    <label class="resolve-option"><input id="resolve-opt-git" type="radio" name="resolve-source" value="git"><span><strong>Use Git</strong><small>Reset SACE main to Git (creates backup branch)</small></span></label>
    <label class="resolve-option"><input id="resolve-opt-sace" type="radio" name="resolve-source" value="sace"><span><strong>Keep SACE</strong><small>Push SACE main to override Git conflicts</small></span></label>
  </fieldset>
  <p id="resolve-status" role="status"></p>
  <div class="dialog-actions">
    <button id="resolve-submit" class="btn btn-primary" type="button">Resolve conflict</button>
  </div>
</dialog>

<dialog id="branches-drawer" class="dialog branches-drawer" aria-labelledby="branches-count-title">
  <header class="branch-drawer-header">
    <h2 id="branches-count-title">Branches</h2>
    <button id="branches-close" class="btn btn-icon" type="button" aria-label="Close branches">×</button>
  </header>
  <div class="branch-drawer-controls">
    <input id="branches-search" class="field-input" type="search" aria-label="Search branches" placeholder="Search branches">
    <button id="branches-bulk-delete" class="btn" type="button" disabled>Delete selected</button>
  </div>
  <div id="branches-list" class="branches-list"></div>
  <p id="branches-status" role="status" hidden></p>
</dialog>
"#;

#[cfg(test)]
mod tests {
    use super::HTML_BODY;

    #[test]
    fn shell_uses_no_hash_literals() {
        assert!(!HTML_BODY.contains('#'));
    }

    #[test]
    fn shell_contains_required_hooks() {
        for id in [
            "tab-activity",
            "tab-server",
            "commit-drawer",
            "folder-dropzone",
            "folder-limits",
            "folder-input",
            "folder-pick-btn",
            "folder-summary",
            "folder-sync-deps",
            "add-dialog",
            "add-form",
            "add-submit",
            "add-status",
            "add-id",
            "resolve-dialog",
            "branches-drawer",
            "minimap-track",
            "graph-jump-latest",
            "kpi-compute-num",
            "ram-breakdown",
            "ram-groups",
            "tools-window-all",
            "tools-span",
            "tools-summary",
            "tools-activity",
            "tools-view-agent",
            "agents-list",
        ] {
            assert_eq!(
                HTML_BODY.matches(&format!("id=\"{id}\"")).count(),
                1,
                "expected exactly one element with id {id}"
            );
        }
    }

    #[test]
    fn token_kpi_card_has_single_metric_rhythm() {
        assert!(HTML_BODY.contains("MCP TOKENS"));
        assert!(!HTML_BODY.contains("TOKENS &amp; SERVER"));
        assert!(!HTML_BODY.contains("kpi-compute-badge"));
        for window in ["15m", "1h", "24h", "7d", "all"] {
            assert!(HTML_BODY.contains(&format!("id=\"tools-window-{window}\"")));
        }
    }

    #[test]
    fn folder_upload_help_matches_streaming_upload() {
        for copy in [
            "Skips only regenerable folders (.git, node_modules, target, .venv, dist, build).",
            "large lockfiles, and binary assets in raw 5 MiB chunks",
            "server blob store (local or S3)",
            r#"<input id="folder-sync-deps" type="checkbox" checked>"#,
            "Sync dependencies after import",
        ] {
            assert!(HTML_BODY.contains(copy), "missing upload help {copy}");
        }
        for stale in ["files over 2 MiB", "100 MiB / 10,000 files"] {
            assert!(!HTML_BODY.contains(stale), "stale upload limit {stale}");
        }
    }
}
