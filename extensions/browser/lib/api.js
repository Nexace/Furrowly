import { CORE_PORT, blockReason } from "./filter.js";

export const DEFAULT_PORT = Number(CORE_PORT);
export const DEFAULT_BASE = `http://127.0.0.1:${DEFAULT_PORT}`;
const PAIR = "Pair the extension: run `furrowly api token` (or on macOS, copy it from Furrowly › Settings › Browser).";
const DOWN = "Furrowly core isn't running.";

export function parsePort(raw) {
  const s = String(raw ?? "").trim();
  if (!/^\d+$/.test(s)) throw new Error("Port must be a number between 1 and 65535.");
  const n = Number(s);
  if (!Number.isInteger(n) || n < 1 || n > 65535) {
    throw new Error("Port must be a number between 1 and 65535.");
  }
  return n;
}

export const baseForPort = (port) => `http://127.0.0.1:${parsePort(port)}`;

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

function cfgPort(cfg) {
  if (cfg?.port !== undefined) return String(cfg.port);
  try { return new URL(cfg.base).port || CORE_PORT; } catch { return CORE_PORT; }
}

/** Explicit save. Returns {outcome: "indexed"|"skipped"|"disabled", reason?}. */
export async function indexUrl(cfg, url) {
  const why = blockReason(url, false, cfgPort(cfg));
  if (why) return { outcome: "skipped", reason: why };
  return call(cfg, "POST", "/api/v1/index", { url });
}

/** Opt-in visit report: URL only; the core fetches the public page itself. */
export async function reportVisit(cfg, url) {
  if (blockReason(url, false, cfgPort(cfg))) return { accepted: false };
  return call(cfg, "POST", "/api/v1/visit", { url });
}

const ext = () => globalThis.browser ?? globalThis.chrome;

/** Config from extension storage; the token never leaves this object. */
export async function loadCfg() {
  const { token = "", visitIndexing = false, port = DEFAULT_PORT } = await ext().storage.local.get(["token", "visitIndexing", "port"]);
  let validPort = DEFAULT_PORT;
  try { validPort = parsePort(port); } catch { /* fall back to default */ }
  return { base: baseForPort(validPort), port: validPort, token, visitIndexing };
}
