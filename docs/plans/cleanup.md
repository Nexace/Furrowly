# Final Cleanup and Sensitive-Information Scan Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Leave the repository clean, documented and free of sensitive information before Furrowly is made public or released: no dead code or leftover experiments, audited dependencies, current docs, and a verified-clean scan of every file and every commit in history.

**Architecture:** Runs last, after every implemented phase (order 1 → 2 → 3 → 6 → 4 → 5 → cleanup). Tasks 1–5 tidy the tree and can run in parallel; Task 6 scans the finished tree and the full git history; Task 7 adds guards so nothing sensitive gets back in; Task 8 is the final verification. Nothing here changes product behavior.

**Tech Stack:** gitleaks, trufflehog, cargo-deny, cargo-audit, cargo-machete, ripgrep.

**Spec:** Notion page "Self-Growing Local Web Search Engine — Project Specification" (section 9 privacy and security; section 11 validation and release criteria; section 13 open decisions).

## Global Constraints

- Work on a branch `cleanup`, never on `main`. No history rewrite, force-push, remote-branch deletion or file deletion outside this plan without the user's explicit yes in chat.
- Run after every planned phase that will ship is merged. If a phase is skipped, note it in the final report.
- Sensitive information means: API keys and tokens (GitHub `gho_`/`ghp_`, OpenAI-style `sk-`, AWS `AKIA`, Brave/Tavily keys, Furrowly's own API bearer token), private keys and certificates (`.p12`, `.pem`, `-----BEGIN`), passwords, `.env` files, `credentials.toml`, cookies and browser profile data, SQLite databases (`*.db`, `*.sqlite`, `-wal`, `-shm`), the user's email address, home-directory paths (`/Users/<name>`, `C:\Users\<name>`, `/home/<name>`), machine names, and real personal content captured in test fixtures (search queries, signed-in pages, screenshots).
- A secret found anywhere in history is treated as leaked: the user rotates it first, then decides whether to rewrite history. Removing it from the latest commit alone is not enough.
- After every task: `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, then `graphify update .`.
- OpenCode tasks: the coordinator runs `opencode run -m "opencode-go/deepseek-v4.1-flash#max" "<the task text>"`, reviews the diff, runs the checks and commits. OpenCode never commits.

## Review Focus

1. **A secret that exists only in an old commit** (added then deleted) → must be found; Task 6 scans `--log-opts=--all`, not just the working tree.
2. **A real person's data inside a test fixture** (a saved DuckDuckGo page with a real query, a browser-history import fixture copied from a real profile, a screenshot) → found by Task 6's manual fixture review, replaced with synthetic data.
3. **Absolute paths to the developer's machine** in docs, plans, scripts or generated files (`graphify-out/`) → found by Task 6's path search; replaced with relative or placeholder paths.
4. **A false positive in a test** (a fake key used to test redaction) → allowed only through a `.gitleaks.toml` allowlist entry naming the file and the reason, never by turning a rule off.
5. **Deleting something still in use** (an "unused" dependency behind a feature flag, a "dead" function called only from tests on one OS) → caught by the full three-OS CI run in Task 8 before merge.

---

## Workers

| Task | Worker | Reviewer |
| --- | --- | --- |
| 1 Unused dependencies and dead code | OpenCode `#max` | Sonnet |
| 2 Leftover files and experiments | OpenCode `#max` (list), coordinator (delete after user yes) | Haiku |
| 3 Dependency audit | OpenCode `#max` | Sonnet |
| 4 Documentation | OpenCode `#max` | Sonnet |
| 5 Plans and agent instructions | OpenCode `#max` | Haiku |
| 6 Full sensitive-information scan | Opus | Opus |
| 7 Guards against new leaks | OpenCode `#max` | Sonnet |
| 8 Final verification | Sonnet | Opus |

## Execution Order

| Wave | Tasks |
| --- | --- |
| 1 | 1, 2, 3, 4, 5 |
| 2 | 6 |
| 3 | 7 |
| 4 | 8 |

---

### Task 1: Unused dependencies and dead code

**Files:** `Cargo.toml`, `crates/*/Cargo.toml`, any source file with dead code.

- [ ] **Step 1:** `cargo install cargo-machete --locked`, run `cargo machete`. Remove each reported dependency unless it is used behind a feature flag or only on one OS (check with `rg` first; keep and add `[package.metadata.cargo-machete] ignored` with a one-line reason if so).
- [ ] **Step 2:** Run `cargo clippy --all-targets --all-features -- -D warnings -W dead_code -W unused`. Delete dead code it reports; remove `#[allow(dead_code)]` attributes that no longer hide anything.
- [ ] **Step 3:** `rg -n "TODO|FIXME|XXX|HACK|dbg!\(|println!\(" crates/` — resolve or delete each; `println!` stays only in CLI output code. `shortcut:` comments stay.
- [ ] **Step 4:** Run the checks. Expected: all pass on this machine. Commit `chore: remove unused dependencies and dead code`.

### Task 2: Leftover files and experiments

- [ ] **Step 1:** List candidates, do not delete yet: `furrowly-tauri-spike/` (its results are recorded in the Notion spec), `docs/plans/*-ledger.md` and other progress logs, scratch scripts, stale fixtures no test references (`rg` each fixture filename), large files (`git ls-files -z | xargs -0 du -k | sort -rn | head -20`), and remote branches already merged (`git branch -r --merged origin/main`).
- [ ] **Step 2:** The coordinator shows the list to the user and waits for a yes per group. Delete approved files in the branch; delete approved merged remote branches with `git push origin --delete <name>` only after the yes.
- [ ] **Step 3:** Commit `chore: remove leftover experiments and progress logs`.

### Task 3: Dependency audit

**Files:** Create `deny.toml`; modify `.github/workflows/ci.yml`.

- [ ] **Step 1:** `cargo install cargo-deny cargo-audit --locked`. Run `cargo audit` and `cargo deny check`.
- [ ] **Step 2:** `deny.toml`: `[advisories]` deny vulnerabilities and unmaintained crates; `[licenses]` allow MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0, MPL-2.0 (add others only with a reason line); `[bans]` deny duplicate major versions as a warning; `[sources]` allow crates.io only.
- [ ] **Step 3:** Fix each finding by upgrading; if an advisory has no fix, add an `ignore` entry with the advisory ID, reason and a date to revisit.
- [ ] **Step 4:** Add a `cargo deny check` job to CI (Linux only is enough). Expected: green. Commit `chore: dependency audit with cargo-deny`.

### Task 4: Documentation

**Files:** `README.md`, create `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`.

- [ ] **Step 1:** README: what Furrowly is (one paragraph), install per OS, quick start (`furrowly search`, `furrowly fetch`), registering the MCP server with Claude Code, Codex, Cursor and OpenCode, the Firecrawl/Tavily-compatible API (base URL, token location, supported endpoints table from Phase 6), configuration file location and options, resource budgets, and the DuckDuckGo "unofficial default" note. Every command shown must run as written; the reviewer runs them.
- [ ] **Step 2:** CHANGELOG: one section per phase that shipped, user-facing changes only.
- [ ] **Step 3:** SECURITY: how to report a vulnerability, what Furrowly never does (CAPTCHA solving, stealth, typing passwords), SSRF and untrusted-content handling in two lines each.
- [ ] **Step 4:** Commit `docs: README, changelog, contributing and security policy`.

### Task 5: Plans and agent instructions

- [ ] **Step 1:** Move finished plans to `docs/plans/done/`; keep unfinished ones in place with a status line at the top.
- [ ] **Step 2:** Update `CLAUDE.md` and `AGENTS.md`: current decisions (Phase 6 API, browser worker, process model with `furrowly serve`), current OpenCode command, and remove anything no longer true.
- [ ] **Step 3:** Commit `docs: archive finished plans, refresh agent instructions`.

### Task 6: Full sensitive-information scan

This task finds and reports. It edits only files in the current tree and only after the coordinator confirms each finding is real; it never rewrites history.

- [ ] **Step 1:** Install the scanners: `brew install gitleaks trufflehog` (macOS; on other OSes use their official release binaries).
- [ ] **Step 2:** Scan every file and every commit on every branch:

```bash
gitleaks git --log-opts="--all" --redact --report-format json --report-path /tmp/furrowly-gitleaks.json .
gitleaks dir --redact .
trufflehog git file://. --results=verified,unknown --json > /tmp/furrowly-trufflehog.json
```

Expected: both exit 0 with no findings, or every finding is listed for Step 5.
- [ ] **Step 3:** Search the tree and history for personal data the scanners don't cover:

```bash
rg -n --hidden -g '!.git' -e '/Users/[A-Za-z]' -e 'C:\\\\Users\\\\' -e '/home/[a-z]' -e '@gmail\.com' -e 'BEGIN (RSA|OPENSSH|EC|PRIVATE)' -e 'Cookie:' -e 'Authorization: Bearer [A-Za-z0-9]'
git log --all -p | rg -n -e '/Users/[A-Za-z]' -e '@gmail\.com' | head -50
git ls-files | rg -i -e '\.(db|sqlite|sqlite3|db-wal|db-shm|p12|pem|key|env)$' -e 'credentials\.toml' -e 'cookies'
```

Expected: no matches, or each match listed for Step 5. Example placeholders in docs (`<YOUR_API_KEY>`, `/path/to/furrowly`) are fine.
- [ ] **Step 4:** Open every test fixture (`crates/**/tests/fixtures/**`) and every image in the repo. Confirm each is synthetic or a public page with no personal search queries, account names, signed-in content or real browser history. Replace anything real with a synthetic equivalent.
- [ ] **Step 5:** Write the findings to the coordinator as a table: what, file or commit, still in the current tree (yes/no), real or false positive. The coordinator then:
  - removes real findings from the current tree in this branch;
  - adds false positives to `.gitleaks.toml` with the path and a reason;
  - for any real secret found in history, tells the user to rotate it now and asks whether to rewrite history (`git filter-repo`) — a force-push to `main` happens only on the user's explicit yes.
- [ ] **Step 6:** Re-run Steps 2–3. Expected: no real findings. Commit `chore: remove sensitive data found by full scan`.

### Task 7: Guards against new leaks

**Files:** `.gitignore`, create `.gitleaks.toml`, modify `.github/workflows/ci.yml`.

- [ ] **Step 1:** `.gitignore` covers: `target/`, `*.db`, `*.sqlite*`, `*-wal`, `*-shm`, `.env*`, `credentials.toml`, `*.p12`, `*.pem`, `graphify-out/cache/`, `furrowly-tauri-spike/`, `.DS_Store`, browser profile directories under any test data dir.
- [ ] **Step 2:** CI job `secrets`: `gitleaks/gitleaks-action` (or the gitleaks binary) on every push and pull request, using `.gitleaks.toml`.
- [ ] **Step 3:** Prove the guard works: on a throwaway branch, commit a fake key in gitleaks' detectable format, push, confirm the `secrets` job fails, then delete the throwaway branch locally and remotely. Never merge it.
- [ ] **Step 4:** Commit `ci: block secrets and local data files`.

### Task 8: Final verification

- [ ] **Step 1:** CI green on macOS, Windows and Linux, including `cargo deny` and `secrets`.
- [ ] **Step 2:** Fresh clone into a temporary directory, follow the README from scratch on this machine: build, `furrowly status`, `furrowly search --mode local`, register the MCP server and run one tool call. Every README command works as written.
- [ ] **Step 3:** Re-run `scripts/bench.sh`; compare binary size, startup, idle and search memory with the spec targets; add a "Release check" section to the latest `docs/benchmarks/` file. Report misses plainly.
- [ ] **Step 4:** Open the pull request with a summary: what was removed, the audit result, the scan result (tree and history), guards added, and any decisions left to the user (license, history rewrite, making the repository public).

## Done When

The full scan of the tree and of every commit on every branch has no real findings (or the user has decided what to do about each one), CI including the secrets and dependency checks is green on all three systems, the README works from a fresh clone, and the user has the list of remaining decisions.

## Decisions Left to the User

- License (spec section 13 open decision) — required before making the repository public.
- Whether to rewrite history if Task 6 finds a real secret in an old commit.
- Whether to make the repository public.
