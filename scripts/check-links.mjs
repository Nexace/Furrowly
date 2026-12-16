#!/usr/bin/env node
// Checks relative links and #anchors in README.md, CONTRIBUTING.md, SECURITY.md and docs/**/*.md (except docs/plans).
// Node built-ins only. External (http, https, mailto) links are not fetched.
// shortcut: anchors use GitHub's slug rule for ATX headings only (no raw-HTML ids), upgrade if a doc needs one.
import { readFileSync, existsSync, readdirSync, statSync } from 'node:fs';
import { dirname, join, resolve, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');

export function slug(heading) {
  return heading
    .trim()
    .toLowerCase()
    .replace(/<[^>]*>/g, '')
    .replace(/[`*~]/g, '')
    .replace(/[^\p{L}\p{N}_\- ]/gu, '')
    .replace(/ /g, '-');
}

// Anchors of a Markdown file; repeated headings get -1, -2 like GitHub. Fenced code is skipped.
export function anchors(text) {
  const seen = new Map();
  const out = new Set();
  let fence = false;
  for (const line of text.split('\n')) {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    if (fence) continue;
    const m = /^#{1,6}\s+(.*?)\s*#*\s*$/.exec(line);
    if (!m) continue;
    const base = slug(m[1].replace(/\[([^\]]*)\]\([^)]*\)/g, '$1'));
    const n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    out.add(n === 0 ? base : `${base}-${n}`);
  }
  return out;
}

// Link targets in inline links, images and reference definitions; fenced and inline code skipped.
export function links(text) {
  const found = [];
  let fence = false;
  text.split('\n').forEach((raw, i) => {
    if (/^\s*(```|~~~)/.test(raw)) {
      fence = !fence;
      return;
    }
    if (fence) return;
    const line = raw.replace(/`[^`]*`/g, '');
    for (const m of line.matchAll(/!?\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+"[^"]*")?\s*\)/g)) {
      found.push({ target: m[1], line: i + 1 });
    }
    const ref = /^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s+.*)?$/.exec(line);
    if (ref) found.push({ target: ref[1], line: i + 1 });
  });
  return found;
}

function collectFiles(base) {
  // README.md, CONTRIBUTING.md and SECURITY.md are required: a missing one is a problem, not a skip.
  const required = ['README.md', 'CONTRIBUTING.md', 'SECURITY.md'].map((f) => join(base, f));
  const missing = required.filter((f) => !existsSync(f));
  const list = required.filter((f) => existsSync(f));
  const docs = join(base, 'docs');
  const plans = join(docs, 'plans');
  const walk = (dir) => {
    if (!existsSync(dir)) return;
    for (const name of readdirSync(dir).sort()) {
      const p = join(dir, name);
      if (p === plans) continue;
      if (statSync(p).isDirectory()) walk(p);
      else if (name.endsWith('.md')) list.push(p);
    }
  };
  walk(docs);
  return { list, missing };
}

export function check(rootDir = root) {
  const base = resolve(rootDir);
  const cache = new Map();
  const anchorsOf = (file) => {
    if (!cache.has(file)) cache.set(file, anchors(readFileSync(file, 'utf8')));
    return cache.get(file);
  };
  const { list, missing } = collectFiles(base);
  const problems = missing.map((f) => `${relative(base, f)}: missing required file`);
  for (const file of list) {
    const name = relative(base, file);
    for (const { target, line } of links(readFileSync(file, 'utf8'))) {
      if (/^[a-z][a-z0-9+.-]*:/i.test(target)) continue; // http, https, mailto, ...
      const [pathPart, rawFragment] = target.split('#');
      const fragment = rawFragment === undefined ? undefined : decodeURIComponent(rawFragment);
      const dest = pathPart === '' ? file : resolve(dirname(file), decodeURIComponent(pathPart));
      if (relative(base, dest).startsWith('..')) {
        problems.push(`${name}:${line}: ${target} leaves the repository`);
        continue;
      }
      if (!existsSync(dest)) {
        problems.push(`${name}:${line}: ${target} does not exist`);
        continue;
      }
      if (fragment && dest.endsWith('.md') && !anchorsOf(dest).has(fragment.toLowerCase())) {
        problems.push(`${name}:${line}: ${target} has no heading "${fragment}"`);
      }
    }
  }
  return { problems, count: list.length };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { problems, count } = check(process.argv[2]);
  if (problems.length > 0) {
    console.error(problems.join('\n'));
    console.error(`\n${problems.length} broken link(s) in ${count} files`);
    process.exit(1);
  }
  console.log(`links ok in ${count} files`);
}
