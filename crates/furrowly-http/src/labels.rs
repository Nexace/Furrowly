//! Shared UI copy for the browser pages: mode names, provenance labels, badges and relative
//! dates. Pure functions; the clock is passed in so tests can pin it.

use chrono::DateTime;
use furrowly_core::engine::Mode;
use furrowly_core::merge::Origin;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// The `mode` query value of a page; anything unknown is `hybrid`.
pub fn parse_mode(param: Option<&str>) -> Mode {
    match param {
        Some("live") => Mode::Live,
        Some("local") => Mode::Local,
        Some("offline") => Mode::Offline,
        _ => Mode::Hybrid,
    }
}

pub fn mode_param(mode: Mode) -> &'static str {
    match mode {
        Mode::Hybrid => "hybrid",
        Mode::Live => "live",
        Mode::Local => "local",
        Mode::Offline => "offline",
    }
}

/// Live search is called "Web" in the UI.
pub fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Hybrid => "Hybrid",
        Mode::Live => "Web",
        Mode::Local => "Local",
        Mode::Offline => "Offline",
    }
}

/// Mode order of the mode links.
pub const MODES: [Mode; 4] = [Mode::Hybrid, Mode::Live, Mode::Local, Mode::Offline];

/// A provider id as shown to the user; an id this build does not know is shown as it is.
pub fn provider_name(id: &str) -> &str {
    match id {
        "searxng" => "SearXNG",
        "brave" => "Brave",
        "tavily" => "Tavily",
        "marginalia" => "Marginalia",
        other => other,
    }
}

/// Age of `fetched_at` at `now` (both Unix seconds): "just now", "N min ago", "N h ago",
/// "N days ago", and from a week on the date as "12 Mar 2026". A time in the future reads as
/// "just now".
pub fn relative_date(fetched_at: i64, now: i64) -> String {
    let age = now.saturating_sub(fetched_at);
    if age < MINUTE {
        "just now".to_owned()
    } else if age < HOUR {
        format!("{} min ago", age / MINUTE)
    } else if age < DAY {
        format!("{} h ago", age / HOUR)
    } else if age < 7 * DAY {
        match age / DAY {
            1 => "1 day ago".to_owned(),
            days => format!("{days} days ago"),
        }
    } else {
        DateTime::from_timestamp(fetched_at, 0)
            .map(|t| t.format("%-d %b %Y").to_string())
            .unwrap_or_default()
    }
}

/// `Live · <Provider>`, `Cached · <date>` or `Cached · <date> · also on <Provider>`. A missing
/// date drops its separator too.
pub fn provenance(origin: &Origin, fetched_at: Option<i64>, now: i64) -> String {
    let date = fetched_at.map(|t| relative_date(t, now));
    let mut parts: Vec<String> = Vec::new();
    match origin {
        Origin::Live { provider } => {
            parts.push("Live".to_owned());
            parts.push(provider_name(provider).to_owned());
        }
        Origin::Local => {
            parts.push("Cached".to_owned());
            parts.extend(date);
        }
        Origin::Both { provider } => {
            parts.push("Cached".to_owned());
            parts.extend(date);
            parts.push(format!("also on {}", provider_name(provider)));
        }
    }
    parts.join(" · ")
}

/// Metadata shown next to [`badge`], without repeating `Live` or `Cached`.
pub fn provenance_detail(origin: &Origin, fetched_at: Option<i64>, now: i64) -> String {
    let date = fetched_at.map(|t| relative_date(t, now));
    let mut parts: Vec<String> = Vec::new();
    match origin {
        Origin::Live { provider } => {
            parts.push(provider_name(provider).to_owned());
        }
        Origin::Local => {
            parts.extend(date);
        }
        Origin::Both { provider } => {
            parts.extend(date);
            parts.push(format!("also on {}", provider_name(provider)));
        }
    }
    parts.join(" · ")
}

/// The badge of a result: `Live` for a live-only result, `Cached` for one from the index.
pub fn badge(origin: &Origin) -> &'static str {
    match origin {
        Origin::Live { .. } => "Live",
        Origin::Local | Origin::Both { .. } => "Cached",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_774_000_000; // 2026-03-20

    #[test]
    fn modes_parse_and_label() {
        for (param, mode, label) in [
            ("hybrid", Mode::Hybrid, "Hybrid"),
            ("live", Mode::Live, "Web"),
            ("local", Mode::Local, "Local"),
            ("offline", Mode::Offline, "Offline"),
        ] {
            assert_eq!(parse_mode(Some(param)), mode);
            assert_eq!(mode_param(mode), param);
            assert_eq!(mode_label(mode), label);
        }
        for odd in [None, Some(""), Some("web"), Some("LIVE"), Some("live ")] {
            assert_eq!(parse_mode(odd), Mode::Hybrid, "{odd:?}");
        }
    }

    #[test]
    fn providers_have_display_names() {
        assert_eq!(provider_name("searxng"), "SearXNG");
        assert_eq!(provider_name("brave"), "Brave");
        assert_eq!(provider_name("tavily"), "Tavily");
        assert_eq!(provider_name("<b>x"), "<b>x");
    }

    #[test]
    fn relative_dates_step_through_the_units() {
        let ago = |secs: i64| relative_date(NOW - secs, NOW);
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 min ago");
        assert_eq!(ago(59 * 60 + 59), "59 min ago");
        assert_eq!(ago(3600), "1 h ago");
        assert_eq!(ago(23 * 3600 + 3599), "23 h ago");
        assert_eq!(ago(DAY), "1 day ago");
        assert_eq!(ago(2 * DAY), "2 days ago");
        assert_eq!(ago(3 * DAY + 5), "3 days ago");
        assert_eq!(ago(7 * DAY - 1), "6 days ago");
        assert_eq!(ago(7 * DAY), "13 Mar 2026");
        assert_eq!(ago(100 * DAY), "10 Dec 2025");
        // The clock ran backwards, or a provider lied: never negative.
        assert_eq!(relative_date(NOW + 500, NOW), "just now");
        assert_eq!(relative_date(0, NOW), "1 Jan 1970");
        assert_eq!(relative_date(i64::MIN, NOW), "");
        assert_eq!(relative_date(i64::MAX, i64::MIN), "just now");
    }

    #[test]
    fn day_of_month_has_no_padding() {
        let at = |y_m_d: &str| {
            DateTime::parse_from_rfc3339(&format!("{y_m_d}T12:00:00Z"))
                .unwrap()
                .timestamp()
        };
        assert_eq!(
            relative_date(at("2026-03-02"), NOW + 30 * DAY),
            "2 Mar 2026"
        );
        assert_eq!(
            relative_date(at("2026-03-12"), NOW + 30 * DAY),
            "12 Mar 2026"
        );
    }

    #[test]
    fn provenance_labels() {
        let live = Origin::Live {
            provider: "searxng",
        };
        let both = Origin::Both { provider: "brave" };
        let at = Some(NOW - 3 * DAY);
        assert_eq!(provenance(&live, None, NOW), "Live · SearXNG");
        assert_eq!(provenance(&live, at, NOW), "Live · SearXNG");
        assert_eq!(provenance(&Origin::Local, at, NOW), "Cached · 3 days ago");
        assert_eq!(provenance(&Origin::Local, None, NOW), "Cached");
        assert_eq!(
            provenance(&both, at, NOW),
            "Cached · 3 days ago · also on Brave"
        );
        assert_eq!(provenance(&both, None, NOW), "Cached · also on Brave");
        let odd = Origin::Live {
            provider: "unknown",
        };
        assert_eq!(provenance(&odd, None, NOW), "Live · unknown");
    }

    #[test]
    fn provenance_detail_omits_badge_word() {
        let live = Origin::Live {
            provider: "searxng",
        };
        let both = Origin::Both { provider: "brave" };
        let at = Some(NOW - 3 * DAY);
        assert_eq!(provenance_detail(&live, None, NOW), "SearXNG");
        assert_eq!(provenance_detail(&Origin::Local, at, NOW), "3 days ago");
        assert_eq!(provenance_detail(&Origin::Local, None, NOW), "");
        assert_eq!(
            provenance_detail(&both, at, NOW),
            "3 days ago · also on Brave"
        );
        assert_eq!(provenance_detail(&both, None, NOW), "also on Brave");
    }

    #[test]
    fn badges() {
        assert_eq!(badge(&Origin::Live { provider: "brave" }), "Live");
        assert_eq!(badge(&Origin::Local), "Cached");
        assert_eq!(badge(&Origin::Both { provider: "brave" }), "Cached");
    }
}
