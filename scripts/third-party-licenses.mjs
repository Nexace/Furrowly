#!/usr/bin/env node
// Generates THIRD_PARTY_LICENSES.md from `cargo tree` and the licence files of each dependency in the
// local cargo registry. `--check` fails when the committed file is out of date (CI).
// Needs the dependencies to be downloaded (`cargo fetch --locked`). Node built-ins only.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const cmp = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const out = join(root, "THIRD_PARTY_LICENSES.md");
const check = process.argv.includes("--check");

const tree = execFileSync(
  "cargo",
  // `--color never`: CI sets CARGO_TERM_COLOR=always, which colours the `(*)` repeat marker.
  ["tree", "--color", "never", "--workspace", "-e", "normal,build", "--prefix", "none", "--target", "all", "--locked", "-f", "{p}|{l}"],
  { cwd: root, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
);

// "name vX.Y.Z[ (proc-macro)][ (/local/path)]|licence[ (*)]"
const crates = new Map();
for (const line of tree.split("\n")) {
  const bar = line.lastIndexOf("|");
  if (bar < 0) continue;
  const left = line.slice(0, bar).trim();
  const license = line.slice(bar + 1).replace(/\s*\(\*\)\s*$/, "").trim();
  const m = /^(\S+) v(\S+)(.*)$/.exec(left);
  if (!m || (m[3].includes("(/") && !m[3].includes("/vendor/"))) continue; // skip workspace crates (local paths); vendored third-party crates stay in
  crates.set(`${m[1]} ${m[2]}`, { name: m[1], version: m[2], license: license || "(none declared)" });
}

const cargoHome = process.env.CARGO_HOME ?? join(homedir(), ".cargo");

// Licence gate: every dependency must offer at least one allowed licence (an `OR` needs one allowed side).
const ALLOWED = new Set([
  "MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "Unlicense",
  "CC0-1.0", "CDLA-Permissive-2.0", "BSL-1.0", "MPL-2.0", "zlib-acknowledgement",
]);
function allowed(expr) {
  const tokens = expr.replace(/\//g, " OR ").match(/\(|\)|[^\s()]+/g) ?? [];
  let i = 0;
  const orExpr = () => {
    let ok = andExpr();
    while (tokens[i] === "OR") { i++; const r = andExpr(); ok = ok || r; }
    return ok;
  };
  const andExpr = () => {
    let ok = atom();
    while (tokens[i] === "AND") { i++; const r = atom(); ok = ok && r; }
    return ok;
  };
  const atom = () => {
    if (tokens[i] === "(") { i++; const ok = orExpr(); i++; return ok; }
    const id = tokens[i++];
    if (tokens[i] === "WITH") i += 2;
    return ALLOWED.has(id);
  };
  return tokens.length > 0 && orExpr();
}
const refused = [...crates.values()].filter((c) => !allowed(c.license));
if (refused.length) {
  console.error("dependencies without an allowed licence:\n" + refused.map((c) => `  ${c.name} ${c.version}: ${c.license}`).join("\n"));
  process.exit(3);
}

const registries = join(cargoHome, "registry", "src");
if (!existsSync(registries)) {
  console.error(`no cargo registry at ${registries}: run \`cargo fetch --locked\` first`);
  process.exit(2);
}
const roots = readdirSync(registries).map((d) => join(registries, d));
const textOf = new Map(); // hash -> { text, crates: [] }
const withoutText = [];
for (const c of [...crates.values()].sort((a, b) => cmp(a.name + " " + a.version, b.name + " " + b.version))) {
  const dir = roots.map((r) => join(r, `${c.name}-${c.version}`)).find(existsSync) ?? [join(root, "vendor", c.name)].find(existsSync);
  const files = dir
    ? readdirSync(dir)
        .filter((f) => /^(licen[cs]e|copying|unlicense|notice)/i.test(f) && statSync(join(dir, f)).isFile())
        .sort()
    : [];
  if (files.length === 0) withoutText.push(c);
  for (const f of files) {
    const text = readFileSync(join(dir, f), "utf8").replace(/\r\n/g, "\n").trim();
    if (!text) continue;
    const hash = createHash("sha256").update(text).digest("hex");
    const entry = textOf.get(hash) ?? { text, crates: [] };
    entry.crates.push(`${c.name} ${c.version}`);
    textOf.set(hash, entry);
  }
}

// Packages that ship no licence file: rebuild the notice from the SPDX template with the declared authors.
const MIT_TEXT = (who) => `MIT License

Copyright (c) ${who}

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of
the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO
THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.`;
const BSD3_TEXT = (who) => `BSD 3-Clause License

Copyright (c) ${who}
All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following
   disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the
   following disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote
   products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES,
INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`;
const reconstructed = [];
const noText = [];
for (const c of withoutText) {
  const dir = roots.map((r) => join(r, `${c.name}-${c.version}`)).find(existsSync) ?? [join(root, "vendor", c.name)].find(existsSync);
  let who = `the ${c.name} authors`;
  if (dir && existsSync(join(dir, "Cargo.toml"))) {
    const m = /^authors\s*=\s*\[([^\]]*)\]/m.exec(readFileSync(join(dir, "Cargo.toml"), "utf8"));
    const names = m ? [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1].replace(/\s*<[^>]*>/, "")) : [];
    if (names.length) who = names.join(", ");
  }
  const expr = c.license;
  let text = null;
  if (/\bMIT\b/.test(expr)) text = MIT_TEXT(who);
  else if (/\bBSD-3-Clause\b/.test(expr)) text = BSD3_TEXT(who);
  if (text) {
    const hash = createHash("sha256").update(text).digest("hex");
    const entry = textOf.get(hash) ?? { text, crates: [] };
    entry.crates.push(`${c.name} ${c.version}`);
    textOf.set(hash, entry);
    reconstructed.push(c);
  } else noText.push(c);
}

const byLicense = new Map();
for (const c of crates.values()) byLicense.set(c.license, (byLicense.get(c.license) ?? 0) + 1);

const lines = [];
lines.push("# Third-party licenses", "");
lines.push(
  "Furrowly is licensed `MIT OR Apache-2.0` (see `LICENSE-MIT` and `LICENSE-APACHE`). The release binaries",
  "statically include the Rust crates listed below. This file is generated by",
  "`node scripts/third-party-licenses.mjs`; do not edit it by hand. CI runs it with `--check`.",
  "",
  "Models and data are listed in `NOTICE`.",
  "",
  `${crates.size} crates in the normal and build dependency graph of the workspace.`,
  "",
  "## Licence summary",
  "",
  "| Licence expression | Crates |",
  "| --- | --- |",
  ...[...byLicense.entries()].sort((a, b) => b[1] - a[1] || cmp(a[0], b[0])).map(([l, n]) => `| ${l} | ${n} |`),
  "",
  "## Crates",
  "",
  ...[...crates.values()].sort((a, b) => cmp(a.name + " " + a.version, b.name + " " + b.version)).map((c) => `- ${c.name} ${c.version}: ${c.license}`),
  "",
);
if (withoutText.length) {
  lines.push("## Crates whose package carries no licence file", "");
  lines.push(
    "For MIT and BSD-3-Clause crates the notice below is rebuilt from the SPDX template with the authors declared in",
    "the package's `Cargo.toml`. Apache-2.0 crates are covered by the standard text in `LICENSE-APACHE`; MPL-2.0",
    "crates by https://www.mozilla.org/MPL/2.0/, with their source on https://crates.io.",
    "",
  );
  lines.push(...withoutText.map((c) => `- ${c.name} ${c.version}: ${c.license}${reconstructed.includes(c) ? " (notice reconstructed)" : ""}`), "");
}
lines.push("## Licence texts", "", "Each distinct text appears once, followed by the crates that ship it.", "");
for (const { text, crates: used } of [...textOf.values()].sort((a, b) => b.crates.length - a.crates.length || cmp(a.text, b.text))) {
  lines.push("```text", text, "```", "", `Used by: ${used.join(", ")}`, "");
}
const body = lines.join("\n");

if (check) {
  const current = existsSync(out) ? readFileSync(out, "utf8") : "";
  if (current !== body) {
    console.error("THIRD_PARTY_LICENSES.md is out of date: run `node scripts/third-party-licenses.mjs`");
    // Show where it differs, so a CI-only difference can be diagnosed from the log.
    const a = current.split("\n");
    const b = body.split("\n");
    const at = a.findIndex((line, i) => line !== b[i]);
    const first = at < 0 ? Math.min(a.length, b.length) : at;
    console.error(`first difference at line ${first + 1} (committed ${a.length} lines, generated ${b.length} lines):`);
    for (let i = first; i < first + 6; i++) {
      console.error(`  committed: ${JSON.stringify((a[i] ?? "").slice(0, 160))}`);
      console.error(`  generated: ${JSON.stringify((b[i] ?? "").slice(0, 160))}`);
    }
    process.exit(1);
  }
  console.log("THIRD_PARTY_LICENSES.md is up to date");
} else {
  writeFileSync(out, body);
  console.log(`wrote ${out} (${crates.size} crates, ${textOf.size} distinct texts, ${withoutText.length} without a licence file, ${noText.length} of those without a text)`);
}
