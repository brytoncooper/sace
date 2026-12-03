import { hooks, startCore } from "./core.js";
import { closeInspector, initInspector } from "./inspector.js";
import { onLiveCommit, renderGraph, renderHistoryFeed } from "./graph.js";
import { initServer, renderServer } from "./server.js";
import { initWorkbench, renderWorkbench } from "./workbench.js";
import { initModals, openAddDialog } from "./modals.js";

/** Dashboard entry point: wires the late-bound hooks between modules and boots each page section. */
export function main(): void {
  hooks.renderGraph = renderGraph;
  hooks.renderFeed = renderHistoryFeed;
  hooks.renderServer = renderServer;
  hooks.closeInspector = closeInspector;
  hooks.onLiveCommit = onLiveCommit;
  hooks.openAddDialog = openAddDialog;
  hooks.renderWorkbench = renderWorkbench;
  initInspector();
  initWorkbench();
  initServer();
  initModals();
  startCore();
}

// The inline script sits at the end of <body>, so the shell DOM is parsed; still wait for
// DOMContentLoaded so every element exists before the first listener is attached.
if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", main, { once: true });
else main();

