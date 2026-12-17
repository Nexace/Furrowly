import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

import {
  FrameDecoder,
  FrameError,
  MAX_FRAME_BYTES,
  encodeFrame,
} from "./frame.ts";

const FIXTURES = join(
  process.cwd(),
  "../../crates/furrowly-api/tests/fixtures/v1",
);

test("frame round trip across chunk boundaries", () => {
  const payload = Buffer.from(
    JSON.stringify({ jsonrpc: "2.0", id: 7, result: { ok: true } }),
  );
  const framed = encodeFrame(payload);

  const third = Math.ceil(framed.length / 3);
  const decoder = new FrameDecoder();
  const out = [
    ...decoder.push(framed.subarray(0, third)),
    ...decoder.push(framed.subarray(third, third * 2)),
    ...decoder.push(framed.subarray(third * 2)),
  ];

  assert.equal(out.length, 1);
  assert.deepEqual(out[0], payload);
});

test("decoder yields back-to-back frames from one chunk", () => {
  const first = Buffer.from('{"a":1}');
  const second = Buffer.from('{"b":2}');
  const decoder = new FrameDecoder();

  const out = decoder.push(
    Buffer.concat([encodeFrame(first), encodeFrame(second)]),
  );

  assert.deepEqual(out, [first, second]);
});

test("decoder rejects frames over 8 MiB", () => {
  const header = Buffer.alloc(4);
  header.writeUInt32BE(MAX_FRAME_BYTES + 1);
  const decoder = new FrameDecoder();

  assert.throws(() => decoder.push(header), FrameError);
});

test("decodes every response fixture", () => {
  const files = readdirSync(FIXTURES).filter(
    (name) => name.includes(".response.") || name.startsWith("error."),
  );
  assert.ok(files.length > 0);

  for (const name of files) {
    const bytes = readFileSync(join(FIXTURES, name));
    const decoder = new FrameDecoder();
    const payloads = decoder.push(encodeFrame(bytes));

    assert.equal(payloads.length, 1, name);
    const message = JSON.parse(payloads[0].toString("utf8"));
    assert.equal(message.jsonrpc, "2.0", name);
    assert.equal(typeof message.id, "number", name);
    assert.ok("result" in message || "error" in message, name);
  }
});
