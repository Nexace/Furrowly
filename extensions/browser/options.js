import { checkConnection, loadCfg } from "./lib/api.js";

const ext = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);
const say = (m) => { $("status").textContent = m; };

const cfg = await loadCfg();
$("token").value = cfg.token;
$("visits").checked = cfg.visitIndexing;

$("save").addEventListener("click", async () => {
  await ext.storage.local.set({ token: $("token").value.trim() });
  say("Token saved.");
});

$("test").addEventListener("click", async () => {
  say("Testing…");
  try {
    const cfg = await loadCfg();
    await checkConnection({ ...cfg, token: $("token").value.trim() });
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
