//! Finding an installed Chromium-family browser. Only the filesystem is
//! inspected; no process is ever launched here.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BrowserKind {
    Chrome,
    Chromium,
    Edge,
    Brave,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundBrowser {
    pub kind: BrowserKind,
    pub path: PathBuf,
}

pub const NOT_FOUND_MESSAGE: &str = "No Chromium-family browser found (looked for Chrome, Edge, Chromium, Brave). Install one or set browser.executable in furrowly.toml. Everything else works without it.";

/// Finds a browser: an existing override (kind `Custom`) wins, else the first
/// installed candidate in platform order.
pub fn discover(override_path: Option<&Path>) -> Option<FoundBrowser> {
    if let Some(path) = override_path {
        if path.is_file() {
            return Some(FoundBrowser {
                kind: BrowserKind::Custom,
                path: path.to_path_buf(),
            });
        }
        return None;
    }
    discover_in(&platform_candidates())
}

/// The first candidate whose path is an existing file.
pub fn discover_in(candidates: &[(BrowserKind, PathBuf)]) -> Option<FoundBrowser> {
    candidates
        .iter()
        .find(|(_, path)| path.is_file())
        .map(|(kind, path)| FoundBrowser {
            kind: *kind,
            path: path.clone(),
        })
}

#[cfg(target_os = "macos")]
fn platform_candidates() -> Vec<(BrowserKind, PathBuf)> {
    const APPS: [(BrowserKind, &str); 4] = [
        (BrowserKind::Chrome, "Google Chrome"),
        (BrowserKind::Chromium, "Chromium"),
        (BrowserKind::Edge, "Microsoft Edge"),
        (BrowserKind::Brave, "Brave Browser"),
    ];
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    let mut candidates = Vec::with_capacity(APPS.len() * roots.len());
    for (kind, app) in APPS {
        for root in &roots {
            candidates.push((kind, root.join(format!("{app}.app/Contents/MacOS/{app}"))));
        }
    }
    candidates
}

#[cfg(target_os = "linux")]
fn platform_candidates() -> Vec<(BrowserKind, PathBuf)> {
    const NAMES: [(BrowserKind, &str); 7] = [
        (BrowserKind::Chrome, "google-chrome-stable"),
        (BrowserKind::Chrome, "google-chrome"),
        (BrowserKind::Chromium, "chromium"),
        (BrowserKind::Chromium, "chromium-browser"),
        (BrowserKind::Edge, "microsoft-edge-stable"),
        (BrowserKind::Edge, "microsoft-edge"),
        (BrowserKind::Brave, "brave-browser"),
    ];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let mut candidates = Vec::with_capacity(NAMES.len() * dirs.len());
    for (kind, name) in NAMES {
        for dir in &dirs {
            candidates.push((kind, dir.join(name)));
        }
    }
    candidates
}

#[cfg(target_os = "windows")]
fn platform_candidates() -> Vec<(BrowserKind, PathBuf)> {
    const INSTALLS: [(BrowserKind, &str); 4] = [
        (BrowserKind::Chrome, r"Google\Chrome\Application\chrome.exe"),
        (BrowserKind::Chromium, r"Chromium\Application\chrome.exe"),
        (BrowserKind::Edge, r"Microsoft\Edge\Application\msedge.exe"),
        (
            BrowserKind::Brave,
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ),
    ];
    const ROOTS: [&str; 3] = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
    let mut candidates = Vec::new();
    for (kind, rest) in INSTALLS {
        for var in ROOTS {
            if let Some(root) = std::env::var_os(var) {
                candidates.push((kind, PathBuf::from(root).join(rest)));
            }
        }
    }
    candidates
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_candidates() -> Vec<(BrowserKind, PathBuf)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    fn write_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"").expect("write candidate file");
        path
    }

    #[test]
    fn picks_first_existing_candidate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("chrome");
        let edge = write_file(dir.path(), "msedge");
        let brave = write_file(dir.path(), "brave");
        let candidates = [
            (BrowserKind::Chrome, missing),
            (BrowserKind::Edge, edge.clone()),
            (BrowserKind::Brave, brave),
        ];

        let found = discover_in(&candidates).expect("Edge exists");

        assert_eq!(found.kind, BrowserKind::Edge);
        assert_eq!(found.path, edge);
    }

    #[test]
    fn override_wins_and_must_exist() {
        let dir = tempfile::tempdir().expect("temp dir");

        let missing = dir.path().join("not-installed");
        assert_eq!(discover(Some(&missing)), None);

        let custom = write_file(dir.path(), "my-chrome");
        let found = discover(Some(&custom)).expect("override exists");
        assert_eq!(found.kind, BrowserKind::Custom);
        assert_eq!(found.path, custom);
    }

    #[test]
    fn none_when_nothing_exists() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(discover_in(&[]).is_none());

        let candidates = [
            (BrowserKind::Chrome, dir.path().join("chrome")),
            (BrowserKind::Brave, dir.path().join("brave")),
        ];
        assert!(discover_in(&candidates).is_none());
    }

    #[test]
    fn message_text_is_exact() {
        assert_eq!(
            NOT_FOUND_MESSAGE,
            "No Chromium-family browser found (looked for Chrome, Edge, Chromium, Brave). Install one or set browser.executable in furrowly.toml. Everything else works without it."
        );
        assert_eq!(NOT_FOUND_MESSAGE.len(), 166);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn platform_candidates_are_ordered_chrome_to_brave() {
        let kinds: Vec<BrowserKind> = platform_candidates()
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();

        assert_eq!(kinds.first(), Some(&BrowserKind::Chrome));
        assert_eq!(kinds.last(), Some(&BrowserKind::Brave));
        assert!(kinds.windows(2).all(|pair| pair[0] <= pair[1]));
    }
}
