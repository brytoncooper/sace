pub(crate) const CSS: &str = r#"
:root,
:root[data-theme="light"] {
  --sace-bg-canvas: var(--sace-paper-50);
  --sace-bg-surface: var(--sace-paper-0);
  --sace-bg-elevated: var(--sace-paper-0);
  --sace-bg-inset: var(--sace-paper-100);
  --sace-graph-bg: var(--sace-paper-0);  --ui-graph-bg: var(--sace-paper-0);
  --sace-border-subtle: var(--sace-paper-300);
  --sace-border-strong: var(--sace-paper-400);
  --lane-0: var(--sace-terracotta-600);
  --lane-1: var(--sace-teal-700);
  --lane-2: var(--sace-ochre-700);
  --lane-3: var(--sace-sage-700);
  --lane-4: var(--sace-crimson-600);
  --bar-height: 100%;
  --lane-height: 78px;
  --lane-color: var(--sace-accent-secondary);
  --topbar-height: 60px;
  --shell-gutter: 24px;
  --card-shadow: 0 2px 8px color-mix(in srgb, var(--sace-slate-950) 7%, transparent);
}
:root[data-theme="dark"] {
  --sace-bg-canvas: var(--sace-slate-950);
  --sace-bg-surface: var(--sace-slate-900);
  --sace-bg-elevated: var(--sace-slate-850);
  --sace-bg-inset: var(--sace-slate-950);
  --sace-graph-bg: var(--sace-slate-950);  --ui-graph-bg: var(--sace-slate-950);
  --sace-border-subtle: var(--sace-slate-800);
  --sace-border-strong: var(--sace-slate-700);
  --lane-0: var(--sace-stripe1);
  --lane-1: var(--sace-teal-400);
  --lane-2: var(--sace-ochre-400);
  --lane-3: var(--sace-sage-400);
  --lane-4: var(--sace-crimson-400);
}
@media (prefers-color-scheme: dark) {
  :root:not([data-theme="light"]) {
    --sace-bg-canvas: var(--sace-slate-950);
    --sace-bg-surface: var(--sace-slate-900);
    --sace-bg-elevated: var(--sace-slate-850);
    --sace-bg-inset: var(--sace-slate-950);
    --sace-graph-bg: var(--sace-slate-950);    --ui-graph-bg: var(--sace-slate-950);
    --sace-border-subtle: var(--sace-slate-800);
    --sace-border-strong: var(--sace-slate-700);
    --lane-0: var(--sace-stripe1);
    --lane-1: var(--sace-teal-400);
    --lane-2: var(--sace-ochre-400);
    --lane-3: var(--sace-sage-400);
    --lane-4: var(--sace-crimson-400);
  }
}

*, *::before, *::after { box-sizing: border-box; }
body {
  margin: 0;
  background: var(--sace-bg-canvas);
  color: var(--sace-fg-primary);
  font: var(--sace-text-sm)/1.5 var(--sace-font-sans);
}
button, input, select { font: inherit; }
button, select { color: inherit; }
button:enabled, select:enabled { cursor: pointer; }
button:disabled { opacity: .55; }
a { color: var(--sace-accent-secondary-text); }
:focus-visible {
  outline: 2px solid var(--sace-focus-ring);
  outline-offset: 2px;
}
[hidden] { display: none !important; }

body.auth-locked .topbar,
body.auth-locked .shell,
body.auth-locked .auth-bar {
  display: none !important;
}
.shell, .topbar-inner {
  max-width: 94rem;
  margin-inline: auto;
  padding-inline: var(--shell-gutter);
}
.topbar {
  background: var(--sace-bg-surface);
  border-bottom: 1px solid var(--sace-border-subtle);
}
.topbar-inner {
  min-height: var(--topbar-height);
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);
  align-items: center;
  gap: 16px;
}
.topbar-start, .topbar-end {
  display: flex;
  align-items: center;
  gap: 12px;
  min-width: 0;
}
.topbar-end { justify-content: flex-end; }
.brand-wordmark {
  display: block;
  width: auto;
  height: 28px;
  flex-shrink: 0;
}
.repo-picker, .tab-nav, .server-health-pill, .conn-pill {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  border-radius: var(--sace-radius-pill);
  white-space: nowrap;
}
.repo-picker {
  min-width: 0;
  padding: 2px 4px 2px 10px;
  background: var(--sace-bg-surface);
  border: 1px solid var(--sace-border-subtle);
}
.repo-picker .dot { color: var(--sace-status-success); }
.repo-picker select {
  min-width: 0;
  max-width: 15ch;
  padding-block: 4px;
  border: 0;
  border-radius: var(--sace-radius-sm);
  background: transparent;
  text-overflow: ellipsis;
  font: var(--sace-text-xs)/1.4 var(--sace-font-mono);
}
.repo-picker button {
  min-width: 28px;
  min-height: 28px;
  padding: 0 6px;
  border: 0;
  border-inline-start: 1px solid var(--sace-border-subtle);
  border-radius: 0 var(--sace-radius-pill) var(--sace-radius-pill) 0;
  background: transparent;
  color: var(--sace-fg-primary);
  font-weight: 600;
}
.repo-picker button:hover { background: var(--sace-bg-inset); }
.tab-nav {
  justify-self: center;
  gap: 2px;
  padding: 3px;
  border: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-inset);
}
.tab-nav :is(a, button) {
  padding: 5px 14px;
  border: 1px solid transparent;
  border-radius: var(--sace-radius-pill);
  background: transparent;
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
  font-weight: 650;
  text-decoration: none;
}
.tab-nav :is(a, button):hover { color: var(--sace-fg-primary); }
.tab-nav :is(.active, [aria-current="page"], [aria-selected="true"]) {
  border-color: var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
  box-shadow: var(--card-shadow);
}
.server-health-pill, .conn-pill {
  padding: 4px 10px;
  font-size: var(--sace-text-xs);
  font-weight: 650;
}
.server-health-pill {
  background: var(--sace-status-success-surface);
  color: var(--sace-status-success);
}
.server-health-pill .dot {
  animation: health-pulse 2.8s ease-out infinite;
}
@keyframes health-pulse {
  0%, 100% { box-shadow: 0 0 0 0 transparent; }
  30% { box-shadow: 0 0 0 3px var(--sace-status-success); }
  65% { box-shadow: 0 0 0 5px transparent; }
}
@media (prefers-reduced-motion: reduce) {
  .server-health-pill .dot { animation: none; }
}
.conn-pill {
  border: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-inset);
  color: var(--sace-fg-secondary);
}
.btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  min-height: 32px;
  padding: 5px 12px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
  font-size: var(--sace-text-xs);
  font-weight: 650;
  text-decoration: none;
  white-space: nowrap;
}
.btn:hover:not(:disabled) { background: var(--sace-bg-inset); }
.btn-icon { width: 32px; padding: 0; }
.btn-primary {
  border-color: var(--sace-accent-primary);
  background: var(--sace-accent-primary);
  color: var(--sace-fg-on-accent);
}
.btn-primary:hover:not(:disabled) {
  border-color: var(--sace-accent-primary-hover);
  background: var(--sace-accent-primary-hover);
}

.context-strip {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px 12px;
  padding-block: 18px 14px;
}
.context-repo {
  margin: 0;
  overflow-wrap: anywhere;
  font-size: 1.35rem;
  font-weight: 750;
  line-height: 1.2;
}
.context-ref {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 3px 8px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-surface);
  font: var(--sace-text-xs)/1.4 var(--sace-font-mono);
}
.context-ref .dot { color: var(--sace-accent-primary); }
.context-facts {
  display: inline-flex;
  flex-wrap: wrap;
  gap: 4px 12px;
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
}
.sync-chip {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  min-height: 32px;
  margin-inline-start: auto;
  padding: 4px 10px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
  font-weight: 650;
  text-decoration: none;
}
.sync-chip svg {
  width: 16px;
  height: 16px;
  flex: none;
}
.sync-chip :is(.sync-track, .sync-progress) { fill: none; }
.sync-chip .sync-track { stroke: var(--sace-border-strong); }
.sync-chip .sync-progress { stroke: currentColor; stroke-linecap: round; }
.sync-chip:is(.warn, .sync-warn, [data-state="warn"]) {
  background: var(--sace-status-warning-surface);
  color: var(--sace-status-warning);
}
.sync-chip:is(.bad, .sync-bad, [data-state="bad"]) {
  background: var(--sace-status-danger-surface);
  color: var(--sace-status-danger);
}
:is(a, button).sync-chip:hover { border-color: currentColor; }
.sync-resolve {
  padding: 1px 7px;
  border: 1px solid currentColor;
  border-radius: var(--sace-radius-pill);
}

.kpi-grid {
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  gap: 16px;
  margin-bottom: 16px;
}
.kpi-card {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: center;
  gap: 4px 10px;
  min-height: 92px;
  padding: 16px 18px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: 12px;
  background: var(--sace-bg-surface);
  box-shadow: var(--card-shadow);
}
.kpi-label {
  margin: 0;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
  font-weight: 700;
  letter-spacing: .06em;
  text-transform: uppercase;
}
.kpi-head {
  grid-column: 1 / -1;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}
.kpi-card > .pill { justify-self: end; }
.kpi-value {
  display: inline-flex;
  align-items: baseline;
  justify-content: flex-end;
  justify-self: end;
  gap: 6px;
  margin: 0;
  white-space: nowrap;
  font-size: 1.7rem;
  font-weight: 750;
  line-height: 1.12;
  font-variant-numeric: tabular-nums;
}
.kpi-badge {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-secondary);
  font-size: var(--sace-text-xs);
  font-weight: 600;
  line-height: 1.3;
  white-space: nowrap;
  align-self: center;
}
.kpi-badge:empty { display: none; }
.kpi-unit, .kpi-subtitle {
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
}
.kpi-unit { margin-inline-start: 4px; font-weight: 600; }
.kpi-subtitle {
  margin: 0;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.kpi-bars {
  display: flex;
  align-items: end;
  justify-content: end;
  justify-self: end;
  gap: 3px;
  width: 81px;
  height: 26px;
  overflow: hidden;
  color: var(--sace-accent-primary);
}
.kpi-value > strong {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.kpi-bar {
  flex: none;
  width: 4px;
  height: var(--bar-height);
  max-height: 100%;
  border-radius: 2px 2px 0 0;
  background: currentColor;
}

.pill {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  width: fit-content;
  padding: 2px 8px;
  border-radius: var(--sace-radius-pill);
  font-size: var(--sace-text-xs);
  font-weight: 650;
  line-height: 1.4;
  white-space: nowrap;
}
.pill-good { color: var(--sace-status-success); background: var(--sace-status-success-surface); }
.pill-warn { color: var(--sace-status-warning); background: var(--sace-status-warning-surface); }
.pill-bad { color: var(--sace-status-danger); background: var(--sace-status-danger-surface); }
.pill-info { color: var(--sace-status-info); background: var(--sace-status-info-surface); }
.pill-accent { color: var(--sace-accent-primary-text); background: var(--sace-accent-primary-surface); }
.pill-neutral { color: var(--sace-fg-secondary); background: var(--sace-bg-inset); }
.dot {
  display: inline-block;
  flex: none;
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: currentColor;
}
.field-input {
  width: 100%;
  min-width: 0;
  min-height: 34px;
  padding: 6px 10px;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-md);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
}
.field-input::placeholder { opacity: 1; color: var(--sace-fg-muted); }

@media (max-width: 1360px) {
  :root { --topbar-height: 52px; --shell-gutter: 20px; }
  .brand-wordmark { height: 25px; }
  .context-strip { padding-block: 12px; }
  .kpi-grid { margin-bottom: 12px; }
  .kpi-card { min-height: 82px; padding: 12px 14px; }
}
@media (max-width: 1080px) {
  .topbar-inner, .topbar-start, .topbar-end { gap: 8px; }
  .kpi-grid { gap: 12px; }
  .kpi-card { padding-inline: 12px; }
}
@media (max-width: 720px) {
  :root { --shell-gutter: 12px; }
  .topbar-inner {
    grid-template-columns: minmax(0, 1fr) auto;
    padding-block: 8px;
  }
  .tab-nav { grid-column: 1 / -1; grid-row: 2; }
  .topbar-end { grid-column: 2; grid-row: 1; flex-wrap: wrap; }
  .context-facts { order: 1; width: 100%; }
  .kpi-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .kpi-head { flex-wrap: wrap; }
}
"#;

#[cfg(test)]
mod tests {
    use super::CSS;

    #[test]
    fn uses_token_colors() {
        assert!(!CSS.contains('#'));
    }

    #[test]
    fn defines_shared_dashboard_styles() {
        for selector in [
            ".topbar",
            ".topbar-inner",
            ".brand-wordmark",
            ".repo-picker",
            ".tab-nav",
            ".server-health-pill",
            ".btn",
            ".btn-icon",
            ".btn-primary",
            ".conn-pill",
            "body.auth-locked .topbar",
            "body.auth-locked .shell",
            "body.auth-locked .auth-bar",
            ".context-strip",
            ".sync-chip",
            ".sync-resolve",
            ".kpi-grid",
            ".kpi-card",
            ".kpi-bars",
            ".kpi-bar",
            ".pill-good",
            ".pill-warn",
            ".pill-bad",
            ".pill-info",
            ".pill-accent",
            ".pill-neutral",
            ".dot",
            ".field-input::placeholder",
            "max-width: 1360px",
            "max-width: 1080px",
            "max-width: 720px",
        ] {
            assert!(CSS.contains(selector), "missing CSS rule for {selector}");
        }
    }
}
