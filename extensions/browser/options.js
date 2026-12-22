import { DEFAULT_PORT, baseForPort, checkConnection, loadCfg, parsePort } from "./lib/api.js";

const ext = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);
const say = (m) => { $("status").textContent = m; };

const cfg = await loadCfg();
$("token").value = cfg.token;
$("port").value = String(cfg.port);
$("visits").checked = cfg.visitIndexing;

async function ensureHostPermission(port) {
  if (port === DEFAULT_PORT || !ext.permissions?.request) return true;
  return ext.permissions.request({ origins: [`http://127.0.0.1:${port}/*`] });
}

$("save").addEventListener("click", async () => {
  let port;
  try {
    port = parsePort($("port").value);
  } catch (e) {
    say(e.message);
    return;
  }
  const ok = await ensureHostPermission(port);
  if (!ok) {
    say(`Host permission not granted for port ${port}.`);
    return;
  }
  await ext.storage.local.set({ token: $("token").value.trim(), port });
  say("Settings saved.");
});

$("test").addEventListener("click", async () => {
  say("Testing…");
  try {
    const port = parsePort($("port").value);
    const cfg = await loadCfg();
    await checkConnection({ ...cfg, base: baseForPort(port), port, token: $("token").value.trim() });
    say("Connected to Furrowly.");
  } catch (e) {
    say(e.message);
  }
});

// permissions.request needs this click as its user gesture, so it runs first.
$("visits").addEventListener("change", async (e) => {
  const on = e.target.checked;
  const perm = { permissions: ["webNavigation"] };
  try {
    if (on && !(await ext.permissions.request(perm))) {
      e.target.checked = false;
      say("Permission not granted; visit indexing stays off.");
      return;
    }
    await ext.storage.local.set({ visitIndexing: on });
    if (!on) await ext.permissions.remove(perm);
    say(on ? "Visit indexing on." : "Visit indexing off.");
  } catch (err) {
    e.target.checked = !on;
    say(err.message);
  }
});
