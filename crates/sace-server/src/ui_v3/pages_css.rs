pub(crate) const CSS: &str = r#"
.feed-card,
.bento-card,
.machines-card {
  min-width: 0;
  border: 1px solid var(--sace-border-subtle);
  border-radius: 14px;
  background: var(--sace-bg-surface);
}

.feed-card {
  display: flex;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
  background: var(--sace-bg-canvas);
}

.feed-header,
.bento-header,
.machines-header {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 0 14px;
}
.feed-header {
  flex: 0 0 52px;
  border-bottom: 1px solid var(--sace-border-subtle);
  background: var(--sace-bg-surface);
}
.bento-header,
.machines-header {
  min-height: 48px;
  justify-content: space-between;
}

.feed-count,
.feed-live,
.feed-agent,
.feed-branch,
.pressure-pill,
.adapter-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  border-radius: var(--sace-radius-pill);
  padding: 3px 8px;
  font-size: var(--sace-text-xs);
  white-space: nowrap;
}
.feed-count,
.feed-agent {
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-secondary);
}
.feed-live,
.pressure-pill {
  background: var(--sace-status-success-surface);
  color: var(--sace-status-success);
}
.feed-live { margin-inline-start: auto; }
.feed-agent-dot,
.machine-dot,
.lane-dot,
.adapter-dot {
  flex: 0 0 7px;
  width: 7px;
  height: 7px;
  border-radius: var(--sace-radius-pill);
  background: currentColor;
}
.feed-agent-dot,
.machine-dot { color: var(--sace-status-success); }
.feed-branch {
  color: var(--sace-accent-secondary-text);
  background: var(--sace-accent-secondary-surface);
}

.feed-list {
  list-style: none;
  margin: 0;
  display: flex;
  flex: 1;
  flex-direction: column;
  gap: 8px;
  min-height: 0;
  padding: 10px 12px;
  overflow-y: auto;
}
.feed-row {
  flex: 0 0 auto;
  min-width: 0;
  padding: 10px 12px;
  border: 1px solid var(--sace-border-subtle);
  border-radius: 10px;
  background: var(--sace-bg-surface);
  color: var(--sace-fg-primary);
  text-align: start;
  cursor: pointer;
}
.feed-row:hover {
  border-color: var(--sace-border-strong);
  background: var(--sace-bg-elevated);
}
.feed-row.selected,
.feed-row[aria-selected="true"],
.feed-row[aria-current="true"] {
  background: var(--sace-accent-primary-surface);
  border-color: var(--sace-accent-primary);
  box-shadow: inset 3.5px 0 0 var(--sace-accent-primary);
}
.feed-top,
.feed-bottom {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}
.feed-bottom { margin-top: 7px; }
.feed-agent,
.feed-sha,
.feed-branch,
.machine-host,
.tool-name {
  font-family: var(--sace-font-mono);
}
.feed-sha,
.feed-meta,
.tile-subtitle,
.memory-budget,
.machine-subtitle,
.machine-recency,
.lane-rejected {
  color: var(--sace-fg-muted);
  font-size: var(--sace-text-xs);
}
.feed-meta {
  margin-inline-start: auto;
  white-space: nowrap;
}
.feed-msg,
.machine-host,
.machine-subtitle,
.tool-name {
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.feed-msg { font-size: var(--sace-text-sm); }

.server-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
  min-width: 0;
  padding: 16px 24px 28px;
}
.bento-top,
.bento-bottom {
  display: grid;
  gap: 16px;
}
.bento-top { grid-template-columns: repeat(2, minmax(0, 1fr)); }
.bento-bottom { grid-template-columns: minmax(0, 1.38fr) minmax(0, 1fr); }

.metric-grid,
.machines-grid {
  display: grid;
  gap: 8px;
  padding: 0 12px 12px;
}
.metric-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
.machines-grid { grid-template-columns: repeat(auto-fit, minmax(260px, 1fr)); }
.metric-tile,
.machine-tile,
.repo-item,
.tool-row {
  min-width: 0;
  border: 1px solid var(--sace-border-subtle);
  border-radius: 10px;
  background: var(--sace-bg-canvas);
}
.metric-tile {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: end;
  gap: 4px 8px;
  padding: 10px 12px;
}
.tile-label {
  grid-column: 1 / -1;
  font-size: var(--sace-text-xs);
  font-weight: 700;
  letter-spacing: .04em;
  text-transform: uppercase;
  color: var(--sace-fg-muted);
}
.tile-value,
.memory-value {
  font-weight: 700;
  line-height: 1.1;
  font-variant-numeric: tabular-nums;
}
.tile-value { font-size: 1.35rem; }
.tile-subtitle { grid-column: 1; }
.tile-spark,
.slot-bar {
  grid-column: 2;
  grid-row: 2 / span 2;
  justify-self: end;
}
.tile-spark {
  width: 64px;
  height: 24px;
  color: var(--sace-accent-secondary);
}
.slot-bar {
  display: grid;
  grid-template-columns: repeat(12, minmax(0, 1fr));
  gap: 2px;
  width: 62px;
}
.slot-pip {
  height: 12px;
  border-radius: 2px;
  background: var(--sace-border-subtle);
}
.slot-pip.active,
.slot-pip.filled { background: var(--sace-accent-primary); }

.memory-body { padding: 0 12px 12px; }
.memory-summary {
  display: flex;
  align-items: baseline;
  flex-wrap: wrap;
  gap: 8px;
}
.memory-value { font-size: 1.85rem; }
.pressure-pill { margin-inline-start: auto; }
.seg-meter-track {
  display: flex;
  gap: 2px;
  height: 8px;
  margin: 10px 0;
  overflow: hidden;
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-inset);
}
.seg-fast { background: var(--sace-stripe1); }
.seg-compile { background: var(--sace-stripe2); }
.seg-test { background: var(--sace-stripe3); }
.lane-dot.seg-fast,
.lane-dot.seg-compile,
.lane-dot.seg-test { display: inline-block; }
.lane-list {
  display: grid;
  gap: 6px;
}
.lane-row {
  display: grid;
  grid-template-columns: 7px minmax(0, 1fr) repeat(3, minmax(0, auto));
  align-items: center;
  gap: 8px;
  font-size: var(--sace-text-xs);
  font-variant-numeric: tabular-nums;
}
.lane-row > :nth-child(n + 3) { text-align: end; }
.lane-admitted { color: var(--sace-status-success); }

.machine-tile {
  display: grid;
  grid-template-columns: 7px minmax(0, 1fr) auto;
  align-items: center;
  gap: 8px;
  padding: 10px 12px;
}
.machine-host {
  font-size: var(--sace-text-sm);
  font-weight: 700;
}
.machine-stats {
  text-align: end;
  font-size: var(--sace-text-xs);
  font-variant-numeric: tabular-nums;
}

.repo-list,
.tool-list {
  display: grid;
  gap: 8px;
  padding: 0 12px 12px;
}
.repo-add {
  border: 1px solid var(--sace-accent-primary);
  border-radius: var(--sace-radius-md);
  padding: 6px 10px;
  background: var(--sace-accent-primary);
  color: var(--sace-fg-on-accent);
  font-size: var(--sace-text-xs);
  font-weight: 700;
  white-space: nowrap;
}
.repo-add:hover { background: var(--sace-accent-primary-hover); }
.repo-item > summary,
.repo-trigger {
  padding: 10px 12px;
  cursor: pointer;
}
.repo-trigger {
  width: 100%;
  border: 0;
  background: transparent;
  color: inherit;
  font: inherit;
  text-align: start;
  display: flex;
  align-items: center;
  gap: 10px;
  justify-content: space-between;
}
.repo-item > summary:hover,
.repo-trigger:hover {
  border-radius: inherit;
  background: var(--sace-bg-elevated);
}
.adapter-panel {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  border-top: 1px solid var(--sace-border-subtle);
  padding: 10px 12px;
}
.adapter-chip {
  background: var(--sace-bg-elevated);
  color: var(--sace-fg-secondary);
}
.adapter-chip .adapter-dot { color: var(--sace-status-success); }
.adapter-chip.warning .adapter-dot { color: var(--sace-status-warning); }

.tool-row {
  display: grid;
  grid-template-columns: minmax(0, 1.25fr) minmax(16px, 1fr) repeat(3, minmax(0, auto));
  align-items: center;
  gap: 8px;
  padding: 8px 10px;
  font-size: var(--sace-text-xs);
  font-variant-numeric: tabular-nums;
}
.tool-row > :nth-child(n + 3) {
  text-align: end;
  white-space: nowrap;
}
.tool-bar {
  height: 5px;
  overflow: hidden;
  border-radius: var(--sace-radius-pill);
  background: var(--sace-bg-inset);
}
.tool-bar-fill,
.tool-bar > span {
  display: block;
  height: 100%;
  border-radius: inherit;
  background: var(--sace-accent-secondary);
}

.feed-row:focus-visible,
.repo-add:focus-visible,
.repo-item > summary:focus-visible,
.repo-trigger:focus-visible {
  outline: 2px solid var(--sace-focus-ring);
  outline-offset: -2px;
}

@media (max-width: 1360px) {
  .server-page,
  .bento-top,
  .bento-bottom { gap: 14px; }
}
@media (max-width: 980px) {
  .bento-top,
  .bento-bottom { grid-template-columns: minmax(0, 1fr); }
}
@media (max-width: 560px) {
  .server-page { padding-inline: 12px; }
  .metric-grid,
  .machines-grid { grid-template-columns: minmax(0, 1fr); }
}
"#;

#[cfg(test)]
mod tests {
    use super::CSS;

    #[test]
    fn stylesheet_uses_tokens_and_covers_both_pages() {
        assert!(!CSS.contains('#'));
        for selector in [
            ".feed-card",
            ".feed-list",
            ".feed-row:hover",
            ".feed-row.selected",
            ".feed-msg",
            ".server-page",
            ".bento-top",
            ".metric-tile",
            ".tile-spark",
            ".slot-pip",
            ".seg-meter-track",
            ".lane-row",
            ".machines-grid",
            ".bento-bottom",
            ".repo-item",
            ".adapter-chip",
            ".tool-row",
            ".tool-bar",
        ] {
            assert!(CSS.contains(selector), "missing selector {selector}");
        }
    }
}
