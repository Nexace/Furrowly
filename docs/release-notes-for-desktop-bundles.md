# Desktop bundle contents

`apps/desktop` is on `main`. The v1.2.1 release builds the Windows and Linux desktop app from `apps/desktop/src-tauri/tauri.conf.json` and publishes the files below. Licence files and the ONNX Runtime notices were checked in the v1.2.1 DMG, MSI, NSIS setup.exe, zip, deb, AppImage and Linux tarball.

## 1. Licence files in every desktop bundle

Every artifact carries `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE` and `THIRD_PARTY_LICENSES.md`.

`apps/desktop/src-tauri/tauri.conf.json` maps those files, plus the ONNX Runtime texts, into `bundle.resources`:

```json
{
  "bundle": {
    "resources": {
      "../../../LICENSE-MIT": "licenses/LICENSE-MIT",
      "../../../LICENSE-APACHE": "licenses/LICENSE-APACHE",
      "../../../NOTICE": "licenses/NOTICE",
      "../../../THIRD_PARTY_LICENSES.md": "licenses/THIRD_PARTY_LICENSES.md",
      "../../../third_party/onnxruntime-1.31.0/LICENSE": "licenses/ONNXRUNTIME-LICENSE",
      "../../../third_party/onnxruntime-1.31.0/ThirdPartyNotices.txt": "licenses/ONNXRUNTIME-THIRD-PARTY-NOTICES.txt"
    }
  }
}
```

Where they land:

- macOS DMG: beside `Furrowly.app`
- Windows zip: in the `furrowly` folder
- Windows MSI and NSIS: a `licenses` folder in the install directory
- Linux tarball: `usr/share/licenses/furrowly/`
- deb and AppImage: `/usr/lib/Furrowly/licenses/`

`release-desktop.yml` fails the Linux job if the `.deb` has no `/licenses/<file>` entry for each of the four project licence files and the two ONNX Runtime files.

## 2. furrowly-rerank and the ONNX Runtime licence

The bundles ship `furrowly-rerank` as `externalBin` in `tauri.conf.json`. `NOTICE` says the ONNX Runtime licence and `ThirdPartyNotices.txt` must accompany any release that ships the worker. Those texts are vendored in `third_party/onnxruntime-1.31.0/` and ship as `ONNXRUNTIME-LICENSE` and `ONNXRUNTIME-THIRD-PARTY-NOTICES.txt`.

## 3. Names the workflows rely on

`release-desktop.yml`, `release-macos.yml` and `verify-*.yml` expect these artifact names, so the Tauri `productName` and bundle targets must keep producing them:

| Artifact | Name |
| --- | --- |
| Windows MSI | `Furrowly-<version>-windows-x64.msi` |
| Windows NSIS | `Furrowly-<version>-windows-x64-setup.exe` |
| Windows zip | `Furrowly-<version>-windows-x64.zip` (built in the workflow, with licences) |
| AppImage | `Furrowly-<version>-linux-x86_64.AppImage` |
| deb | `furrowly_<version>_amd64.deb` |
| Linux tarball | `furrowly-<version>-linux-x86_64.tar.gz` (built in the workflow, licences under `usr/share/licenses/furrowly/`) |
| macOS DMG | `Furrowly-<version>-macos-universal.dmg` (licences beside the app) |
| Checksums | `SHA256SUMS` (all of the above), plus one `.sha256` per artifact |
