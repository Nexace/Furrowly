import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { anchors, links, slug } from './check-links.mjs';

test('slug follows the GitHub rule', () => {
  assert.equal(slug('Where the settings live'), 'where-the-settings-live');
  assert.equal(slug('`furrowly.toml` will not load'), 'furrowlytoml-will-not-load');
  assert.equal(slug('I am offline?'), 'i-am-offline');
  assert.equal(slug('snake_case stays'), 'snake_case-stays');
});

test('anchors number repeated headings and skip fenced code', () => {
  const text = '# A\n## B\n## B\n```\n# not a heading\n```\n';
  assert.deepEqual([...anchors(text)], ['a', 'b', 'b-1']);
});

test('links finds inline and reference links outside code', () => {
  const text = 'see [x](docs/a.md#b) and `[y](nope.md)`\n```\n[z](no.md)\n```\n[ref]: other.md\n';
  assert.deepEqual(
    links(text).map((l) => l.target),
    ['docs/a.md#b', 'other.md'],
  );
});

test('real check fails on a broken link in a temp dir', () => {
  const dir = mkdtempSync(join(tmpdir(), 'furrowly-links-'));
  try {
    writeFileSync(join(dir, 'README.md'), '# x\n[broken](nope.md)\n');
    writeFileSync(join(dir, 'CONTRIBUTING.md'), '# c\n');
    writeFileSync(join(dir, 'SECURITY.md'), '# s\n');
    mkdirSync(join(dir, 'docs', 'sub'), { recursive: true });
    writeFileSync(join(dir, 'docs', 'sub', 'page.md'), '# p\n[also broken](../also-nope.md)\n');
    const script = fileURLToPath(new URL('./check-links.mjs', import.meta.url));
    const run = spawnSync(process.execPath, [script, dir], { encoding: 'utf8' });
    assert.equal(run.status, 1, run.stderr);
    assert.match(run.stderr, /nope\.md does not exist/);
    assert.match(run.stderr, /also-nope\.md does not exist/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
