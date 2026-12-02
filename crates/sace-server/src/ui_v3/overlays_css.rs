pub(crate) const CSS: &str = r#"
/* Commit inspector */
.commit-drawer-wrap {
  position: fixed;
  inset: 0;
  z-index: 40;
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
  top: var(--topbar-height);
  right: 0;
  height: calc(100dvh - var(--topbar-height));
  box-sizing: border-box;
  display: flex;
  flex-direction: column;
  background: var(--sace-bg-surface);
  border-left: 1px solid var(--sace-border-strong);
  color: var(--sace-fg-primary);
  box-shadow: -12px 0 32px color-mix(in srgb, var(--sace-slate-950) 18%, transparent);
}
.commit-drawer {
  width: min(1120px, calc(100vw - 88px));
}
.drawer-head {
  position: sticky;
  top: 0;
  z-index: 1;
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
.outline-filters,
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
  justify-content: space-between;
  gap: 12px;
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
.drawer-impact-strip > *,
.sym-kind,
.sym-badge,
.sym-callers > *,
.branch-stats > *,
.folder-summary {
  padding: 2px var(--sace-space-2);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
}
.drawer-impact-strip [data-impact="contract"],
.drawer-impact-strip [data-impact="callers"],
.sym-badge[data-status="contract"] {
  background: var(--sace-status-warning-surface);
  color: var(--sace-status-warning);
}
.drawer-impact-strip [data-impact="clean"],
.sym-badge[data-status="added"],
.folder-summary {
  background: var(--sace-status-success-surface);
  color: var(--sace-status-success);
}
.drawer-body {
  display: grid;
  grid-template-columns: 286px minmax(0, 1fr);
  flex: 1;
  min-height: 0;
}
.outline-rail {
  min-height: 0;
  display: flex;
  flex-direction: column;
  background: var(--sace-bg-inset);
  border-right: 1px solid var(--sace-border-subtle);
}
.outline-filters {
  flex: none;
  flex-wrap: nowrap;
  gap: 4px;
  padding: 10px 12px;
  border-bottom: 1px solid var(--sace-border-subtle);
}
.outline-filters button {
  flex: 1 1 auto;
  padding: 4px 6px;
  font-size: var(--sace-text-xs);
  white-space: nowrap;
  text-align: center;
}
.outline-list {
  flex: 1;
  min-height: 0;
  padding: var(--sace-space-2);
  overflow-y: auto;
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
.outline-section-label:is([data-section="contract"], [data-section="api"], .warning) {
  color: var(--sace-status-warning);
}
.outline-item {
  width: 100%;
  padding: var(--sace-space-2);
  border: 1px solid transparent;
  border-inline-start: 3px solid transparent;
  border-radius: var(--sace-radius-md);
  background: transparent;
  color: var(--sace-fg-primary);
  text-align: start;
  overflow-wrap: anywhere;
}
.outline-item:hover {
  background: var(--sace-bg-elevated);
}
.outline-item:is(.active, [data-active="true"], [aria-current="true"]) {
  border-color: var(--sace-border-subtle);
  border-inline-start-color: var(--sace-accent-primary);
  background: var(--sace-bg-surface);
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
.diff-stage {
  min-width: 0;
  background: var(--sace-bg-canvas);
  overflow-y: auto;
  padding: 18px 20px;
  display: flex;
  flex-direction: column;
  gap: 16px;
}
.sym-card {
  flex: none;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-lg);
  background: var(--sace-bg-surface);
  overflow: hidden;
}
.sym-head,
.sym-impact {
  padding: var(--sace-space-3) var(--sace-space-4);
  border-bottom: 1px solid var(--sace-border-subtle);
}
.sym-head {
  background: var(--sace-bg-elevated);
}
.sym-name {
  font-family: var(--sace-font-mono);
  font-weight: 700;
  overflow-wrap: anywhere;
}
.sym-path {
  color: var(--sace-fg-muted);
  font: var(--sace-text-xs)/1.5 var(--sace-font-mono);
  overflow-wrap: anywhere;
}
.sym-impact {
  display: grid;
  gap: var(--sace-space-2);
  background: var(--sace-bg-inset);
}
.sym-signature {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 8px;
  margin: 0;
  padding: var(--sace-space-2);
  border-inline-start: 3px solid var(--sace-status-warning);
  border-radius: var(--sace-radius-sm);
  background: var(--sace-status-warning-surface);
  color: var(--sace-status-warning);
  font: var(--sace-text-xs)/1.6 var(--sace-font-mono);
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.sym-callers > :is(a, button, code, .caller-chip) {
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
}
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
}
.diff-line-code {
  padding: 1px 10px;
  white-space: pre;
}
.diff-add {
  background: var(--sace-diff-added-surface);
  color: var(--sace-diff-added);
}
.diff-del {
  background: var(--sace-diff-removed-surface);
  color: var(--sace-diff-removed);
}
.diff-hunk {
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
}
.diff-hunk td {
  padding: 4px 10px;
  font-weight: 600;
}
.commit-drawer[data-wrap="true"] .diff-line-code {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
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
  z-index: 41;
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

@media (max-width: 760px) {
  .commit-drawer {
    width: 100vw;
  }
  .drawer-body {
    grid-template-columns: minmax(0, 1fr);
    grid-template-rows: auto minmax(0, 1fr);
  }
  .outline-rail {
    max-height: min(28dvh, 220px);
    border-right: 0;
    border-bottom: 1px solid var(--sace-border-subtle);
  }
  .diff-stage {
    padding: var(--sace-space-3);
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
}
