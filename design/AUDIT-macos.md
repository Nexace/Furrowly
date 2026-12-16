# macOS audit — Furrowly app + FurrowlyKit (branch ui-nebula)

Method: code read + graphify queries + python3 contrast computation; no image viewing.
Verification (2026-12-11): `xcodegen generate` OK; `xcodebuild` **BUILD SUCCEEDED**, 0 warnings;
`swift test` **176 tests, 0 failures** (4 skipped by suite); demo launches
`search|index|dashboard|monitors|datasets|settings|reader|quick|setup` × light|dark at 860×600:
18/18 alive after 3 s, 0 stderr lines; 640×600 requests also alive (window clamps to its 860 min).

Note: `accentText` token, updated `dangerText`, and most contrast comments were already present
as uncommitted worktree changes at audit start; fixes below build on them.

## Findings

| Issue | File | Fixed |
|---|---|---|
| Result Read/vote buttons hover-only (keyboard/VoiceOver unreachable) | Views/ResultCard.swift | Yes — always present, `nebulaFocusRing()` |
| Hero title (54pt) overlaps 340×102 contour at narrow width | Views/SearchView.swift | Yes — contour 180×54, offset above title row |
| Light hero text contrast over backdrop (veil 0.12 ≈ 3.43:1) | Theme/Nebula.swift | Yes — light hero veil 0.40 (4.66:1 sampled) |
| Scope selected outline `accent` 2.54:1 on dark tint (<3:1) | Views/SearchView.swift | Yes — `accentText` (4.88:1) |
| History/recent chips overflow row (no limit) | Views/SearchView.swift | Yes — horizontal scroll, `lineLimit(1)` |
| Search pill radius 28, button 22, scope 9; orange glow shadow | Views/SearchView.swift | Yes — 24 / 16 concentric / 12; glow removed |
| Result icon tile + Local/Web badge orange decoration | Views/ResultCard.swift | Yes — `tint` + `mutedStrong`/`text` |
| Result titles unbounded; badge radius 7 | Views/ResultCard.swift | Yes — `lineLimit(2)`; radius 12 |
| Status dot/bar orange; fixed 26pt status row clips text; radii 7 | Views/SearchStateCard.swift | Yes — `green` dot, `minHeight` wrap, radius 12 |
| Dashboard budget pill can read >100% | Views/DashboardView.swift | Yes — fraction clamped 0…1 |
| Dashboard legend truncates at narrow width | Views/DashboardView.swift | Yes — 2-column `LazyVGrid` |
| Dashboard "Checking" forever after failed first load; healthy pill on stale data | Views/DashboardView.swift, FurrowlyKit/DashboardViewModel.swift | Yes — `isResourcesStale` + "Unavailable"/"Out of date" states (plan in audit) |
| Dashboard/Index status+queue failures swallowed (`try?`) | FurrowlyKit/DashboardViewModel.swift | Yes — `isStatusStale`/`isQueueStale`, 2-failure threshold, notice copy |
| Storage bar + memory legend orange data ink | Views/DashboardView.swift | Yes — `green` |
| Setup card overflows window; brand 34pt in 184pt clips | Views/SetupFlowView.swift | Yes — `ScrollView`, 32pt + `minimumScaleFactor`, padding 24 |
| Setup furrow wave orange decorative; "Local only" accent border | Views/SetupFlowView.swift | Yes — `green`; `Nebula.line` |
| Setup `finish()` runs when model install failed (error lost) | Views/SetupFlowView.swift | Yes — stays open, `modelError` shown |
| Setup duplicate buttons both `go(2)` | Views/SetupFlowView.swift | Yes — duplicate removed |
| Setup MB (÷1_000_000) vs Settings MiB disagree (136 vs 130 MB) | Views/SetupFlowView.swift | Yes — MiB divisor |
| Setup dead "Only Brave…" branch (unreachable) | Views/SetupFlowView.swift | Yes — deleted |
| Reader error + nil page = blank body; `offline` param never shown | Views/ReaderView.swift | Yes — error state w/ retry, offline notice |
| Reader sample `try!`/`URL!` shipped in release via previews | Views/ReaderView.swift, Views/BlockView.swift | Yes — `#if DEBUG` gated |
| Index "Nothing is indexed yet" also shown on error | Views/IndexView.swift | Yes — hidden when error/`message` present |
| Index sizes: 2 GiB budget printed "2147 MB" | Views/IndexView.swift | Yes — `ByteCountFormatter` like Dashboard |
| Monitors history "No changes yet" while loading | Views/MonitorsView.swift | Yes — skeleton while `isLoading` |
| Monitors success toast shows stale earlier error | Views/MonitorsView.swift, FurrowlyKit/MonitorsViewModel.swift | Yes — VM clears `errorMessage` at mutation entry |
| Settings no loading indicator; pill padding drift 32/25 | Views/SettingsScreen.swift | Yes — spinner (`loaded` flag); padding 24 |
| SecureField unlabeled | Views/SettingsScreen.swift, Views/SetupFlowView.swift | Yes — `NebulaKeyField(label:)` + a11y label |
| Settings save failure wipes typed keys/edits | FurrowlyKit/SettingsViewModel.swift | Yes — edits preserved on failed save |
| Settings save-before-load silently returns | FurrowlyKit/SettingsViewModel.swift | Yes — user-visible error |
| Datasets stale-load race (old poll flips new job) | FurrowlyKit/DatasetsViewModel.swift | Yes — generation token |
| Search concurrent votes: older failure overwrites newer optimistic value | FurrowlyKit/SearchViewModel.swift | Yes — restore only if still current |
| Search error not cleared at submit | FurrowlyKit/SearchViewModel.swift | Yes — cleared on submit |
| Index stale `message` persists across loads | FurrowlyKit/IndexViewModel.swift | Yes — cleared in `load()` |
| Unknown provider kind fails whole `settings.get` decode | FurrowlyKit/DTOs.swift | Yes — unknown fallback like other enums |
| Unused `interval:` param | FurrowlyKit/MonitorsViewModel.swift | Yes — removed (no callers affected) |
| Poll loops hold VM strong (`guard let self` outside loop) | FurrowlyKit/DatasetsViewModel.swift, DashboardViewModel.swift | Yes — per-iteration weak check |
| Dead `SettingsView.swift` (216 lines, replaced by SettingsScreen) | Views/SettingsView.swift | Yes — deleted |
| Dead `ComingSoon`, `toolbarStrip`, `ReaderPlaceholderView` | Views/MainWindow.swift, Views/Placeholders.swift | Yes — deleted (grep-verified) |
| Unused `Nebula.orange` token (alias of accent) | Theme/Nebula.swift | Yes — deleted |
| Unused preview/sample code in release | Views/ResultCard.swift, Views/SearchView.swift | Yes — `#if DEBUG`; `try!` removed |
| StartupProbe exits process in release | Views/SearchView.swift | Yes — call gated `#if DEBUG` |
| "Core not connected" shows while `.connecting` | Views/MainWindow.swift | Yes — connecting copy |
| Raw `.system(size:)` fonts outside tokens | MainWindow, Index, QuickSearch, Search, SearchStateCard, ResultCard, Dashboard | Yes — `Nebula.body/mono` (only token helpers remain raw) |
| Radii 6/7/9/22/28/1.5 outside {12,16,20,24} | Nebula, Search, ResultCard, SearchStateCard, BlockView, SetupFlow, MainWindow, QuickSearch | Yes — snapped (exemptions below) |
| Padding drift 14/15/20/25/26/32 | Views/* | Yes — normalised to 16/20/24 |
| Disabled primary/quiet buttons dimmed text below contrast | Theme/Nebula.swift | Yes — `line` fill + `mutedStrong` label (6.71:1 light / 5.86:1 dark) |
| Small `muted` text fails on dark tint (3.90:1) | Views/* (6 sites) + Nebula comment | Yes — `mutedStrong` |
| Small orange text uses `accent` (fails text contrast) | Views/* | Yes — `accentText` (5.48:1 light / 7.30:1 dark on card; 4.88:1 on tint) |
| Focus ring used `accent` | Theme/Nebula.swift | Yes — `accentText` |
| Plain fields show no focus indicator | Datasets, Index ×3, Monitors, Search, QuickSearch, NebulaKeyField | Yes — shared `nebulaFieldFocus` 2pt `accentText` ring |
| ⌘K chip no accessibility label | Views/MainWindow.swift | Yes — "Quick search" |
| "Add URL" toggle no expanded trait | Views/IndexView.swift | Yes — `.isSelected` while open |
| Reduce Motion bypassed (`withAnimation`, `.animation`, button press) | SearchView, QuickSearchView, Nebula | Yes — gated via env / `nebulaMotion` |
| Reduce Transparency bypassed (`.quaternary` notice) | Views/Placeholders.swift | Yes — Nebula glass surface |
| Increase Contrast: hairline/field borders unchanged | Views/SettingsScreen.swift (NebulaKeyField) | Partial — key-field border strengthens; see not-fixed |
| Launcher notice pushed layout under transparent titlebar | Views/Placeholders.swift, FurrowlyApp.swift | Yes — overlay + 36pt inset |
| QuickSearch no offline state | Views/QuickSearchView.swift, FurrowlyApp.swift | Yes — core-down line (`appModel.connection`); window gets model env |
| Mark double-clipped (asset pre-masked + code clip) | MainWindow, SetupFlowView, QuickSearchView | Yes — code clips removed; asset corners already transparent/rounded |
| Font PostScript names suspected wrong (`InstrumentSans-Regular_Bold`) | Theme/Nebula.swift | No change needed — probe: names resolve (variable font registered); exp-1 suspicion refuted |
| Duplicate ⌘K keycap (chip vs quick header) | MainWindow, QuickSearchView | Not an issue — header shows "Esc" keycap only; single ⌘K chip |
| Toast duplicate VoiceOver announcements | Nebula.swift, ConnectionBanner.swift | Not reproduced — different events, no shared trigger |
| Icon legibility 16/32px | Assets.xcassets/AppIcon.appiconset | Verified present: full size set 16→512@2x; visual legibility unchecked (no image viewing) |
| Backdrop crop at 860×600/1080×790/1440×900 | Theme/Nebula.swift (NebulaBackground) | Already correct — `scaledToFill` + frame + clipped, centre anchor; no change |
| Compiler warnings | build log | Yes — 0 warnings |

Keyboard shortcuts present (documented in code): ⌘K Quick search (toolbar chip,
`.help` + a11y label), ⌥⌘Space Quick search (sidebar + menu), ⌘L Search menu,
⇧⌘I Index, ⇧⌘D Dashboard, ↵/Space/⌘↵ open result, Esc closes Quick search,
Reader ⇧⌘C copy / ⌘E export.

## Not fixed / exemptions

- **CoreClient cancellation** (FurrowlyKit/CoreClient.swift): cancelled calls still wait
  for response/timeout and hold a slot; needs broader slot bookkeeping. Documented with
  `shortcut:` comment at the site. Reader VM already uses a cancellation handler.
- **Code/grid horizontal ScrollViews not focusable** (BlockView, DatasetsView): noted only;
  low benefit vs SwiftUI scroll-focus complexity.
- **Window minimum 860×600 kept** (MainWindow + FurrowlyApp scene frame): 640-wide requests
  clamp to 860; internal 640 screen minimums fit inside. Large-Dynamic-Type visual check
  not possible without image viewing — mitigated in code (wrap/scroll/minHeight).
- **Increase Contrast** fully: only NebulaKeyField + existing GlassSurface border strengthen;
  plain `Nebula.line` hairlines elsewhere unchanged (dynamic colour can't read contrast env cheaply).
- **Exempt by design**: 2pt focus-ring width + radius+4 (a11y), concentric search-button
  radius 16 (24−6), hairline/quote-bar widths, GlassSurface scrim opacities, snippet code-box
  `bg.opacity(0.6)`, orange kept for loading/progress bars and selected/active states.
- **Setup unavailable-provider chips** lost 0.4 dim (contrast) and now look enabled;
  they remain `.disabled` with `.help`.
- **Index empty/error edge**: `IndexViewModel.message` is also set on success, so the empty
  copy stays hidden whenever any message exists.
- **Settings loading** uses a view-local `loaded` flag because the VM exposes no
  `isLoading`/`hasLoaded`.
