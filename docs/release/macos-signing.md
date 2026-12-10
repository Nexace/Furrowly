# macOS signing and notarization

`.github/workflows/release-macos.yml` builds `Furrowly-<version>-macos-universal.dmg` and its `.sha256`.

| Trigger | Signing | Notarized | Output |
| --- | --- | --- | --- |
| Push of a `v*` tag on `main` history, no Apple secrets (the default) | Ad-hoc (`--sign -`), the unsigned distribution | No | Draft GitHub Release |
| Push of a `v*` tag on `main` history, all six Apple secrets present (optional) | Developer ID | Yes, DMG stapled | Draft GitHub Release |
| `workflow_dispatch`, pull requests (forks included) | Ad-hoc | No | Workflow artifact only |

macOS ships unsigned by decision (no paid Apple Developer ID): users do the first-run override in `docs/install.md`. The Developer ID and notarization steps below stay in the workflow and run only when the secrets exist. The DMG carries the licence files and, when ad-hoc, an "Open Furrowly first" note. The release job also uploads a `SHA256SUMS` covering every asset of the draft.

Only tag pushes enter the `release` environment, so pull requests and manual runs never receive the secrets. The job that holds the secrets has a read-only token; a separate job with `contents: write` creates the draft release from the uploaded artifact.

## Pipeline

1. `scripts/macos/build-core-universal.sh` builds `furrowly-cli` for `aarch64-apple-darwin` and `x86_64-apple-darwin` and merges them with `lipo` into `target/universal/furrowly`.
2. The workflow imports the `.p12` into a temporary keychain with a random password and `set-key-partition-list -S apple-tool:,apple:`. An `always()` step deletes the keychain, the `.p12` and the `.p8`.
3. `scripts/macos/sign-notarize.sh app` signs inside-out, never with `--deep`: first the core (`--identifier dev.furrowly.core --options runtime --timestamp`), then `xcodebuild archive` and `-exportArchive` (`method = developer-id`, manual signing) with `FURROWLY_CORE_BINARY` pointing at the signed core. It checks that the bundled core keeps its `dev.furrowly.core` signature.
4. `scripts/macos/make-dmg.sh` builds a UDZO DMG with an `/Applications` link and signs it.
5. `scripts/macos/sign-notarize.sh notarize <dmg>` submits the DMG with `notarytool --wait`, always saves the notarization log, fails unless the status is `Accepted`, staples the DMG, then runs `stapler validate`, `codesign --verify --strict`, `spctl -t open` on the DMG and `spctl -t exec` on the mounted app, which must report `source=Notarized Developer ID`.

We notarize the DMG only, not a zip of the app first. One submission covers the DMG and the app inside it, because Apple records the code directory hash of every nested signature. The stapled ticket travels with the DMG, so a first launch works offline. The app copied out of the DMG is not stapled itself; Gatekeeper finds its ticket online on first launch. Stapling the app as well would need a second submission and roughly doubles release time.

## Secrets to create

Create a GitHub environment named `release` (Settings > Environments). Add required reviewers, and under "Deployment branches and tags" allow only tags matching `v*`. Add these environment secrets, with exactly these names:

| Secret | Value |
| --- | --- |
| `MACOS_DEVELOPER_ID_P12_BASE64` | Your "Developer ID Application" certificate and its private key, exported from Keychain Access as `.p12`, then `base64 -i cert.p12 \| pbcopy` |
| `MACOS_DEVELOPER_ID_P12_PASSWORD` | The password you set when exporting the `.p12` |
| `APPLE_TEAM_ID` | Your 10-character team ID (developer.apple.com > Membership). The workflow uses it to pick the identity from the keychain |
| `ASC_API_KEY_P8_BASE64` | An App Store Connect API key (App Store Connect > Users and Access > Integrations > Team Keys, role Developer), the downloaded `AuthKey_<id>.p8`, then `base64 -i AuthKey_<id>.p8 \| pbcopy` |
| `ASC_API_KEY_ID` | That key's Key ID |
| `ASC_API_ISSUER_ID` | The Issuer ID shown above the key list (UUID) |

If any secret is missing, a tag push builds the ad-hoc (unsigned) DMG and attaches it to the draft release, and the run shows a notice.

## Rotating secrets

- **Certificate.** Developer ID certificates last five years. Create a new one before the old one expires, export the new `.p12`, and replace both `MACOS_DEVELOPER_ID_P12_*` secrets. Builds already notarized stay valid after expiry because they carry a secure timestamp. Revoke the old certificate only if its key leaked: revocation can break existing downloads.
- **API key.** Create a new key, replace the three `ASC_API_*` secrets, run a release candidate tag, then revoke the old key in App Store Connect. Revoke at once if a key leaks; it cannot be downloaded again, so keep no copies outside the secret store.
- Never print these values in a workflow step. Delete local `.p12` and `.p8` copies after uploading them.

## Reading a notarization log

Each run uploads `notary-submit.json` and `notary-log.json` as part of the workflow artifact. When notarization is rejected the log is also printed in the step output. In the log:

- `status` is `Accepted` or `Invalid`.
- `issues` lists each problem with `path` (the file inside the DMG), `message` and `docUrl`. Common causes: a binary signed without `--options runtime` (hardened runtime), a signature without a secure timestamp, or a nested binary signed ad-hoc or with another identity.
- An accepted submission can still list warnings in `issues`; fix them before they turn into errors.

To fetch a log by hand: `xcrun notarytool log <submission-id> --key AuthKey.p8 --key-id <id> --issuer <issuer> log.json`. `xcrun notarytool history` with the same key lists past submissions.

## Local dry run

Only `aarch64-apple-darwin` installed? Allow the missing target explicitly (never in CI):

```bash
FURROWLY_ALLOW_MISSING_TARGETS=1 scripts/macos/build-core-universal.sh
scripts/macos/sign-notarize.sh app
scripts/macos/make-dmg.sh target/macos/export/Furrowly.app target/macos/Furrowly-dev-macos-universal.dmg
```

Without `FURROWLY_SIGN_IDENTITY` everything is signed ad-hoc and `codesign --verify --strict` still runs.
