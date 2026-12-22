import test from "node:test";
import assert from "node:assert/strict";
import { checkConnection, ping, indexUrl, reportVisit } from "../lib/api.js";

const cfg = { base: "http://127.0.0.1:47615", token: "t" };
const reply = (status, body) => async () =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
const withFetch = async (f, fn) => {
  const old = globalThis.fetch;
  globalThis.fetch = f;
  try { return await fn(); } finally { globalThis.fetch = old; }
};

test("indexUrl sends bearer token and JSON", async () => {
  let seen;
  const out = await withFetch(async (u, init) => {
    seen = { u, init };
    return reply(200, { outcome: "indexed" })();
  }, () => indexUrl(cfg, "https://a.com/p"));
  assert.equal(seen.u, "http://127.0.0.1:47615/api/v1/index");
  assert.equal(seen.init.method, "POST");
  assert.equal(seen.init.headers.Authorization, "Bearer t");
  assert.equal(seen.init.headers["Content-Type"], "application/json");
  assert.equal(seen.init.body, JSON.stringify({ url: "https://a.com/p" }));
  assert.equal(seen.init.credentials, "omit");
  assert.equal(seen.init.redirect, "error");
  assert.deepEqual(out, { outcome: "indexed" });
});

test("401 surfaces pairing message", async () => {
  await assert.rejects(
    withFetch(reply(401, { error: "unauthorized" }), () => indexUrl(cfg, "https://a.com")),
    { message: "Pair the extension: run `furrowly api token` (or on macOS, copy it from Furrowly › Settings › Browser)." },
  );
});

test("core down surfaces running message", async () => {
  await assert.rejects(
    withFetch(async () => { throw new TypeError("Failed to fetch"); }, () => ping(cfg)),
    { message: "Furrowly core isn't running." },
  );
});

test("other errors surface the core message, never the token", async () => {
  await assert.rejects(
    withFetch(reply(403, { error: "browsing integration is off" }), () => reportVisit(cfg, "https://a.com")),
    { message: "browsing integration is off" },
  );
  await assert.rejects(
    withFetch(async () => new Response("x", { status: 500 }), () => indexUrl(cfg, "https://a.com")),
    { message: "Furrowly returned HTTP 500." },
  );
});

test("filtered URLs never hit the network", async () => {
  let calls = 0;
  const f = async () => { calls++; return reply(200, {})(); };
  const out = await withFetch(f, async () => [
    await indexUrl(cfg, "https://a.com/x?token=1"),
    await reportVisit(cfg, "https://a.com/reset/abc"),
  ]);
  assert.equal(calls, 0);
  assert.equal(out[0].outcome, "skipped");
  assert.match(out[0].reason, /one-time|private/i);
  assert.equal(out[1].accepted, false);
});

test("non-loopback base is refused, so the token cannot leave the machine", async () => {
  let calls = 0;
  await assert.rejects(
    withFetch(async () => { calls++; return reply(200, {})(); }, () => ping({ base: "https://evil.example", token: "t" })),
  );
  assert.equal(calls, 0);
});

test("ping works without a token", async () => {
  let h;
  await withFetch(async (u, init) => { h = init.headers; return reply(200, { api_version: 1 })(); }, () => ping({ base: cfg.base, token: "" }));
  assert.equal(h.Authorization, undefined);
});

test("checkConnection authenticates against a protected endpoint", async () => {
  let seen;
  await withFetch(async (u, init) => { seen = { u, init }; return reply(200, [])(); }, () => checkConnection(cfg));
  assert.equal(seen.u, "http://127.0.0.1:47615/api/v1/tools");
  assert.equal(seen.init.headers.Authorization, "Bearer t");
  await assert.rejects(
    withFetch(reply(401, { error: "unauthorized" }), () => checkConnection({ base: cfg.base, token: "wrong" })),
    { message: "Pair the extension: run `furrowly api token` (or on macOS, copy it from Furrowly › Settings › Browser)." },
  );
});

test("parsePort validates loopback port numbers", async () => {
  const { parsePort, baseForPort } = await import("../lib/api.js");
  assert.equal(parsePort("47615"), 47615);
  assert.equal(parsePort(8080), 8080);
  assert.equal(baseForPort(8080), "http://127.0.0.1:8080");
  for (const bad of ["", "0", "-1", "65536", "abc", "47615.5"]) {
    assert.throws(() => parsePort(bad), `expected reject for ${bad}`);
  }
});
