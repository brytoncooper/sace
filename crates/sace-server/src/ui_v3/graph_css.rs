pub(crate) const CSS: &str = r#"
.activity-split {
  display: grid;
  grid-template-columns: minmax(0, 1.62fr) minmax(380px, 1fr);
  gap: 16px;
  height: clamp(540px, calc(100dvh - 280px), 780px);
}

@media (max-width: 1360px) {
  .activity-split {
    grid-template-columns: minmax(0, 1.85fr) minmax(360px, 1fr);
    gap: 14px;
    height: clamp(480px, calc(100dvh - 224px), 640px);
  }
}

@media (max-width: 820px) {
  .activity-split {
    grid-template-columns: minmax(0, 1fr);
    height: auto;
  }

  .activity-split .graph-card {
    min-height: 480px;
  }
}

.graph-card {
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
  border: 1px solid var(--sace-border-subtle);
  border-radius: 14px;
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
  box-shadow: 0 8px 24px color-mix(in srgb, var(--sace-brand-slate) 12%, transparent);
}

.graph-card .card-head {
  display: flex;
  flex: 0 0 52px;
  align-items: center;
  gap: 8px;
  min-width: 0;
  padding-inline: 14px;
  border-bottom: 1px solid var(--sace-border-subtle);
}

.graph-card .card-head :is(h2, h3, .card-title) {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  margin: 0;
  font-size: var(--sace-text-sm);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.graph-card :is(.scroll-badge, .seg-toggle, .card-head button) {
  border-radius: var(--sace-radius-pill);
  white-space: nowrap;
}

.graph-card .scroll-badge {
  padding: 3px 7px;
  background: var(--sace-bg-inset);
  color: var(--sace-fg-secondary);
  font: 600 9.5px/1.3 var(--sace-font-mono);
}

.graph-card .card-head button {
  padding: 4px 9px;
  border: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-primary);
  font: 600 var(--sace-text-xs)/1.3 var(--sace-font-sans);
  cursor: pointer;
}

.graph-card .seg-toggle {
  display: inline-flex;
  padding: 2px;
  background: var(--sace-bg-inset);
}

.graph-card .seg-toggle button {
  border-color: transparent;
  background: transparent;
  color: var(--sace-fg-secondary);
}

.graph-card .card-head button:hover,
.graph-card .seg-toggle button:is([aria-pressed="true"], [aria-selected="true"], .active) {
  border-color: var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
}

.graph-card :is(button, .rail-lane, .minimap-window):focus-visible {
  outline: 2px solid var(--sace-focus-ring);
  outline-offset: -2px;
}

.graph-viewport {
  position: relative;
  isolation: isolate;
  flex: 1;
  min-height: 0;
  --graph-rail-width: 232px;
  overflow: hidden;
  display: grid;
  grid-template-columns: var(--graph-rail-width) minmax(0, 1fr);
  grid-template-rows: 28px 64px minmax(0, 1fr);
  background: var(--sace-graph-bg, var(--sace-bg-inset));
}

.graph-rail-head,
.graph-time-axis,
.graph-rail-main,
.graph-main-sticky,
.graph-rail-lanes {
  min-width: 0;
  min-height: 0;
  overflow: hidden;
}

.graph-rail-head,
.graph-rail-main,
.graph-rail-lanes {
  border-right: 1px solid var(--sace-border-strong);
}

.graph-rail-head,
.graph-time-axis {
  border-bottom: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-secondary);
  font: 600 9.5px/1 var(--sace-font-mono);
}

.graph-rail-head {
  grid-area: 1 / 1;
  display: flex;
  align-items: center;
  padding-inline: 12px;
  text-transform: uppercase;
  letter-spacing: 0.08em;
}

.graph-time-axis {
  grid-area: 1 / 2;
  white-space: nowrap;
}

.graph-time-axis text {
  fill: var(--sace-fg-secondary);
  font: inherit;
}

.graph-rail-main,
.graph-main-sticky {
  border-bottom: 1px solid var(--sace-border-strong);
  background: var(--sace-bg-elevated);
}

.graph-rail-main {
  grid-area: 2 / 1;
}

.graph-main-sticky {
  grid-area: 2 / 2;
}

.graph-rail-lanes {
  grid-area: 3 / 1;
  background: var(--sace-bg-surface);
}

.graph-viewport svg {
  display: block;
  max-width: none;
}

.rail-lane {
  box-sizing: border-box;
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-content: center;
  align-items: center;
  column-gap: 6px;
  position: relative;
  width: 100%;
  height: var(--lane-height);
  padding: 6px 9px 6px 21px;
  border: 0;
  border-bottom: 1px solid var(--sace-border-subtle);
  background: transparent;
  color: var(--sace-fg-primary);
  text-align: left;
  cursor: pointer;
}

.rail-lane::before {
  position: absolute;
  inset: 12px auto 12px 10px;
  width: 4px;
  border-radius: var(--sace-radius-pill);
  background: var(--lane-color);
  content: "";
}

.rail-lane:is(:hover, :focus-visible, [aria-current="true"]) {
  background: var(--sace-bg-elevated);
}

.rail-lane :is(.rail-name, .rail-lane-name, .rail-subtitle, .rail-lane-subtitle) {
  grid-column: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.rail-lane :is(.rail-name, .rail-lane-name) {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font: 600 11px/1.3 var(--sace-font-mono);
}

.rail-name-text {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.rail-git-badge {
  flex: none;
  padding: 1px 5px;
  border: 1px solid var(--sace-accent-secondary);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
  font: 700 9px/1.2 var(--sace-font-sans);
  letter-spacing: 0.04em;
  text-transform: uppercase;
}

.rail-lane :is(.rail-subtitle, .rail-lane-subtitle) {
  color: var(--sace-fg-secondary);
  font: 10px/1.3 var(--sace-font-sans);
}

.rail-lane :is(.rail-diff, .rail-stat, .rail-lane-stat) {
  grid-area: 1 / 2 / span 2;
  justify-self: end;
  color: var(--sace-fg-secondary);
  font: 600 9.5px/1.3 var(--sace-font-mono);
  white-space: nowrap;
}

/* The seam starts exactly at the pinned rail's outer edge so it never covers rail text. */
.graph-seam {
  position: absolute;
  left: var(--graph-rail-width);
  top: 0;
  bottom: 0;
  z-index: 2;
  width: 10px;
  pointer-events: none;
  opacity: 0;
  transition: opacity 150ms ease;
  background: linear-gradient(to right, color-mix(in srgb, var(--sace-slate-950) 12%, transparent), transparent);
}

[data-scrolled-x="true"] .graph-seam {
  opacity: 1;
}

.graph-scroll-body {
  grid-area: 3 / 2;
  min-width: 0;
  min-height: 0;
  overflow: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--sace-border-strong) transparent;
}

.graph-scroll-body::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.graph-scroll-body::-webkit-scrollbar-thumb {
  border-radius: var(--sace-radius-pill);
  background: var(--sace-border-strong);
}

.graph-scroll-body::-webkit-scrollbar-corner {
  background: transparent;
}

.dag-rail {
  stroke: var(--sace-border-strong);
  opacity: 0.3;
}

.dag-edge-glow,
.dag-edge {
  fill: none;
  stroke-linecap: round;
}

.dag-edge-glow {
  stroke-width: 10;
  opacity: 0.16;
}

.dag-edge {
  stroke-width: 4;
}

.dag-edge-stub {
  stroke-dasharray: 5 5;
  opacity: 0.7;
}

.dag-commit {
  stroke: var(--sace-graph-bg, var(--sace-bg-inset));
  stroke-width: 2.4;
}

.dag-merge {
  fill: var(--sace-graph-bg, var(--sace-bg-inset));
  stroke-width: 3.2;
}

.dag-tip-halo {
  opacity: 0.16;
}

.dag-tip-ring {
  fill: none;
  stroke-width: 2.2;
  opacity: 0.85;
}

.dag-sha {
  fill: var(--sace-fg-secondary);
  font: 600 10.5px/1 var(--sace-font-mono);
}

.dag-traveler,
.dag-traveler-halo,
.dag-ripple {
  pointer-events: none;
}

.dag-traveler-halo {
  opacity: 0.24;
}

.dag-ripple {
  fill: none;
  transform-box: fill-box;
  transform-origin: center;
  animation: sace-dag-ripple 2s ease-out infinite;
}

@keyframes sace-dag-ripple {
  from { opacity: 0.48; transform: scale(0.7); }
  to { opacity: 0; transform: scale(1.7); }
}

.jump-latest-btn {
  position: absolute;
  right: 16px;
  bottom: 16px;
  z-index: 6;
  padding: 7px 14px;
  border: 0;
  border-radius: 9999px;
  background: var(--sace-accent-primary);
  color: var(--sace-fg-on-accent);
  font: 600 var(--sace-text-xs)/1.3 var(--sace-font-sans);
  box-shadow: 0 4px 14px color-mix(in srgb, var(--sace-brand-slate) 30%, transparent);
  cursor: pointer;
}

.jump-latest-btn:hover {
  background: var(--sace-accent-primary-hover);
}

.jump-latest-btn[hidden],
[data-at-latest="true"] .jump-latest-btn {
  display: none;
}

.graph-footer {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px 10px;
  padding: 8px 12px;
  border-top: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-secondary);
  font: 600 9.5px/1.3 var(--sace-font-mono);
}

.graph-footer .minimap-label {
  text-transform: uppercase;
  letter-spacing: 0.08em;
}

.minimap-track {
  position: relative;
  display: flex;
  flex: 1 0 96px;
  align-items: flex-end;
  gap: 2px;
  box-sizing: border-box;
  height: 18px;
  padding: 2px;
  overflow: hidden;
  border-radius: var(--sace-radius-sm);
  background: var(--sace-bg-inset);
}

.minimap-tick {
  flex: 1;
  min-width: 1px;
  border-radius: var(--sace-radius-sm);
  background: var(--lane-color);
  opacity: 0.65;
  pointer-events: none;
}

.minimap-window {
  position: absolute;
  inset-block: 0;
  box-sizing: border-box;
  border: 1px solid var(--sace-accent-secondary);
  border-radius: var(--sace-radius-sm);
  background: color-mix(in srgb, var(--sace-accent-secondary) 18%, transparent);
  cursor: grab;
  touch-action: none;
}

.minimap-window:active {
  cursor: grabbing;
}

.graph-footer :is(.minimap-range, .graph-range) {
  white-space: nowrap;
}

.graph-footer :is(.graph-legend, .agent-legend) {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
}

.graph-footer :is(.legend-pill, .agent-pill) {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  border-radius: var(--sace-radius-pill);
  padding: 2px 6px;
  background: var(--sace-bg-inset);
  white-space: nowrap;
}

.graph-footer :is(.legend-pill, .agent-pill)::before {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--lane-color);
  content: "";
}

.graph-history-bar {
  display: flex;
  flex: 0 0 auto;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px 10px;
  min-width: 0;
  padding: 6px 14px;
  border-bottom: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-surface);
}

.graph-history-bar button {
  padding: 3px 9px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-primary);
  font: 600 var(--sace-text-xs)/1.3 var(--sace-font-sans);
  white-space: nowrap;
  cursor: pointer;
}

.graph-history-bar .history-source-toggle button {
  border-color: transparent;
  background: transparent;
  color: var(--sace-fg-secondary);
}

.graph-history-bar .history-source-toggle button:is(:hover, [aria-pressed="true"], .active) {
  border-color: var(--sace-border-subtle);
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
}

.history-merged-toggle {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.history-switch {
  position: relative;
  flex: none;
  width: 24px;
  height: 14px;
  border-radius: var(--sace-radius-pill);
  background: var(--sace-border-strong);
  transition: background 150ms ease;
}

.history-switch::after {
  position: absolute;
  top: 2px;
  left: 2px;
  width: 10px;
  height: 10px;
  border-radius: 50%;
  background: var(--sace-bg-surface);
  content: "";
  transition: transform 150ms ease;
}

.history-merged-toggle[aria-checked="true"] .history-switch {
  background: var(--sace-brand-teal);
}

.history-merged-toggle[aria-checked="true"] .history-switch::after {
  transform: translateX(10px);
}

.history-count-pill {
  margin-inline-start: auto;
  padding: 3px 8px;
  border: 1px solid var(--sace-accent-secondary);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
  font: 600 9.5px/1.3 var(--sace-font-mono);
  white-space: nowrap;
}

.history-note {
  color: var(--sace-fg-muted);
  font: 10px/1.3 var(--sace-font-sans);
  white-space: nowrap;
}

.graph-history-pager {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  margin-inline-start: auto;
}

.history-range {
  white-space: nowrap;
}

.history-load-older,
.feed-load-older-btn {
  padding: 3px 9px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-primary);
  font: 600 var(--sace-text-xs)/1.3 var(--sace-font-sans);
  white-space: nowrap;
  cursor: pointer;
}

.history-load-older:hover,
.feed-load-older-btn:hover {
  border-color: var(--sace-accent-secondary);
  color: var(--sace-accent-secondary-text);
}

.history-load-older:disabled,
.feed-load-older-btn:disabled {
  opacity: 0.6;
  cursor: progress;
}

.history-load-older[hidden],
.feed-load-older-btn[hidden],
.history-note[hidden] {
  display: none;
}

.dag-git-zone {
  fill: color-mix(in srgb, var(--sace-brand-teal) 6%, transparent);
}

.dag-git-zone-label {
  fill: var(--sace-accent-secondary-text);
  font: 700 9px/1 var(--sace-font-mono);
  letter-spacing: 0.06em;
}

.dag-git-bridge {
  fill: none;
  stroke: var(--sace-brand-teal);
  stroke-width: 2.4;
  stroke-dasharray: 6 5;
  stroke-linecap: round;
}

.dag-git-bridge-label {
  fill: var(--sace-brand-teal);
  font: 700 9px/1 var(--sace-font-mono);
}

.dag-edge-git {
  stroke-width: 2.6;
}

.dag-edge-glow.dag-edge-git {
  stroke-width: 7;
}

.dag-edge-merge-main {
  opacity: 0.95;
}

.dag-commit-git {
  fill: var(--sace-graph-bg, var(--sace-bg-inset));
  stroke-width: 2.4;
}

.dag-merge-outer {
  stroke-width: 2.4;
}

.dag-merge-inner {
  fill: var(--sace-graph-bg, var(--sace-bg-inset));
  stroke-width: 2.2;
}

.dag-pill-bg {
  fill: var(--sace-bg-elevated);
  stroke: currentColor;
  stroke-width: 1;
}

.dag-pill-text {
  fill: var(--sace-fg-primary);
  font: 700 9px/1 var(--sace-font-sans);
}

.dag-pill-main .dag-pill-bg {
  fill: color-mix(in srgb, currentColor 14%, var(--sace-bg-elevated));
}

.rail-merged-badge {
  flex: none;
  padding: 1px 5px;
  border: 1px solid var(--sace-border-strong);
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-inset);
  color: var(--sace-fg-secondary);
  font: 700 9px/1.2 var(--sace-font-sans);
  letter-spacing: 0.04em;
  text-transform: uppercase;
}

.feed-badge {
  display: inline-flex;
  align-items: center;
  padding: 1px 6px;
  border-radius: var(--sace-radius-pill);
  font: 700 9px/1.3 var(--sace-font-sans);
  white-space: nowrap;
}

.feed-badge-merge {
  border: 1px solid var(--sace-accent-primary);
  background: var(--sace-accent-primary-surface);
  color: var(--sace-accent-primary-text);
}

.feed-badge-git {
  border: 1px solid var(--sace-accent-secondary);
  background: var(--sace-accent-secondary-surface);
  color: var(--sace-accent-secondary-text);
  text-transform: uppercase;
}

.feed-load-older {
  display: flex;
  justify-content: center;
  padding: 10px 12px 14px;
  list-style: none;
}

@media (prefers-reduced-motion: reduce) {
  .graph-seam,
  .history-switch,
  .history-switch::after {
    transition: none;
  }

  .dag-traveler,
  .dag-traveler-halo,
  .dag-ripple {
    display: none;
    animation: none;
  }
}
"#;

#[cfg(test)]
mod tests {
    use super::CSS;

    #[test]
    fn graph_styles_use_token_colors() {
        assert!(!CSS.contains('#'));
    }

    #[test]
    fn graph_styles_include_workspace_chrome_and_motion_preferences() {
        for selector in [
            ".activity-split",
            ".graph-card",
            ".card-head",
            ".scroll-badge",
            ".seg-toggle",
            ".graph-viewport",
            ".graph-rail-head",
            ".graph-time-axis",
            ".graph-rail-main",
            ".graph-main-sticky",
            ".graph-rail-lanes",
            ".rail-lane",
            "[data-scrolled-x=\"true\"] .graph-seam",
            ".graph-scroll-body",
            ".dag-edge-glow",
            ".dag-ripple",
            ".jump-latest-btn[hidden]",
            ".graph-footer",
            ".minimap-track",
            ".minimap-tick",
            ".minimap-window",
            ".graph-history-bar",
            ".history-merged-toggle[aria-checked=\"true\"]",
            ".history-count-pill",
            ".history-load-older",
            ".dag-git-zone",
            ".dag-git-bridge",
            ".dag-merge-outer",
            ".dag-pill-bg",
            ".rail-merged-badge",
            ".feed-badge-merge",
            ".feed-badge-git",
            ".feed-load-older",
            "(prefers-reduced-motion: reduce)",
        ] {
            assert!(CSS.contains(selector), "missing graph style: {selector}");
        }
    }
}
