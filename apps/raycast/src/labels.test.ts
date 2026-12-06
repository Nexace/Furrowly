import { test } from "node:test";
import assert from "node:assert/strict";

import {
  badge,
  plainText,
  provenance,
  retrieval,
  safeWebUrl,
} from "./labels.ts";

const NOW = 1764969600; // 2025-12-05T21:20:00Z
const DAY = 86_400;

test("provenance labels match shared copy", () => {
  assert.equal(
    provenance({ kind: "live", provider: "duckduckgo" }, undefined, NOW),
    "Live · DuckDuckGo",
  );
  assert.equal(
    provenance({ kind: "local" }, NOW - 3 * DAY, NOW),
    "Cached · 3 days ago",
  );
  assert.equal(
    provenance({ kind: "both", provider: "brave" }, NOW - 2 * 60 * 60, NOW),
    "Cached · 2 h ago · also on Brave",
  );
  assert.equal(
    provenance({ kind: "local" }, NOW - 30, NOW),
    "Cached · just now",
  );
  assert.equal(provenance({ kind: "local" }, undefined, NOW), "Cached");
  assert.equal(
    provenance({ kind: "local" }, NOW - 8 * DAY, NOW),
    "Cached · 27 Nov 2025",
  );
  assert.equal(
    provenance({ kind: "federated", provider: "searxng" }, undefined, NOW),
    "federated",
  );
});

test("provider names follow shared copy", () => {
  assert.equal(
    provenance({ kind: "live", provider: "searxng" }, undefined, NOW),
    "Live · SearXNG",
  );
  assert.equal(
    provenance({ kind: "live", provider: "brave" }, undefined, NOW),
    "Live · Brave",
  );
  assert.equal(
    provenance({ kind: "live", provider: "tavily" }, undefined, NOW),
    "Live · Tavily",
  );
  assert.equal(
    provenance({ kind: "live", provider: "kagi" }, undefined, NOW),
    "Live · kagi",
  );
});

test("badge follows origin kind", () => {
  assert.equal(badge({ kind: "live" }), "Live");
  assert.equal(badge({ kind: "local" }), "Cached");
  assert.equal(badge({ kind: "both" }), "Cached");
  assert.equal(badge({ kind: "federated" }), "");
});

test("retrieval handles missing and future times", () => {
  assert.equal(retrieval(undefined, NOW), "");
  assert.equal(retrieval(NOW + 60, NOW), "just now");
  assert.equal(retrieval(NOW - DAY, NOW), "1 day ago");
});

test("page-derived text renders as one plain line", () => {
  assert.equal(plainText("  line one\nline\ttwo\u0000  "), "line one line two");
  assert.equal(
    plainText("[click](javascript:alert(1))"),
    "[click](javascript:alert(1))",
  );
});

test("only http and https URLs pass the open allowlist", () => {
  assert.equal(safeWebUrl("https://tokio.rs/"), "https://tokio.rs/");
  assert.equal(safeWebUrl("http://example.com/a"), "http://example.com/a");
  assert.equal(safeWebUrl("javascript:alert(1)"), undefined);
  assert.equal(safeWebUrl("file:///etc/passwd"), undefined);
  assert.equal(safeWebUrl("furrowly://read?url=https://tokio.rs"), undefined);
  assert.equal(safeWebUrl("not a url"), undefined);
});
