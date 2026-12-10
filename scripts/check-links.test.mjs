import test from 'node:test';
import assert from 'node:assert/strict';
import { anchors, links, slug } from './check-links.mjs';

test('slug follows the GitHub rule', () => {
  assert.equal(slug('Where the settings live'), 'where-the-settings-live');
  assert.equal(slug('`furrowly.toml` will not load'), 'furrowlytoml-will-not-load');
  assert.equal(slug('I am offline?'), 'i-am-offline');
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
