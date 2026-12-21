//! Browser profile discovery: pure path logic, no process spawning or registry access.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Browser {
    Chrome,
    Chromium,
    Edge,
    Brave,
    Vivaldi,
    Opera,
    Arc,
    Firefox,
    Safari,
}

impl std::str::FromStr for Browser {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "chrome" => Browser::Chrome,
            "chromium" => Browser::Chromium,
            "edge" => Browser::Edge,
            "brave" => Browser::Brave,
            "vivaldi" => Browser::Vivaldi,
            "opera" => Browser::Opera,
            "arc" => Browser::Arc,
            "firefox" => Browser::Firefox,
            "safari" => Browser::Safari,
            other => return Err(format!("unknown browser: {other}")),
        })
    }
}

#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Windows,
    Linux,
}

pub fn current_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::MacOs
    } else if cfg!(target_os = "windows") {
        Os::Windows
    } else {
        Os::Linux
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub browser: Browser,
    pub name: String,
    pub dir: PathBuf,
}

pub fn candidate_roots(
    browser: Browser,
    os: Os,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    match os {
        Os::MacOs => mac_roots(browser, home),
        Os::Windows => windows_roots(browser, home, env),
        Os::Linux => linux_roots(browser, home, env),
    }
}

fn mac_roots(browser: Browser, home: &Path) -> Vec<PathBuf> {
    let support = home.join("Library").join("Application Support");
    match browser {
        Browser::Chrome => vec![support.join("Google").join("Chrome")],
        Browser::Chromium => vec![support.join("Chromium")],
        Browser::Edge => vec![support.join("Microsoft Edge")],
        Browser::Brave => vec![support.join("BraveSoftware").join("Brave-Browser")],
        Browser::Vivaldi => vec![support.join("Vivaldi")],
        Browser::Opera => vec![support.join("com.operasoftware.Opera")],
        Browser::Arc => vec![support.join("Arc").join("User Data")],
        Browser::Firefox => vec![support.join("Firefox")],
        Browser::Safari => vec![home.join("Library").join("Safari")],
    }
}

fn windows_roots(
    browser: Browser,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let local = appdata_dir(env, "LOCALAPPDATA", home, "Local");
    let roaming = || appdata_dir(env, "APPDATA", home, "Roaming");
    match browser {
        Browser::Chrome => vec![local.join("Google").join("Chrome").join("User Data")],
        Browser::Chromium => vec![local.join("Chromium").join("User Data")],
        Browser::Edge => vec![local.join("Microsoft").join("Edge").join("User Data")],
        Browser::Brave => vec![
            local
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("User Data"),
        ],
        Browser::Vivaldi => vec![local.join("Vivaldi").join("User Data")],
        Browser::Opera => vec![roaming().join("Opera Software").join("Opera Stable")],
        Browser::Firefox => vec![roaming().join("Mozilla").join("Firefox")],
        Browser::Arc | Browser::Safari => Vec::new(),
    }
}

/// `%LOCALAPPDATA%` / `%APPDATA%`, falling back to the standard home location.
fn appdata_dir(
    env: &dyn Fn(&str) -> Option<String>,
    key: &str,
    home: &Path,
    leaf: &str,
) -> PathBuf {
    env(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join(leaf))
}

fn linux_roots(
    browser: Browser,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    // The XDG spec says relative XDG_CONFIG_HOME values are invalid.
    let config = env("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    match browser {
        Browser::Chrome => vec![
            config.join("google-chrome"),
            home.join(".var/app/com.google.Chrome/config/google-chrome"),
        ],
        Browser::Chromium => vec![
            config.join("chromium"),
            home.join("snap/chromium/common/chromium"),
        ],
        Browser::Edge => vec![config.join("microsoft-edge")],
        Browser::Brave => vec![config.join("BraveSoftware").join("Brave-Browser")],
        Browser::Vivaldi => vec![config.join("vivaldi")],
        Browser::Opera => vec![config.join("opera")],
        Browser::Firefox => vec![
            home.join(".mozilla/firefox"),
            home.join("snap/firefox/common/.mozilla/firefox"),
            home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
        ],
        Browser::Arc | Browser::Safari => Vec::new(),
    }
}

/// Firefox `profiles.ini`: `[Profile*]` sections with `Name`, `Path`, `IsRelative`.
pub fn parse_profiles_ini(ini: &str, root: &Path) -> Vec<(String, PathBuf)> {
    ini.split('[')
        .filter_map(|block| {
            let (section, body) = block.split_once(']')?;
            if !section.trim().starts_with("Profile") {
                return None;
            }
            let (mut name, mut path, mut relative) = (None, None, false);
            for line in body.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key.trim() {
                    "Name" => name = Some(value.trim().to_owned()),
                    "Path" => path = Some(value.trim().to_owned()),
                    "IsRelative" => relative = value.trim() == "1",
                    _ => {}
                }
            }
            let path = path.filter(|p| !p.is_empty())?;
            let dir = if relative {
                root.join(path)
            } else {
                PathBuf::from(path)
            };
            Some((name.unwrap_or_else(|| section.trim().to_owned()), dir))
        })
        .collect()
}

pub fn discover_profiles(
    os: Os,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Profile> {
    let mut profiles = Vec::new();
    for browser in [
        Browser::Chrome,
        Browser::Chromium,
        Browser::Edge,
        Browser::Brave,
        Browser::Vivaldi,
        Browser::Opera,
        Browser::Arc,
        Browser::Firefox,
        Browser::Safari,
    ] {
        for root in candidate_roots(browser, os, home, env) {
            match browser {
                Browser::Firefox => {
                    // An unreadable profiles.ini means no discoverable profiles.
                    let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) else {
                        continue;
                    };
                    for (name, dir) in parse_profiles_ini(&ini, &root) {
                        if dir.is_dir() {
                            profiles.push(Profile { browser, name, dir });
                        }
                    }
                }
                Browser::Safari => {
                    if root.is_dir() {
                        profiles.push(Profile {
                            browser,
                            name: "Safari".to_owned(),
                            dir: root,
                        });
                    }
                }
                Browser::Opera => {
                    // Opera keeps one profile directly in the root.
                    if has_profile_data(&root) {
                        profiles.push(Profile {
                            browser,
                            name: "Opera".to_owned(),
                            dir: root,
                        });
                    }
                }
                _ => {
                    for name in chromium_profile_dirs(&root) {
                        let dir = root.join(&name);
                        profiles.push(Profile { browser, name, dir });
                    }
                }
            }
        }
    }
    profiles
}

/// `Default` and `Profile N` dirs under a Chromium root that hold bookmarks or history.
fn chromium_profile_dirs(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| is_profile_dir(name) && has_profile_data(&root.join(name)))
        .collect();
    names.sort();
    names
}

fn is_profile_dir(name: &str) -> bool {
    name == "Default"
        || name
            .strip_prefix("Profile ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn has_profile_data(dir: &Path) -> bool {
    dir.join("Bookmarks").exists() || dir.join("History").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env getter over an owned list of pairs.
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn browser_from_str() {
        let all = [
            ("chrome", Browser::Chrome),
            ("chromium", Browser::Chromium),
            ("edge", Browser::Edge),
            ("brave", Browser::Brave),
            ("vivaldi", Browser::Vivaldi),
            ("opera", Browser::Opera),
            ("arc", Browser::Arc),
            ("firefox", Browser::Firefox),
            ("safari", Browser::Safari),
        ];
        for (name, browser) in all {
            assert_eq!(name.parse::<Browser>(), Ok(browser));
        }
        assert_eq!("Chrome".parse::<Browser>(), Ok(Browser::Chrome));
        assert!("netscape".parse::<Browser>().is_err());
    }

    #[test]
    fn roots_per_os() {
        let home = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let e = env(&[("LOCALAPPDATA", local.path().to_str().unwrap())]);

        let mac_support = home.path().join("Library").join("Application Support");
        assert_eq!(
            candidate_roots(Browser::Chrome, Os::MacOs, home.path(), &e),
            vec![mac_support.join("Google").join("Chrome")]
        );
        assert_eq!(
            candidate_roots(Browser::Chrome, Os::Windows, home.path(), &e),
            vec![local.path().join("Google").join("Chrome").join("User Data")]
        );
        assert_eq!(
            candidate_roots(Browser::Chrome, Os::Linux, home.path(), &e),
            vec![
                home.path().join(".config").join("google-chrome"),
                home.path()
                    .join(".var/app/com.google.Chrome/config/google-chrome"),
            ]
        );
    }

    #[test]
    fn xdg_config_home_respected() {
        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        let e = env(&[("XDG_CONFIG_HOME", xdg.path().to_str().unwrap())]);
        assert_eq!(
            candidate_roots(Browser::Vivaldi, Os::Linux, home.path(), &e),
            vec![xdg.path().join("vivaldi")]
        );

        // XDG spec: a relative XDG_CONFIG_HOME is invalid and ignored.
        let relative = env(&[("XDG_CONFIG_HOME", "relative/dir")]);
        assert_eq!(
            candidate_roots(Browser::Vivaldi, Os::Linux, home.path(), &relative),
            vec![home.path().join(".config").join("vivaldi")]
        );
    }

    #[test]
    fn roots_match_the_table() {
        let home = tempfile::tempdir().unwrap();
        let roaming = tempfile::tempdir().unwrap();
        let e = env(&[("APPDATA", roaming.path().to_str().unwrap())]);

        assert_eq!(
            candidate_roots(Browser::Opera, Os::Windows, home.path(), &e),
            vec![roaming.path().join("Opera Software").join("Opera Stable")]
        );
        assert_eq!(
            candidate_roots(Browser::Firefox, Os::Linux, home.path(), &e),
            vec![
                home.path().join(".mozilla/firefox"),
                home.path().join("snap/firefox/common/.mozilla/firefox"),
                home.path()
                    .join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
            ]
        );
        assert_eq!(
            candidate_roots(Browser::Arc, Os::MacOs, home.path(), &e),
            vec![
                home.path()
                    .join("Library/Application Support/Arc/User Data")
            ]
        );
        assert!(candidate_roots(Browser::Arc, Os::Windows, home.path(), &e).is_empty());
        assert!(candidate_roots(Browser::Safari, Os::Linux, home.path(), &e).is_empty());
        assert!(candidate_roots(Browser::Safari, Os::Windows, home.path(), &e).is_empty());

        // APPDATA fallback when the variable is absent.
        assert_eq!(
            candidate_roots(Browser::Firefox, Os::Windows, home.path(), &no_env),
            vec![
                home.path()
                    .join("AppData")
                    .join("Roaming")
                    .join("Mozilla")
                    .join("Firefox")
            ]
        );
    }

    #[test]
    fn discovers_chromium_profiles() {
        let home = tempfile::tempdir().unwrap();
        let root = home
            .path()
            .join("Library/Application Support/Google/Chrome");
        std::fs::create_dir_all(root.join("Default")).unwrap();
        std::fs::create_dir_all(root.join("Profile 2")).unwrap();
        std::fs::create_dir_all(root.join("Profile 3")).unwrap();
        std::fs::create_dir_all(root.join("Profile abc")).unwrap();
        std::fs::write(root.join("Default/Bookmarks"), b"{}").unwrap();
        std::fs::write(root.join("Profile 2/History"), b"db").unwrap();
        std::fs::write(root.join("Profile abc/Bookmarks"), b"{}").unwrap();

        let chrome: Vec<Profile> = discover_profiles(Os::MacOs, home.path(), &no_env)
            .into_iter()
            .filter(|p| p.browser == Browser::Chrome)
            .collect();
        assert_eq!(chrome.len(), 2, "{chrome:?}");
        assert_eq!(chrome[0].name, "Default");
        assert_eq!(chrome[0].dir, root.join("Default"));
        assert_eq!(chrome[1].name, "Profile 2");
        assert_eq!(chrome[1].dir, root.join("Profile 2"));
    }

    #[test]
    fn firefox_profiles_ini_relative_and_absolute() {
        let home = tempfile::tempdir().unwrap();
        let outer = tempfile::tempdir().unwrap();
        let root = home.path().join("Library/Application Support/Firefox");
        std::fs::create_dir_all(root.join("Profiles/abc.default")).unwrap();
        std::fs::create_dir_all(root.join("Profiles/xyz.dev")).unwrap();

        let ini = format!(
            "[General]\nStartWithLastProfile=1\n\n\
             [Profile0]\nName=default\nIsRelative=1\nPath=Profiles/abc.default\n\n\
             [Profile1]\nName=dev\nIsRelative=0\nPath={}\n\n\
             [Install4F96D1932A9F858E]\nDefault=Profiles/abc.default\n",
            outer.path().display()
        );
        std::fs::write(root.join("profiles.ini"), &ini).unwrap();

        assert_eq!(
            parse_profiles_ini(&ini, &root),
            vec![
                ("default".to_owned(), root.join("Profiles/abc.default")),
                ("dev".to_owned(), outer.path().to_path_buf()),
            ]
        );

        let firefox: Vec<Profile> = discover_profiles(Os::MacOs, home.path(), &no_env)
            .into_iter()
            .filter(|p| p.browser == Browser::Firefox)
            .collect();
        assert_eq!(firefox.len(), 2, "{firefox:?}");
        assert_eq!(firefox[0].name, "default");
        assert_eq!(firefox[0].dir, root.join("Profiles/abc.default"));
        assert_eq!(firefox[1].name, "dev");
        assert_eq!(firefox[1].dir, outer.path());
    }

    #[test]
    fn safari_only_on_macos() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Library/Safari")).unwrap();

        let mac = discover_profiles(Os::MacOs, home.path(), &no_env);
        assert_eq!(mac.len(), 1, "{mac:?}");
        assert_eq!(mac[0].browser, Browser::Safari);
        assert_eq!(mac[0].dir, home.path().join("Library/Safari"));

        assert!(discover_profiles(Os::Linux, home.path(), &no_env).is_empty());
        assert!(discover_profiles(Os::Windows, home.path(), &no_env).is_empty());
    }

    #[test]
    fn missing_dirs_yield_nothing() {
        let home = tempfile::tempdir().unwrap();
        for os in [Os::MacOs, Os::Windows, Os::Linux] {
            assert!(
                discover_profiles(os, home.path(), &no_env).is_empty(),
                "{os:?}"
            );
        }
    }
}
