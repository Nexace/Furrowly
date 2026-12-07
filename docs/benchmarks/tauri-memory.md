# Tauri memory measurement (Task 24)

Method: `.github/workflows/measure-ui.yml` runs the bare Tauri spike (`furrowly-tauri-spike/`, fake results) on GitHub-hosted runners, types one query, waits, and sums memory over the app and its web-view child processes. Median of 3 runs. Linux sums PSS from `/proc/<pid>/smaps_rollup`; Windows sums Private Working Set. Run 47764399002 (2026-12-07).

Gate: UI budget 70 MB (100 MB total minus 30 MB idle core). PASS <= 70, SOFT 70-100, HARD FAIL > 100.

| Platform | Window open after a search | App | Web content | GPU | Network | Other | Gate |
| --- | --- | --- | --- | --- | --- | --- | --- |
| macOS spike (baseline, earlier measurement) | 80 | 38 | 20 | 16 | 6 | - | SOFT |
| Windows (runner, WebView2) | 60.1 | 3.3 | 14.0 | 7.4 | 5.7 | 29.7 | PASS |
| Linux (ubuntu-22.04 runner, WebKitGTK) | 58.6 | 58.6 | 0.0 | 0.0 | 0.0 | 0.0 | PASS (see caveat) |

## Caveats

- These are CI virtual machines under a virtual display, not real laptops. A real machine with a GPU and a real desktop can differ. Treat a pass as a first indicator, and re-measure on hardware before shipping.
- Linux reports 0.0 MB web content, which is implausible for WebKitGTK. The script most likely did not attribute the WebKitWebProcess children to the app, so 58.6 MB probably undercounts. Fix the grouping and re-run before trusting the Linux number.
- Windows "Other" (29.7 MB) is WebView2 helper processes that the script does not classify.
- The "window destroyed" row is skipped: the spike has no close-window command. Task 25 destroys the web view on close.
- The spike shows fake results in a bare window. The real UI will use more memory.

## Decision

Windows: PASS, proceed. Linux: PASS provisionally, pending the process-grouping fix. The Tauri app (Tasks 25-29) is deferred until after Phase 5 by the user's decision.
