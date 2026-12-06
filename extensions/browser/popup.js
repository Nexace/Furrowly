import { indexUrl, loadCfg } from "./lib/api.js";

const ext = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);
let tabUrl = "";

// Show the host and path only: a query or fragment may hold a secret.
const shown = (u) => { try { const x = new URL(u); return x.origin + x.pathname; } catch { return u; } };

const [tab] = await ext.tabs.query({ active: true, currentWindow: true });
tabUrl = tab?.url ?? "";
$("url").textContent = shown(tabUrl) || "No page";
$("save").disabled = !tabUrl;

$("save").addEventListener("click", async () => {
  $("save").disabled = true;
  $("status").textContent = "Saving…";
  try {
    const r = await indexUrl(await loadCfg(), tabUrl);
    $("status").textContent =
      r.outcome === "indexed" ? "Indexed"
      : r.outcome === "skipped" ? `Skipped: ${r.reason ?? "not indexed"}`
      : r.outcome === "disabled" ? "Skipped: indexing is turned off in Furrowly"
      : "Furrowly answered with an unknown result";
  } catch (e) {
    $("status").textContent = e.message;
  }
  $("save").disabled = false;
});

$("settings").addEventListener("click", (e) => { e.preventDefault(); ext.runtime.openOptionsPage(); });
