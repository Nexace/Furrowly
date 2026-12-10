# Desktop bundle changes still to make in `apps/desktop/src-tauri`

`apps/desktop` is not on the `p8/release` branch, so Task 17 could not edit `tauri.conf.json`. Apply the following there when the branch is merged. Nothing here has been built or run.

## 1. Licence files in every Tauri bundle (MSI, NSIS, deb, AppImage)

Every artifact must carry `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE` and `THIRD_PARTY_LICENSES.md`. Add them to `bundle.resources` in `apps/desktop/src-tauri/tauri.conf.json` (the map form, Tauri 2; keys are paths relative to `tauri.conf.json`, so the repository root is `../../../`):

```json
{
  "bundle": {
    "resources": {
      "../../../LICENSE-MIT": "licenses/LICENSE-MIT",
      "../../../LICENSE-APACHE": "licenses/LICENSE-APACHE",
      "../../../NOTICE": "licenses/NOTICE",
      "../../../THIRD_PARTY_LICENSES.md": "licenses/THIRD_PARTY_LICENSES.md"
    }
  }
}
```

If `bundle.resources` already lists other files, merge the four entries into the same map (an array and a map cannot be mixed).

Where they land: the Windows install folder (`licenses\` beside the app), the deb under the app's resource directory (`/usr/lib/<productName>/licenses/`), and the same relative path inside the AppImage. `release-desktop.yml` already fails the Linux job if the `.deb` has no `/licenses/<file>` entry for each of the four files, and `verify-linux-packages.yml` checks `dpkg -L furrowly` after install. Nothing checks the MSI or NSIS installers yet: after the first build, list the MSI (`msiexec /a furrowly.msi /qn TARGETDIR=...`) or install it once on a clean Windows machine and look for `licenses\`.

## 2. furrowly-rerank and the ONNX Runtime licence

The bundles ship `furrowly-rerank` as `externalBin` (already staged by `release-desktop.yml`; the `externalBin` entries are still to be written in `tauri.conf.json`). `NOTICE` says the ONNX Runtime licence and `ThirdPartyNotices.txt` must accompany any release that ships the worker, but their texts are not in this repository: the `ort` build downloads ONNX Runtime and the texts come from the upstream project (https://github.com/microsoft/onnxruntime). Before the first release, add both files (copied from the ONNX Runtime version `ort` pins, not retyped) under `licenses/onnxruntime/` in every artifact that ships the worker, using one more `resources` entry per file in the same form as above. This is an open item; Task 17 did not invent the texts.

## 3. Names the workflows rely on

`release-desktop.yml` and `verify-*.yml` expect these artifact names, so the Tauri `productName` and bundle targets must keep producing them:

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
