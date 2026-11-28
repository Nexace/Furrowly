//! crates.io sparse index: crate file URLs and latest published version.

use semver::Version;
use serde::Deserialize;
use url::Url;

/// URL of a crate's file in the sparse index. `name` must already be a valid
/// crate name (ASCII, non-empty) as accepted by `super::validate_package_name`.
pub fn sparse_index_url(base: &Url, name: &str) -> Url {
    let name = name.to_ascii_lowercase();
    // `get` keeps a non-ASCII or empty name (caller skipped validation) from panicking.
    let part = |r: std::ops::Range<usize>| name.get(r).unwrap_or("_");
    let path = match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", part(0..1)),
        _ => format!("{}/{}/{name}", part(0..2), part(2..4)),
    };
    base.join(&path).expect("sparse index path is relative")
}

/// Highest non-yanked stable version in a sparse index file body, one JSON
/// object per line. Malformed lines are skipped; prereleases never count.
pub fn latest_from_index(body: &str) -> Option<Version> {
    #[derive(Deserialize)]
    struct Line {
        vers: String,
        #[serde(default)]
        yanked: bool,
    }

    body.lines()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .filter(|line| !line.yanked)
        .filter_map(|line| Version::parse(&line.vers).ok())
        .filter(|version| version.pre.is_empty())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn path_rules() {
        let b = Url::parse("https://index.crates.io/").unwrap();
        assert_eq!(
            sparse_index_url(&b, "a").as_str(),
            "https://index.crates.io/1/a"
        );
        assert_eq!(
            sparse_index_url(&b, "ab").as_str(),
            "https://index.crates.io/2/ab"
        );
        assert_eq!(
            sparse_index_url(&b, "abc").as_str(),
            "https://index.crates.io/3/a/abc"
        );
        assert_eq!(
            sparse_index_url(&b, "Serde_JSON").as_str(),
            "https://index.crates.io/se/rd/serde_json"
        );
    }

    #[test]
    fn picks_highest_non_yanked_stable() {
        let body = concat!(
            r#"{"name":"x","vers":"1.0.0","yanked":false}"#,
            "\n",
            r#"{"name":"x","vers":"1.2.0","yanked":true}"#,
            "\n",
            r#"{"name":"x","vers":"1.1.0","yanked":false}"#,
            "\n",
            r#"{"name":"x","vers":"2.0.0-beta.1","yanked":false}"#,
        );
        assert_eq!(latest_from_index(body), Some(Version::new(1, 1, 0)));
    }

    #[test]
    fn ignores_malformed_lines() {
        let body = concat!(
            r#"{"vers":"1.0.0","yanked":false}"#,
            "\n",
            "not json\n",
            r#"{"vers":"9.0.0","yanked":false}"#,
        );
        assert_eq!(latest_from_index(body), Some(Version::new(9, 0, 0)));
    }

    #[test]
    fn all_yanked_or_empty_is_none() {
        assert_eq!(latest_from_index(""), None);
        assert_eq!(latest_from_index(r#"{"vers":"1.0.0","yanked":true}"#), None);
    }

    #[test]
    fn unvalidated_names_do_not_panic() {
        let b = Url::parse("https://index.crates.io/").unwrap();
        for n in ["", "éé", "aéb", "ééééé"] {
            let _ = sparse_index_url(&b, n);
        }
    }
}
