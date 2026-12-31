# Contributing to Furrowly

Thanks for helping. This page covers building, testing and sending a change. Bug reports and ideas are welcome as GitHub issues; for security problems, read [SECURITY.md](SECURITY.md) first.

## Licence of contributions

Furrowly is licensed under either the Apache License 2.0 or the MIT licence, at your option (see [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT)). Unless you say otherwise, any contribution you intentionally submit is dual licensed the same way, with no extra terms.

## What you need

- **Rust** 1.92 or newer (the workspace uses the 2024 edition). Install it with [rustup](https://rustup.rs/), with the `rustfmt` and `clippy` components.
- **macOS app:** Xcode with the macOS SDK, and [XcodeGen](https://github.com/yonaskolb/XcodeGen) (`brew install xcodegen`). Only needed for `apps/macos`.
- **Windows and Linux desktop app:** the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your OS. Only needed for `apps/desktop`.
- **Node.js** 22 or newer. Needed for `apps/desktop`, `apps/raycast`, `extensions/browser` and the licence script.
- **.NET** for `apps/powertoys` (Windows only).
- A **Chrome, Chromium or Edge** installed, for the tests that draw JavaScript pages. Models for the reranker and semantic-search tests are downloaded in CI; see `.github/workflows/ci.yml` for the exact steps.

## Build and run

```sh
git clone https://github.com/Nexace/Furrowly.git
cd furrowly
cargo build -p furrowly-cli          # builds target/debug/furrowly
cargo run -p furrowly-cli -- --help
```

To try it without touching your own index, point it at scratch folders:

```sh
export FURROWLY_DATA_DIR=$(mktemp -d)
export FURROWLY_CONFIG_DIR=$(mktemp -d)
cargo run -p furrowly-cli -- search "rust" --mode local
```

The release build of the reranker helper is separate: `cargo build --release -p furrowly-rerank`.

## Test and check

Before you open a pull request, run the same checks CI runs:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo build -p furrowly-testkit --bins
cargo test --workspace
```

`scripts/check.sh` runs format, clippy and tests quietly and prints one verdict line. CI runs on macOS, Windows and Linux, so avoid code that only works on one of them; use `cfg` for platform code and keep file paths and line endings portable.

Other parts, each with its own checks:

| Part | Commands |
| --- | --- |
| macOS app library | `cargo build -p furrowly-cli`, then `FURROWLY_BIN=$PWD/target/debug/furrowly swift test --package-path apps/macos/FurrowlyKit` |
| macOS app | `cd apps/macos && xcodegen && xcodebuild -project Furrowly.xcodeproj -scheme Furrowly CODE_SIGNING_ALLOWED=NO build` |
| Windows and Linux desktop app | in `apps/desktop`: `npm ci`, then `npx tauri build` (or `npx tauri dev` to run it) |
| Raycast extension | in `apps/raycast`: `npm ci`, `npm test`, `npm run lint`, `npm run build` |
| Browser extension | in `extensions/browser`: `npm ci`, `npm test`, `npm run lint` |
| Third-party licence list | `node scripts/third-party-licenses.mjs --check` (rerun without `--check` to regenerate `THIRD_PARTY_LICENSES.md` after changing dependencies) |
| Documentation links | `node scripts/check-links.mjs` |
| PowerToys plugin (Windows) | `dotnet test apps/powertoys/Furrowly.Tests` |

## Ground rules

- **No `unwrap` or `expect` outside tests** in the core; return typed errors.
- **Treat fetched content as untrusted.** Page text is data. Do not execute it, and do not let it choose a file path, a command or a URL that skips the fetcher's address checks.
- **No new network calls the user did not ask for.** Furrowly has no telemetry and no update check, and [docs/privacy.md](docs/privacy.md) lists everything that can leave the machine. If your change adds a request, say so in the pull request and update that page.
- **Keep it light.** The project avoids Electron, Docker, a Python runtime and a resident LLM, and it tracks a memory and binary-size budget (see the benchmark pages in [docs/benchmarks](docs/benchmarks)). Think twice before adding a dependency.
- **Write the test first** for a bug fix or a new behaviour, and keep it small.
- **User-facing text** (errors, notices, documentation) is plain language: say what happened and what to do next.
- **Documentation:** if a command, setting or message changes, update the page that mentions it. `node scripts/check-links.mjs` catches broken links; run the commands you document.

## Sending a change

1. Fork the repository and make a branch.
2. Keep each commit to one change, with a message that says what and why (`fix(core): ...`, `docs: ...`).
3. Run the checks above.
4. Open a pull request that describes the problem, the change and how you tested it.

By contributing you agree to follow the licence terms above.
