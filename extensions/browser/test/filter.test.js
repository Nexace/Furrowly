import test from "node:test";
import assert from "node:assert/strict";
import { shouldReport } from "../lib/filter.js";

test("shouldReport only http(s), not incognito, no credentials", () => {
  assert.equal(shouldReport("http://a.com", false), true);
  assert.equal(shouldReport("https://a.com/docs?page=2#intro", false), true);
  for (const u of ["file:///etc/passwd", "chrome://settings", "about:blank", "moz-extension://x/popup.html", "javascript:1", "not a url", ""]) {
    assert.equal(shouldReport(u, false), false, u);
  }
  assert.equal(shouldReport("https://u:p@a.com", false), false);
  assert.equal(shouldReport("https://u@a.com", false), false);
  assert.equal(shouldReport("http://a.com", true), false);
  assert.equal(shouldReport("http://127.0.0.1:47615/search", false), false);
  assert.equal(shouldReport("http://localhost:47615/search", false), false);
  assert.equal(shouldReport("http://127.0.0.1:48000/search", false, "48000"), false);
  assert.equal(shouldReport(undefined, false), false);
});

test("one-time-link URLs are filtered", () => {
  const bad = [
    "https://a.com/x?token=abc",
    "https://a.com/x?utm=1&code=123",
    "https://a.com/x?API_KEY=s",
    "https://a.com/x?sig=abc&exp=1",
    "https://a.com/x?otp=1",
    "https://a.com/x?access_token=1",
    "https://a.com/x?X-Amz-Signature=1",
    "https://a.com/auth/callback?state=1",
    "https://a.com/oauth/authorize",
    "https://a.com/reset-password/xyz",
    "https://a.com/password_reset",
    "https://a.com/invite/abc",
    "https://a.com/magic-link/abc",
    "https://a.com/verify-email",
    "https://a.com/login",
    "https://a.com/signin",
    "https://a.com/unsubscribe",
    "https://a.com/page#access_token=abc",
    "https://a.com/page#/reset?token=abc",
  ];
  for (const u of bad) assert.equal(shouldReport(u, false), false, u);
  for (const u of ["https://a.com/blog/inviting-design", "https://a.com/keyboards?q=key+words", "https://a.com/codex", "https://a.com/a?tokenizer=1"]) {
    assert.equal(shouldReport(u, false), true, u);
  }
});

test("private and local hosts are not reported", () => {
  for (const u of ["http://localhost/", "http://localhost./", "http://10.0.0.5/", "http://192.168.1.2/", "http://172.20.1.1/", "http://169.254.1.1/", "http://127.0.0.1/", "http://[::1]/", "http://printer.local/", "http://printer.local./", "http://intranet/", "http://wiki.internal/"]) {
    assert.equal(shouldReport(u, false), false, u);
  }
  assert.equal(shouldReport("http://172.32.0.1/", false), true);
});

test("malformed percent-encoded paths are handled without throwing", () => {
  assert.equal(shouldReport("https://example.com/%ff", false), true);
  assert.equal(shouldReport("https://example.com/%c0%af", false), true);
  assert.equal(shouldReport("https://example.com/%ff/login", false), false);
});
