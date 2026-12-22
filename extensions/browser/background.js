import { loadCfg, reportVisit } from "./lib/api.js";
import { shouldReport } from "./lib/filter.js";

const ext = globalThis.browser ?? globalThis.chrome;

// Top frames only; sends the URL, never page content. Errors are dropped: nothing is logged.
async function onCompleted(details) {
  if (details.frameId !== 0) return;
  try {
    const cfg = await loadCfg();
    if (!cfg.visitIndexing || !cfg.token) return;
    const tab = await ext.tabs.get(details.tabId);
    if (!shouldReport(details.url, tab.incognito, String(cfg.port))) return;
    await reportVisit(cfg, details.url);
  } catch {
    /* core down, unpaired or integration off: ignore */
  }
}

// The listener must be added on every worker start; webNavigation exists only once granted.
function register() {
  if (ext.webNavigation && !ext.webNavigation.onCompleted.hasListener(onCompleted)) {
    ext.webNavigation.onCompleted.addListener(onCompleted);
  }
}

register();
ext.permissions.onAdded.addListener(register);
ext.permissions.onRemoved.addListener(() => {
  ext.webNavigation?.onCompleted.removeListener(onCompleted);
});
