import { blockReason } from "./filter.js";

export const DEFAULT_BASE = "http://127.0.0.1:47615";
const PAIR = "Pair the extension: paste the token from Furrowly › Settings › Browser.";
const DOWN = "Furrowly core isn't running.";

// The token only ever goes to the loopback core.
function loopback(base) {
  const u = new URL(base);
  if (u.protocol !== "http:" || !["127.0.0.1", "localhost", "[::1]"].includes(u.hostname)) {
    throw new Error("Furrowly address must be a loopback http URL.");
  }
}

async function call(cfg, method, path, body) {
  loopback(cfg.base);
  const headers = {};
  if (cfg.token) headers.Authorization = `Bearer ${cfg.token.trim()}`;
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let res;
  try {
    res = await fetch(cfg.base + path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      credentials: "omit",
      redirect: "error",
    });
  } catch {
    throw new Error(DOWN);
  }
  let data = null;
  try { data = await res.json(); } catch { /* non-JSON body */ }
  if (res.status === 401) throw new Error(PAIR);
  if (!res.ok) throw new Error(typeof data?.error === "string" ? data.error : `Furrowly returned HTTP ${res.status}.`);
  return data;
}

export const ping = (cfg) => call(cfg, "GET", "/api/v1/ping");

/** Authenticated check used by the options page: fails with the pairing message on a bad token. */
export const checkConnection = (cfg) => call(cfg, "GET", "/api/v1/tools");

/** Explicit save. Returns {outcome: "indexed"|"skipped"|"disabled", reason?}. */
export async function indexUrl(cfg, url) {
  const why = blockReason(url);
  if (why) return { outcome: "skipped", reason: why };
  return call(cfg, "POST", "/api/v1/index", { url });
}

/** Opt-in visit report: URL only; the core fetches the public page itself. */
export async function reportVisit(cfg, url) {
  if (blockReason(url)) return { accepted: false };
  return call(cfg, "POST", "/api/v1/visit", { url });
}

const ext = () => globalThis.browser ?? globalThis.chrome;

/** Config from extension storage; the token never leaves this object. */
export async function loadCfg() {
  const { token = "", visitIndexing = false } = await ext().storage.local.get(["token", "visitIndexing"]);
  return { base: DEFAULT_BASE, token, visitIndexing };
}
