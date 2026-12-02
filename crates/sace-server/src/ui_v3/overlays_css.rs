pub(crate) const CSS: &str = r#"
/* Commit inspector */
.commit-drawer-wrap {
  position: fixed;
  inset: 0;
  z-index: 60;
}
.commit-backdrop,
.branches-backdrop {
  position: absolute;
  inset: 0;
  border: 0;
  background: color-mix(in srgb, var(--sace-slate-950) 44%, transparent);
}
dialog:not([open]) { display: none !important; }
.commit-drawer,
.branches-drawer {
  position: fixed;
  top: 0;
  right: 0;
  height: 100dvh;
  box-sizing: border-box;
  display: flex;
  flex-direction: column;
  background: var(--sace-bg-surface);
  border-left: 1px solid var(--sace-border-strong);
  color: var(--sace-fg-primary);
  box-shadow: -12px 0 32px color-mix(in srgb, var(--sace-slate-950) 18%, transparent);
}
.commit-drawer {
  width: min(1360px, calc(100vw - 48px));
}

/* Category palette: every tinted element reads its hue from --cat */
.commit-drawer [data-cat] { --cat: var(--sace-fg-muted); }
.commit-drawer [data-cat="api"] { --cat: var(--sace-brand-terracotta); }
.commit-drawer :is([data-cat="contract"], [data-cat="moved-edited"], [data-cat="modified"]) {
  --cat: var(--sace-brand-ochre);
}
.commit-drawer :is([data-cat="adapted"], [data-cat="ui"]) { --cat: var(--sace-brand-teal); }
.commit-drawer :is([data-cat="untouched"], [data-cat="tests"]) { --cat: var(--sace-sage-500); }
.commit-drawer :is([data-cat="moves"], [data-cat="git"], [data-cat="callers"]) {
  --cat: var(--sace-accent-secondary);
}
.commit-drawer [data-cat="logic"] { --cat: var(--sace-slate-500); }
.commit-drawer :is([data-cat="added"], [data-cat="ok"], [data-cat="clean"]) { --cat: var(--sace-diff-added); }
.commit-drawer [data-cat="deleted"] { --cat: var(--sace-diff-removed); }
.commit-drawer :is([data-cat="chores"], [data-cat="all"]) { --cat: var(--sace-fg-muted); }

.drawer-head {
  position: sticky;
  top: 0;
  z-index: 2;
  flex: none;
  display: grid;
  gap: var(--sace-space-2);
  padding: var(--sace-space-3) var(--sace-space-5);
  border-bottom: 1px solid var(--sace-border-strong);
  background: var(--sace-bg-surface);
}
.drawer-head-top,
.drawer-headline-row,
.drawer-toolbar,
.drawer-breadcrumb,
.drawer-impact-strip,
.sym-head,
.sym-callers,
.branch-stats,
.branch-actions,
.branch-bulk-bar {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: var(--sace-space-2);
}
.drawer-head-top {
  flex-wrap: nowrap;
  justify-content: space-between;
  gap: 12px;
}
.drawer-breadcrumb {
  min-width: 0;
  flex-wrap: nowrap;
}
.drawer-breadcrumb > span {
  white-space: nowrap;
  font-family: var(--sace-font-mono);
}
.drawer-toolbar {
  flex-wrap: nowrap;
  justify-content: flex-end;
}
.drawer-toolbar .segmented {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  padding: 2px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-inset);
}
.drawer-toolbar .segmented button,
.drawer-toolbar > .btn {
  height: 28px;
  white-space: nowrap;
  font-size: var(--sace-text-xs);
}
.drawer-toolbar .view-toggle button:is([aria-pressed="true"], .active) {
  color: var(--sace-accent-primary-text);
  font-weight: 700;
}
.drawer-breadcrumb,
.drawer-notes-toggle {
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
}
.drawer-headline-row {
  flex-wrap: nowrap;
  justify-content: space-between;
  gap: 12px;
}
.drawer-headline {
  min-width: 0;
  margin: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--sace-text-lg);
  font-weight: 700;
}
.drawer-notes-toggle,
.drawer-headline-row .btn {
  flex: none;
}
.drawer-notes-body {
  max-height: 22dvh;
  overflow: auto;
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-sm);
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.drawer-impact-strip {
  gap: 6px;
}
.drawer-impact-strip > *,
.sym-kind,
.sym-badge,
.sym-callers > *,
.caller-chip,
.cat-pill,
.branch-stats > *,
.folder-summary {
  padding: 2px var(--sace-space-2);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
  white-space: nowrap;
}
.drawer-impact-strip > [data-cat],
.sym-badge[data-cat],
.cat-pill[data-cat],
.caller-untouched .caller-chip {
  border: 1px solid color-mix(in srgb, var(--cat) 38%, transparent);
  background: color-mix(in srgb, var(--cat) 14%, transparent);
  color: color-mix(in srgb, var(--cat) 72%, var(--sace-fg-primary));
  font-weight: 600;
}
.drawer-impact-strip > [data-impact="git"] {
  text-transform: uppercase;
  letter-spacing: 0.04em;
}
.folder-summary {
  background: var(--sace-status-success-surface);
  color: var(--sace-status-success);
}
.drawer-body {
  display: grid;
  grid-template-columns: clamp(320px, 28vw, 400px) minmax(0, 1fr);
  flex: 1;
  min-height: 0;
}

/* Outline rail */
.outline-rail {
  min-height: 0;
  display: flex;
  flex-direction: column;
  background: var(--sace-bg-inset);
  border-right: 1px solid var(--sace-border-subtle);
}
.outline-filters {
  flex: none;
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  padding: 10px 12px;
  border-bottom: 1px solid var(--sace-border-subtle);
}
.outline-filters button,
.outline-filters button.filter-chip {
  flex: 0 1 auto;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  padding: 4px 8px;
  font-size: var(--sace-text-xs);
  white-space: nowrap;
  text-align: center;
}
.outline-filters .chip-label {
  white-space: nowrap;
}
.outline-filters .chip-count {
  flex: none;
  color: var(--sace-fg-muted);
  font: 10px/1.4 var(--sace-font-mono);
}
.outline-filters button[data-empty="true"]:not([aria-pressed="true"]) {
  opacity: 0.55;
}
.outline-filters button[data-cat]:is([aria-pressed="true"], .active) {
  box-shadow: inset 0 -2px 0 var(--cat);
}
.outline-list {
  flex: 1;
  min-height: 0;
  padding: var(--sace-space-2);
  overflow-y: auto;
}
.outline-group + .outline-group {
  margin-top: 10px;
  padding-top: 10px;
  border-top: 1px solid var(--sace-border-subtle);
}
.outline-section-label,
.sym-impact-label {
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
  font-weight: 700;
  letter-spacing: 0.05em;
  text-transform: uppercase;
}
.outline-section-label {
  padding: var(--sace-space-3) var(--sace-space-2) var(--sace-space-1);
}
.outline-section-label[data-cat] {
  color: color-mix(in srgb, var(--cat) 75%, var(--sace-fg-primary));
}
.outline-file-label {
  min-width: 0;
  padding: var(--sace-space-1) var(--sace-space-2);
  color: var(--sace-fg-primary);
  font-family: var(--sace-font-mono);
  letter-spacing: 0;
  text-transform: none;
}
.outline-file-text {
  min-width: 0;
  display: grid;
  gap: 2px;
}
.outline-file-name {
  color: var(--sace-fg-primary);
  font: 700 var(--sace-text-sm)/1.35 var(--sace-font-mono);
  overflow-wrap: anywhere;
}
.outline-file-dir {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--sace-fg-muted);
  font: 400 11px/1.4 var(--sace-font-mono);
}
.outline-item.outline-file-item {
  align-items: flex-start;
  padding-block: 6px;
}
.outline-file-item .outline-dot {
  margin-top: 6px;
}
.outline-item {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 5px var(--sace-space-2);
  border: 1px solid transparent;
  border-inline-start: 3px solid transparent;
  border-radius: var(--sace-radius-md);
  background: transparent;
  color: var(--sace-fg-primary);
  text-align: start;
  cursor: pointer;
}
.outline-item:hover {
  background: var(--sace-bg-elevated);
}
.outline-item:is(.active, [data-active="true"], [aria-current="true"]) {
  border-color: var(--sace-border-subtle);
  border-inline-start-color: var(--cat, var(--sace-accent-primary));
  background: var(--sace-bg-surface);
}
.outline-dot {
  flex: none;
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--cat, var(--sace-fg-muted));
}
.outline-name {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
}
.outline-tag {
  flex: none;
  margin-inline-start: auto;
  color: var(--sace-fg-muted);
  font-size: 10px;
}
.downstream-card {
  flex: none;
  margin: var(--sace-space-3);
  padding: var(--sace-space-3);
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-secondary);
}
.downstream-card:empty { display: none; }

/* Diff stage */
.diff-stage {
  min-width: 0;
  background: var(--sace-bg-canvas);
  overflow-y: auto;
  padding: 18px 20px;
  display: flex;
  flex-direction: column;
  gap: 16px;
}
.diff-note {
  margin: 0;
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-sm);
}
.sym-card {
  flex: none;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-lg);
  background: var(--sace-bg-surface);
  overflow: hidden;
}
.sym-block {
  border-inline-start: 3px solid var(--cat, var(--sace-border-strong));
}
.sym-card.active {
  box-shadow: 0 0 0 2px color-mix(in srgb, var(--cat, var(--sace-accent-primary)) 45%, transparent);
}
.sym-head,
.sym-impact {
  padding: var(--sace-space-2) var(--sace-space-4);
  border-bottom: 1px solid var(--sace-border-subtle);
}
.sym-head {
  gap: 6px;
  background: var(--sace-bg-elevated);
}
.sym-head-spacer {
  flex: 1;
}
.sym-name {
  font-family: var(--sace-font-mono);
  font-weight: 700;
  overflow-wrap: anywhere;
}
.sym-kind {
  font-family: var(--sace-font-mono);
}
.sym-path {
  color: var(--sace-fg-muted);
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
  overflow-wrap: anywhere;
}
.sym-badge[data-status="moved-edited"] {
  letter-spacing: 0.04em;
}
.sym-impact {
  display: grid;
  gap: var(--sace-space-2);
  background: var(--sace-bg-inset);
}
.sym-body {
  min-width: 0;
}

/* Contract signature diff */
.sig-diff,
.sym-signature {
  display: grid;
  gap: 2px;
  margin: 0;
  padding: var(--sace-space-2) var(--sace-space-3);
  border: 1px solid color-mix(in srgb, var(--cat, var(--sace-brand-ochre)) 34%, transparent);
  border-inline-start: 3px solid var(--cat, var(--sace-brand-ochre));
  border-radius: var(--sace-radius-sm);
  background: color-mix(in srgb, var(--cat, var(--sace-brand-ochre)) 6%, var(--sace-bg-surface));
  font: var(--sace-text-xs)/1.6 var(--sace-font-mono);
}
.sig-line {
  display: flex;
  gap: 8px;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.sig-line[data-kind="del"] { color: var(--sace-diff-removed); }
.sig-line[data-kind="add"] { color: var(--sace-diff-added); }

/* Caller impact */
.caller-impact {
  display: grid;
  grid-template-columns: minmax(0, 2fr) minmax(0, 1fr);
  gap: var(--sace-space-3);
}
.caller-impact > .sym-impact-label {
  grid-column: 1 / -1;
}
.caller-col {
  min-width: 0;
  display: grid;
  align-content: start;
  gap: 6px;
}
.caller-col:only-of-type {
  grid-column: 1 / -1;
}
.caller-col-head {
  color: color-mix(in srgb, var(--cat) 75%, var(--sace-fg-primary));
  font-size: var(--sace-text-xs);
  font-weight: 700;
}
.caller-item {
  border: 1px solid var(--sace-border-subtle);
  border-inline-start: 3px solid var(--cat, var(--sace-brand-teal));
  border-radius: var(--sace-radius-sm);
  background: var(--sace-bg-surface);
  overflow: hidden;
}
.caller-item .fold-toggle {
  border: 0;
  border-radius: 0;
  background: transparent;
}
.caller-item .fold-body {
  padding: 0;
  border-top: 1px solid var(--sace-border-subtle);
}
.caller-name {
  display: inline-flex;
  min-width: 0;
  align-items: baseline;
  gap: 8px;
}
.caller-path {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--sace-fg-muted);
  font-family: var(--sace-font-mono);
}
.caller-adapted .fold-toggle {
  font-family: var(--sace-font-mono);
}
.caller-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
}
.sym-callers > :is(a, button, code, .caller-chip),
.caller-chips .caller-chip {
  font-family: var(--sace-font-mono);
}

/* Folds (collapsed groups) */
.fold-toggle {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 12px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-inset);
  color: var(--sace-fg-secondary);
  font: var(--sace-text-xs)/1.5 var(--sace-font-sans);
  text-align: start;
  cursor: pointer;
}
.fold-toggle:hover {
  color: var(--sace-fg-primary);
}
.fold-caret {
  flex: none;
  width: 1ch;
  color: var(--sace-fg-muted);
}
.fold-label {
  min-width: 0;
  overflow-wrap: anywhere;
}
.fold-hint {
  flex: none;
  margin-inline-start: auto;
  color: var(--sace-accent-secondary-text);
  font-weight: 600;
}
.fold-body {
  display: grid;
  gap: 6px;
  padding-top: 6px;
}
.move-fold > .fold-toggle {
  border-style: dashed;
}
.pure-fold > .fold-toggle {
  border-color: color-mix(in srgb, var(--sace-accent-secondary) 40%, transparent);
  color: var(--sace-accent-secondary-text);
}
.reorder-fold > .fold-toggle {
  background: transparent;
  color: var(--sace-fg-muted);
}

/* Moves & refactors */
.move-detail {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  padding: var(--sace-space-2) var(--sace-space-4);
  border-bottom: 1px solid var(--sace-border-subtle);
  background: color-mix(in srgb, var(--cat) 6%, var(--sace-bg-surface));
  font-size: var(--sace-text-xs);
}
.move-detail > .fold {
  flex-basis: 100%;
}
.path-move,
.rename-badge,
.scope-pill,
.extract-flow {
  display: inline-flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  padding: 2px var(--sace-space-2);
  border: 1px solid color-mix(in srgb, var(--cat, var(--sace-accent-secondary)) 34%, transparent);
  border-radius: var(--sace-radius-pill);
  background: color-mix(in srgb, var(--cat, var(--sace-accent-secondary)) 10%, transparent);
  color: var(--sace-fg-primary);
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
  overflow-wrap: anywhere;
}
.extract-flow {
  border-radius: var(--sace-radius-md);
}
.flow-arrow,
.move-meta,
.net-delta {
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
}
.net-delta {
  font-family: var(--sace-font-mono);
}
.delta-del { color: var(--sace-diff-removed); }
.delta-add { color: var(--sace-diff-added); }
.move-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  padding: 6px 12px;
  border: 1px solid var(--sace-border-subtle);
  border-inline-start: 3px solid var(--cat, var(--sace-accent-secondary));
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-surface);
  font-size: var(--sace-text-xs);
}
.move-row.active {
  border-color: var(--cat, var(--sace-accent-secondary));
}
.relocate-label {
  display: inline-flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

/* Refactor topology */
.topo-strip {
  flex: none;
  display: grid;
  gap: var(--sace-space-3);
  padding: var(--sace-space-3) var(--sace-space-4);
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-lg);
  background: var(--sace-bg-surface);
}
.topo-card {
  display: grid;
  gap: var(--sace-space-2);
  padding: var(--sace-space-3);
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-inset);
}
.topo-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.topo-flow {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 56px minmax(0, 1fr);
  row-gap: 6px;
}
.topo-file {
  align-self: center;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  padding: 6px 10px;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-sm);
  background: var(--sace-bg-surface);
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
  overflow-wrap: anywhere;
}
.topo-flow[data-dir="split"] .topo-source,
.topo-flow[data-dir="merge"] .topo-target {
  border-color: color-mix(in srgb, var(--sace-accent-secondary) 55%, transparent);
  box-shadow: inset 3px 0 0 var(--sace-accent-secondary);
}
.topo-flow {
  --wire: color-mix(in srgb, var(--sace-accent-secondary) 60%, var(--sace-border-strong));
}
.topo-wire {
  position: relative;
  min-height: 38px;
}
.topo-wire::before {
  content: "";
  position: absolute;
  top: -3px;
  bottom: -3px;
  left: 50%;
  border-left: 2px solid var(--wire);
}
.topo-wire.wire-first::before { top: 50%; }
.topo-wire.wire-last::before { bottom: 50%; }
.topo-wire::after {
  content: "";
  position: absolute;
  top: 50%;
  left: 50%;
  right: 0;
  border-top: 2px solid var(--wire);
}
.topo-flow[data-dir="merge"] .topo-wire {
  transform: scaleX(-1);
}
.topo-stub {
  align-self: center;
  justify-self: start;
  width: 50%;
  border-top: 2px solid var(--wire);
}
.topo-flow[data-dir="merge"] .topo-stub {
  justify-self: end;
}
.topo-reloc {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  font-size: var(--sace-text-xs);
}

/* File-grouped view */
.file-card {
  flex: none;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-lg);
  background: var(--sace-bg-surface);
  overflow: clip;
}
.file-card-head {
  position: sticky;
  top: -18px;
  z-index: 1;
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  padding: var(--sace-space-2) var(--sace-space-4);
  border-bottom: 1px solid var(--sace-border-strong);
  background: var(--sace-bg-elevated);
}
.file-title {
  min-width: 0;
  overflow-wrap: anywhere;
  font-size: var(--sace-text-sm);
}
.file-dir {
  color: var(--sace-fg-muted);
}
.file-counts {
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
}
.chore-bar > .fold-toggle {
  border: 0;
  border-bottom: 1px dashed var(--sace-border-subtle);
  border-radius: 0;
  background: var(--sace-bg-inset);
  color: var(--sace-fg-muted);
}
.chore-bar > .fold-body {
  padding: var(--sace-space-2) var(--sace-space-3);
  border-bottom: 1px dashed var(--sace-border-subtle);
}
.file-card-body {
  display: grid;
  gap: 6px;
  padding: var(--sace-space-3);
}
.file-card .sym-card {
  border-color: var(--sace-border-subtle);
  border-inline-start-color: var(--cat, var(--sace-border-strong));
  border-radius: var(--sace-radius-md);
}
.unchanged-divider {
  color: var(--sace-fg-muted);
  font: var(--sace-text-xs)/1.4 var(--sace-font-mono);
  letter-spacing: 0.08em;
  text-align: center;
  opacity: 0.8;
}
.impact-section {
  display: grid;
  gap: var(--sace-space-3);
}
.impact-section-head {
  display: flex;
  align-items: center;
  gap: 8px;
  padding-bottom: 4px;
  border-bottom: 1px solid color-mix(in srgb, var(--cat) 35%, transparent);
  color: color-mix(in srgb, var(--cat) 75%, var(--sace-fg-primary));
  font-size: var(--sace-text-xs);
  font-weight: 700;
  letter-spacing: 0.05em;
}
.impact-section-count {
  padding: 0 6px;
  border-radius: var(--sace-radius-pill);
  background: color-mix(in srgb, var(--cat) 14%, transparent);
  font-family: var(--sace-font-mono);
}

/* Diff lines: subtle accent bars, bright token highlights */
.diff-table {
  display: block;
  width: 100%;
  overflow-x: auto;
  border-spacing: 0;
  font: 12px/1.6 var(--sace-font-mono);
}
.diff-table > :is(thead, tbody, tfoot) {
  display: table;
  width: 100%;
  border-spacing: 0;
}
.diff-ln-old,
.diff-ln-new {
  width: 4ch;
  padding-inline: var(--sace-space-2);
  border-inline-end: 1px solid var(--sace-border-subtle);
  color: var(--sace-fg-muted);
  text-align: end;
  vertical-align: top;
  user-select: none;
  font-variant-numeric: tabular-nums;
  opacity: 0.75;
}
.diff-line-code {
  padding: 0 10px;
  white-space: pre;
}
.diff-split .diff-line-code {
  width: 50%;
}
.dl-sign {
  display: inline-block;
  width: 2ch;
  color: var(--sace-fg-muted);
  user-select: none;
}
.diff-line-code.dl-add,
.diff-add {
  background: color-mix(in srgb, var(--sace-diff-added) 7%, transparent);
  box-shadow: inset 3px 0 0 color-mix(in srgb, var(--sace-diff-added) 75%, transparent);
}
.diff-line-code.dl-del,
.diff-del {
  background: color-mix(in srgb, var(--sace-diff-removed) 7%, transparent);
  box-shadow: inset 3px 0 0 color-mix(in srgb, var(--sace-diff-removed) 75%, transparent);
}
.dl-add .dl-sign { color: var(--sace-diff-added); }
.dl-del .dl-sign { color: var(--sace-diff-removed); }
.dl-empty {
  background: color-mix(in srgb, var(--sace-bg-inset) 70%, transparent);
}
.diff-line-code.dl-gap,
.diff-hunk td {
  padding: 2px 10px;
  background: var(--sace-bg-inset);
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
  letter-spacing: 0.06em;
  text-align: center;
}
.tok {
  padding: 0 1px;
  border-radius: 2px;
  color: inherit;
}
.tok-add {
  background: color-mix(in srgb, var(--sace-diff-added) 32%, transparent);
  box-shadow: 0 0 0 1px color-mix(in srgb, var(--sace-diff-added) 40%, transparent);
}
.tok-del {
  background: color-mix(in srgb, var(--sace-diff-removed) 30%, transparent);
  box-shadow: 0 0 0 1px color-mix(in srgb, var(--sace-diff-removed) 40%, transparent);
  text-decoration: line-through;
  text-decoration-color: color-mix(in srgb, var(--sace-diff-removed) 60%, transparent);
}
.commit-drawer[data-wrap="true"] .diff-line-code {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.commit-drawer[data-wrap="true"] .diff-table {
  overflow-x: visible;
}
.diff-split-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
}
.diff-split-grid > * {
  min-width: 0;
  overflow-x: auto;
}
.diff-split-grid > :nth-child(2) {
  border-inline-start: 1px solid var(--sace-border-subtle);
}

/* Dialogs and branches */
.dialog,
.add-dialog,
.resolve-dialog {
  box-sizing: border-box;
  width: min(620px, calc(100vw - 32px));
  max-height: calc(100dvh - 32px);
  padding: var(--sace-space-6);
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-xl);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
  box-shadow: 0 20px 56px color-mix(in srgb, var(--sace-slate-950) 28%, transparent);
  overflow: auto;
}
.dialog::backdrop,
.add-dialog::backdrop,
.resolve-dialog::backdrop {
  background: color-mix(in srgb, var(--sace-slate-950) 48%, transparent);
  backdrop-filter: blur(4px);
}
.dialog-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: var(--sace-space-1);
}
.dialog-header h2 {
  margin: 0;
  font-size: var(--sace-text-lg);
  font-weight: 700;
}
.add-dialog form,
.add-dialog [role="tabpanel"],
.resolve-dialog[open] {
  display: grid;
  gap: var(--sace-space-3);
}
.add-dialog label,
.server-path-details label {
  display: block;
  margin: var(--sace-space-1) 0 calc(var(--sace-space-2) * -1);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
  font-weight: 600;
}
.add-dialog [role="tabpanel"] > p,
.folder-dropzone > p {
  margin: 0;
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
}
.dialog [role="status"],
.branches-drawer [role="status"] {
  margin: 0;
  font-size: var(--sace-text-xs);
}
.dialog [role="status"]:empty,
.branches-drawer [role="status"]:empty {
  display: none;
}
.dialog-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--sace-space-2);
  padding-top: var(--sace-space-2);
  border-top: 1px solid var(--sace-border-subtle);
}
.dialog-tabs,
.add-tabs,
.resolve-tabs {
  display: grid;
  grid-auto-columns: minmax(0, 1fr);
  grid-auto-flow: column;
  gap: var(--sace-space-1);
  padding: var(--sace-space-1);
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-inset);
}
:is(.dialog-tabs, .add-tabs, .resolve-tabs, .drawer-toolbar, .outline-filters) button {
  padding: var(--sace-space-1) var(--sace-space-2);
  border: 1px solid transparent;
  border-radius: var(--sace-radius-sm);
  background: transparent;
  color: var(--sace-fg-secondary);
}
:is(.dialog-tabs, .add-tabs, .resolve-tabs, .drawer-toolbar, .outline-filters)
  button:is([aria-selected="true"], [aria-pressed="true"], .active, :hover:enabled) {
  border-color: var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
}
.folder-dropzone {
  display: grid;
  justify-items: center;
  gap: var(--sace-space-3);
  padding: var(--sace-space-6) var(--sace-space-4);
  border: 1px dashed var(--sace-border-strong);
  border-radius: var(--sace-radius-lg);
  background: var(--sace-bg-canvas);
  text-align: center;
}
.folder-dropzone[data-drag="true"] {
  border-color: var(--sace-accent-secondary);
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
}
.folder-summary {
  display: inline-flex;
  align-items: center;
  gap: var(--sace-space-2);
  max-width: 100%;
  overflow-wrap: anywhere;
}
.server-path-details {
  display: grid;
  gap: var(--sace-space-2);
  padding-top: var(--sace-space-3);
  border-top: 1px solid var(--sace-border-subtle);
}
.server-path-details > summary {
  cursor: pointer;
  font-size: var(--sace-text-xs);
  font-weight: 600;
  color: var(--sace-accent-secondary-text);
}
.server-path-details[open] > summary {
  margin-bottom: var(--sace-space-1);
}
.resolve-banner {
  margin: 0;
  padding: var(--sace-space-3);
  border-inline-start: 3px solid var(--sace-status-danger);
  border-radius: var(--sace-radius-md);
  background: var(--sace-status-danger-surface);
  color: var(--sace-status-danger);
  font-size: var(--sace-text-sm);
}
.resolve-banner:empty { display: none; }
.resolve-options {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: var(--sace-space-3);
  margin: 0;
  padding: 0;
  border: 0;
}
.resolve-options legend {
  margin-bottom: var(--sace-space-2);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
  font-weight: 600;
}
.resolve-option {
  display: flex;
  align-items: flex-start;
  gap: var(--sace-space-2);
  padding: var(--sace-space-3);
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-canvas);
  color: var(--sace-fg-primary);
  text-align: start;
  cursor: pointer;
}
.resolve-option span {
  display: grid;
  gap: 2px;
}
.resolve-option small {
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
  font-weight: 400;
}
.resolve-option[data-selected="true"],
.resolve-option:hover:enabled {
  border-color: var(--sace-accent-primary);
  background: var(--sace-accent-primary-surface);
}
.branches-drawer {
  z-index: 61;
  width: min(560px, 100vw);
  max-height: none;
  margin: 0;
  padding: 0;
  border: 0;
  border-left: 1px solid var(--sace-border-strong);
  border-radius: 0;
  inset-inline-start: auto;
}
.branch-drawer-header,
.branch-bulk-bar,
.branch-row {
  padding: var(--sace-space-3) var(--sace-space-5);
  border-bottom: 1px solid var(--sace-border-subtle);
}
.branch-drawer-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}
.branch-drawer-header h2 {
  margin: 0;
  font-size: var(--sace-text-lg);
  font-weight: 700;
}
.branch-drawer-controls {
  display: flex;
  align-items: center;
  gap: var(--sace-space-2);
  padding: var(--sace-space-3) var(--sace-space-5);
  border-bottom: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-inset);
}
.branch-drawer-controls .field-input { flex: 1; min-width: 0; }
.branch-drawer-controls .btn { flex: none; white-space: nowrap; }
.branch-list,
.branches-list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
}
.branch-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--sace-space-2);
}
.branch-name {
  margin-inline-end: auto;
  color: var(--sace-fg-primary);
  font-weight: 600;
  overflow-wrap: anywhere;
}
.branch-sha,
.branch-meta {
  color: var(--sace-fg-muted);
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
}
.branch-row .stat-add {
  background: var(--sace-diff-added-surface);
  color: var(--sace-diff-added);
}
.branch-row .stat-mod {
  background: var(--sace-diff-modified-surface);
  color: var(--sace-diff-modified);
}
.branch-row .stat-del {
  background: var(--sace-diff-removed-surface);
  color: var(--sace-diff-removed);
}
.branch-row .stat-ahead {
  background: var(--sace-status-info-surface);
  color: var(--sace-status-info);
}
.branch-actions button,
.branch-bulk-bar button {
  padding: var(--sace-space-1) var(--sace-space-2);
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
}
.branch-actions .branch-delete,
.branch-bulk-bar button {
  color: var(--sace-status-danger);
}
.branch-actions .branch-delete:hover:enabled,
.branch-bulk-bar button:hover:enabled {
  background: var(--sace-status-danger-surface);
}
.branches-drawer input[type="checkbox"] {
  accent-color: var(--sace-accent-primary);
}

/* Sign-in gate */
.auth-gate {
  position: relative;
  box-sizing: border-box;
  min-height: 100dvh;
  display: grid;
  place-items: center;
  padding: 64px var(--sace-space-4);
  background: var(--sace-bg-canvas);
  color: var(--sace-fg-primary);
}
.gate-theme-btn {
  position: absolute;
  inset-block-start: var(--sace-space-4);
  inset-inline-end: var(--sace-space-4);
}
.auth-card {
  box-sizing: border-box;
  width: min(420px, 100%);
  display: grid;
  gap: var(--sace-space-4);
  padding: var(--sace-space-8);
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-xl);
  background: var(--sace-bg-surface);
  box-shadow: 0 12px 32px color-mix(in srgb, var(--sace-slate-950) 12%, transparent);
}
.auth-wordmark,
.auth-card .wordmark {
  color: var(--sace-fg-primary);
  font-size: var(--sace-text-3xl);
  font-weight: 700;
}
.auth-card form {
  display: grid;
  gap: var(--sace-space-3);
}
.auth-card input:not([type="hidden"]),
.branches-drawer input:not([type="checkbox"], [type="hidden"]),
:is(.add-dialog, .resolve-dialog) input:not([type="checkbox"], [type="radio"], [type="hidden"], [type="file"]) {
  box-sizing: border-box;
  width: 100%;
  padding: var(--sace-space-2) var(--sace-space-3);
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-canvas);
  color: var(--sace-fg-primary);
  font: inherit;
}
.auth-card :is(.auth-submit, button[type="submit"]) {
  width: 100%;
  padding: var(--sace-space-2) var(--sace-space-3);
  border: 1px solid transparent;
  border-radius: var(--sace-radius-md);
  background: var(--sace-accent-primary);
  color: var(--sace-fg-on-accent);
  font: inherit;
  font-weight: 700;
}
.auth-card :is(.auth-submit, button[type="submit"]):hover:enabled {
  background: var(--sace-accent-primary-hover);
}
.auth-tip {
  margin: 0;
  padding: var(--sace-space-2) var(--sace-space-3);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-inset);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
}
.auth-tip code {
  font-family: var(--sace-font-mono);
}
:is(.commit-drawer-wrap, .branches-drawer, .dialog, .add-dialog, .resolve-dialog, .auth-gate)
  :focus-visible {
  outline: 2px solid var(--sace-focus-ring);
  outline-offset: 2px;
}
:is(.commit-drawer-wrap, .branches-drawer, .dialog, .add-dialog, .resolve-dialog, .auth-gate)[hidden],
:is(.commit-drawer-wrap, .branches-drawer, .dialog, .add-dialog, .resolve-dialog, .auth-gate) [hidden] {
  display: none;
}

@media (max-width: 820px) {
  .commit-drawer {
    width: 100vw;
  }
  .drawer-body {
    grid-template-columns: minmax(0, 1fr);
    grid-template-rows: auto minmax(0, 1fr);
  }
  .outline-rail {
    max-height: min(32dvh, 260px);
    border-right: 0;
    border-bottom: 1px solid var(--sace-border-subtle);
  }
}

@media (max-width: 760px) {
  .diff-stage {
    padding: var(--sace-space-3);
  }
  .file-card-head {
    top: calc(var(--sace-space-3) * -1);
  }
  .drawer-head-top {
    flex-wrap: wrap;
  }
  .drawer-toolbar {
    flex-wrap: wrap;
    justify-content: flex-start;
  }
  .caller-impact {
    grid-template-columns: minmax(0, 1fr);
  }
  .topo-flow {
    grid-template-columns: minmax(0, 1fr) 32px minmax(0, 1fr);
  }
}

@media (max-width: 480px) {
  .resolve-options {
    grid-template-columns: 1fr;
  }
}
"#;

#[cfg(test)]
mod tests {
    use super::CSS;

    #[test]
    fn overlays_use_apollo_tokens_without_hex_colors() {
        assert!(!CSS.contains('#'));
    }

    #[test]
    fn overlays_define_drawer_dialog_and_gate_selectors() {
        for selector in [
            ".commit-drawer-wrap",
            ".commit-backdrop",
            ".drawer-impact-strip",
            ".outline-rail",
            ".outline-item",
            ".downstream-card",
            ".diff-stage",
            ".sym-impact",
            ".diff-ln-old",
            ".diff-ln-new",
            r#".commit-drawer[data-wrap="true"] .diff-line-code"#,
            ".diff-split-grid",
            ".dialog::backdrop",
            ".add-dialog",
            r#".folder-dropzone[data-drag="true"]"#,
            ".folder-summary",
            ".server-path-details",
            ".resolve-banner",
            r#".resolve-option[data-selected="true"]"#,
            ".branches-drawer",
            ".branch-bulk-bar",
            ".auth-gate",
            ".gate-theme-btn",
            ".auth-card",
        ] {
            assert!(CSS.contains(selector), "missing selector {selector}");
        }
    }

    #[test]
    fn overlays_style_diff_inspector_v4_surfaces() {
        for selector in [
            ".outline-filters",
            ".outline-file-label",
            ".sym-block",
            ".sig-diff",
            ".caller-impact",
            ".caller-adapted",
            ".fold-toggle",
            ".pure-fold",
            ".reorder-fold",
            ".move-detail",
            ".extract-flow",
            ".scope-pill",
            ".topo-strip",
            ".topo-flow",
            ".topo-wire",
            r#".topo-flow[data-dir="merge"] .topo-wire"#,
            ".file-card-head",
            ".chore-bar",
            ".unchanged-divider",
            ".impact-section-head",
            ".tok-add",
            ".tok-del",
            ".dl-gap",
            r#".commit-drawer [data-cat="api"]"#,
        ] {
            assert!(CSS.contains(selector), "missing selector {selector}");
        }
        for token in [
            "--sace-brand-terracotta",
            "--sace-brand-ochre",
            "--sace-brand-teal",
            "--sace-sage-500",
        ] {
            assert!(CSS.contains(token), "missing Apollo token {token}");
        }
    }
}
