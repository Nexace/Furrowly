//! Monitor text normalization and change verdicts.
//!
//! A check normalizes the page text into stable lines (volatile dates, counters and
//! cache-busters masked), then compares it with the last five versions so a rotating ad
//! slot or a flapping counter does not raise an alert while a real edit does.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::Duration;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use super::MonitorError;

const MAX_LINES: usize = 2_000;
const MAX_IGNORES: usize = 20;
const MAX_IGNORE_BYTES: usize = 200;
const IGNORE_SIZE_LIMIT: usize = 65_536;
/// Versions (and search result sets) kept for comparison.
const HISTORY: usize = 5;
/// Most volatile line hashes kept; a page that changes wholesale during warm-up stops adding.
const MAX_VOLATILE: usize = 5_000;
/// Checks after the baseline that only collect history and never alert.
pub(crate) const WARMUP: u32 = 3;
const TRUNCATED: &str = "… (diff truncated)";

/// What a monitor remembers between checks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonitorState {
    /// Normalized lines of the last check.
    pub text: Vec<String>,
    /// Last five distinct consecutive versions, oldest first.
    pub versions: VecDeque<Version>,
    /// Last five result URL sets, for search monitors.
    pub urls: VecDeque<Vec<String>>,
    /// Number of [`advance`] calls so far, baseline included.
    #[serde(default)]
    pub checks: u32,
    /// Sorted [`line_hash`]es of lines that came and went between learned versions (a
    /// rotating ad). They never count toward a revert, so an edit that changes the whole page
    /// hash does not turn every ad variant into a "revert".
    #[serde(default)]
    pub volatile: Vec<u64>,
    /// When the recent reverted changes were reported (Unix seconds), for the flap rule. The
    /// runner keeps it; this module does not touch it.
    #[serde(default)]
    pub reverts: VecDeque<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    /// BLAKE3 hex of the whole normalized text.
    pub hash: String,
    /// Sorted, deduplicated [`line_hash`]es of its lines.
    pub lines: Vec<u64>,
    /// Seen during warm-up or recurring in the window: a known variant (a rotating ad),
    /// so returning to it is not a revert. See [`advance`].
    #[serde(default)]
    pub learned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Baseline,
    Warmup,
    NoChange,
    Change {
        added: Vec<String>,
        removed: Vec<String>,
        changed_chars: usize,
        reverted: bool,
    },
}

/// Compiles user ignore patterns: at most 20, each at most 200 bytes, DFA/NFA size
/// capped at 64 KiB. The regex crate matches in linear time, so no match-time guard.
pub fn compile_ignores(patterns: &[String]) -> Result<Vec<Regex>, MonitorError> {
    if patterns.len() > MAX_IGNORES {
        return Err(MonitorError::BadIgnore(format!(
            "at most {MAX_IGNORES} ignore patterns"
        )));
    }
    patterns
        .iter()
        .map(|p| {
            if p.len() > MAX_IGNORE_BYTES {
                return Err(MonitorError::BadIgnore(format!(
                    "an ignore pattern is longer than {MAX_IGNORE_BYTES} bytes"
                )));
            }
            RegexBuilder::new(p)
                .size_limit(IGNORE_SIZE_LIMIT)
                .build()
                .map_err(|e| MonitorError::BadIgnore(e.to_string()))
        })
        .collect()
}

struct Masks {
    simple: Vec<(Regex, &'static str)>,
    digits: Regex,
    query: Regex,
}

const MONTH: &str = "(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)";

fn build_masks() -> Option<Masks> {
    let rx = |p: &str| Regex::new(p).ok();
    let simple = vec![
        (
            rx(
                r"\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2})?(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)?",
            )?,
            "<date>",
        ),
        (
            rx(&format!(
                r"(?i)\b{MONTH}\.?\s+\d{{1,2}}(?:st|nd|rd|th)?(?:,?\s+\d{{4}})?\b"
            ))?,
            "<date>",
        ),
        (
            rx(&format!(
                r"(?i)\b\d{{1,2}}(?:st|nd|rd|th)?\s+(?:of\s+)?{MONTH}\.?(?:,?\s+\d{{4}})?\b"
            ))?,
            "<date>",
        ),
        (
            rx(r"(?i)\b\d{1,2}:\d{2}(?::\d{2})?(?:\s?[ap]\.?m\b\.?)?")?,
            "<time>",
        ),
        (
            rx(
                r"(?i)\b(?:\d+|an?)\s+(?:second|minute|hour|day|week|month|year)s?\s+ago\b|\bjust now\b|\byesterday\b|\btoday\b",
            )?,
            "<ago>",
        ),
        (
            rx(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")?,
            "<id>",
        ),
        (rx(r"\b[0-9a-fA-F]{16,}\b")?, "<hex>"),
    ];
    Some(Masks {
        simple,
        digits: rx(r"\d(?:[\d,.]*\d)?")?,
        query: rx(r"(?i)(https?://[^\s)?]*|\]\([^\s)?]*)\?[^\s)]*")?,
    })
}

fn masks() -> Option<&'static Masks> {
    static MASKS: OnceLock<Option<Masks>> = OnceLock::new();
    MASKS.get_or_init(build_masks).as_ref()
}

fn mask(line: &str) -> String {
    let Some(m) = masks() else {
        return line.to_string();
    };
    let mut s = line.to_string();
    for (re, to) in &m.simple {
        s = re.replace_all(&s, *to).into_owned();
    }
    s = m
        .digits
        .replace_all(&s, |c: &regex::Captures| {
            let run = &c[0];
            if run.bytes().filter(u8::is_ascii_digit).count() >= 6 {
                "<num>".to_string()
            } else {
                run.to_string()
            }
        })
        .into_owned();
    m.query.replace_all(&s, "$1").into_owned()
}

/// Lines after removing ignored text (patterns see the raw line), masking volatile text,
/// collapsing whitespace and dropping empty lines; at most 2,000 lines.
pub fn normalize(markdown: &str, ignore: &[Regex]) -> Vec<String> {
    markdown
        .lines()
        .map(|l| {
            let mut s = l.to_string();
            for re in ignore {
                s = re.replace_all(&s, "").into_owned();
            }
            mask(&s).split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .filter(|l| !l.is_empty())
        .take(MAX_LINES)
        .collect()
}

/// First 8 bytes of the BLAKE3 hash of the line, little-endian.
pub fn line_hash(line: &str) -> u64 {
    let h = blake3::hash(line.as_bytes());
    let mut b = [0u8; 8];
    b.copy_from_slice(&h.as_bytes()[..8]);
    u64::from_le_bytes(b)
}

fn content_hash(lines: &[String]) -> String {
    let mut h = blake3::Hasher::new();
    for l in lines {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    h.finalize().to_hex().to_string()
}

/// Lines of `a` left over after removing one match in `b` per line (multiset difference).
fn minus<'a>(a: &'a [String], b: &[String]) -> Vec<&'a String> {
    let mut left: HashMap<&str, usize> = HashMap::new();
    for l in b {
        *left.entry(l.as_str()).or_default() += 1;
    }
    a.iter()
        .filter(|l| match left.get_mut(l.as_str()) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

fn chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count()).sum()
}

fn owned(lines: Vec<&String>) -> Vec<String> {
    lines.into_iter().cloned().collect()
}

/// Decides whether `new` is a change worth reporting. `checks_done` is the number of
/// checks already stored with [`advance`], baseline included.
///
/// A line counts as added only if it appeared in none of the last five versions, and as
/// removed only if it was in all of them (a rotating ad is neither). An exact return to
/// an older version adds and removes nothing by that rule, so it is flagged separately:
/// it is a revert unless both versions involved are learned variants (seen during
/// warm-up or recurring in the window), which is what a rotation does. A page that
/// flips between two versions keeps the newer one unlearned and so alerts at each flip.
/// Accepted limit: a rotation with period 5 or more, or one whose variants first
/// appear after the warm-up, may alert until its variants are learned.
pub fn assess(
    state: &MonitorState,
    new: &[String],
    checks_done: u32,
    min_change_chars: usize,
) -> Verdict {
    let Some(back) = state.versions.back() else {
        return Verdict::Baseline;
    };
    if checks_done <= WARMUP {
        return Verdict::Warmup;
    }
    let new_hash = content_hash(new);
    if new_hash == back.hash {
        return Verdict::NoChange;
    }
    let seen: HashSet<u64> = state
        .versions
        .iter()
        .flat_map(|v| v.lines.iter().copied())
        .collect();
    let stable: HashSet<u64> = back
        .lines
        .iter()
        .copied()
        .filter(|h| {
            state
                .versions
                .iter()
                .all(|v| v.lines.binary_search(h).is_ok())
        })
        .collect();
    let added = owned(
        minus(new, &state.text)
            .into_iter()
            .filter(|l| !seen.contains(&line_hash(l)))
            .collect(),
    );
    let removed = owned(
        minus(&state.text, new)
            .into_iter()
            .filter(|l| stable.contains(&line_hash(l)))
            .collect(),
    );
    let changed_chars = chars(&added) + chars(&removed);
    let reverted = state.versions.iter().any(|v| v.hash == new_hash);
    if changed_chars >= min_change_chars && !(added.is_empty() && removed.is_empty()) {
        return Verdict::Change {
            added,
            removed,
            changed_chars,
            reverted,
        };
    }
    let new_learned = state
        .versions
        .iter()
        .any(|v| v.hash == new_hash && v.learned);
    if reverted && (!new_learned || !back.learned) {
        // Volatile lines (a rotating ad) were there and gone during warm-up: not a revert.
        let steady = |l: &&String| state.volatile.binary_search(&line_hash(l)).is_err();
        let added = owned(minus(new, &state.text).into_iter().filter(steady).collect());
        let removed = owned(minus(&state.text, new).into_iter().filter(steady).collect());
        let changed_chars = chars(&added) + chars(&removed);
        if changed_chars >= min_change_chars {
            return Verdict::Change {
                added,
                removed,
                changed_chars,
                reverted: true,
            };
        }
    }
    Verdict::NoChange
}

/// Stores the check and replaces the text. A text equal to the last version pushes
/// nothing, so the window is the last five distinct versions. A new version is marked
/// learned when it arrives during warm-up (checks 1 to 4), when a learned version with
/// its hash is in the window, or when it recurs in a window of three or more distinct
/// versions (a rotation; a two-version flip never gets there and keeps alerting).
pub fn advance(state: &mut MonitorState, new: Vec<String>) {
    state.checks = state.checks.saturating_add(1);
    let hash = content_hash(&new);
    if state.versions.back().is_some_and(|v| v.hash == hash) {
        state.text = new;
        return;
    }
    let recurs = state.versions.iter().any(|v| v.hash == hash);
    let distinct = state
        .versions
        .iter()
        .map(|v| v.hash.as_str())
        .collect::<HashSet<_>>()
        .len();
    let learned = state.checks <= WARMUP + 1
        || state.versions.iter().any(|v| v.hash == hash && v.learned)
        || (recurs && distinct >= 3);
    let mut lines: Vec<u64> = new.iter().map(|l| line_hash(l)).collect();
    lines.sort_unstable();
    lines.dedup();
    if learned && let Some(back) = state.versions.back().filter(|v| v.learned) {
        let came_and_went = sorted_symmetric_difference(&back.lines, &lines);
        state.volatile.extend(came_and_went);
        state.volatile.sort_unstable();
        state.volatile.dedup();
        state.volatile.truncate(MAX_VOLATILE);
    }
    state.versions.push_back(Version {
        hash,
        lines,
        learned,
    });
    while state.versions.len() > HISTORY {
        state.versions.pop_front();
    }
    state.text = new;
}

/// Search monitors: `added` are URLs in none of the last five result sets.
pub fn assess_results(state: &MonitorState, urls: &[String], checks_done: u32) -> Verdict {
    if state.urls.is_empty() {
        return Verdict::Baseline;
    }
    if checks_done <= WARMUP {
        return Verdict::Warmup;
    }
    let seen: HashSet<&str> = state.urls.iter().flatten().map(String::as_str).collect();
    let added: Vec<String> = urls
        .iter()
        .filter(|u| !seen.contains(u.as_str()))
        .cloned()
        .collect();
    if added.is_empty() {
        return Verdict::NoChange;
    }
    Verdict::Change {
        changed_chars: chars(&added),
        added,
        removed: Vec::new(),
        reverted: false,
    }
}

/// Elements in exactly one of two sorted, deduplicated lists.
fn sorted_symmetric_difference(a: &[u64], b: &[u64]) -> Vec<u64> {
    let (mut out, mut i, mut j) = (Vec::new(), 0, 0);
    while i < a.len() || j < b.len() {
        match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) if x == y => {
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x < y => {
                out.push(*x);
                i += 1;
            }
            (Some(_), Some(y)) => {
                out.push(*y);
                j += 1;
            }
            (Some(x), None) => {
                out.push(*x);
                i += 1;
            }
            (None, Some(y)) => {
                out.push(*y);
                j += 1;
            }
            (None, None) => break,
        }
    }
    out
}

/// Stores a search check's result URLs, keeping five sets.
pub fn advance_results(state: &mut MonitorState, urls: Vec<String>) {
    state.urls.push_back(urls);
    while state.urls.len() > HISTORY {
        state.urls.pop_front();
    }
}

/// Unified diff of two line lists, cut at a line boundary to at most `max_bytes`.
pub fn unified_diff(old: &[String], new: &[String], max_bytes: usize) -> String {
    let join = |lines: &[String]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    let (old, new) = (join(old), join(new));
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_secs(2))
        .diff_lines(&old, &new);
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header("before", "after")
        .to_string();
    if text.len() <= max_bytes {
        return text;
    }
    let budget = max_bytes.saturating_sub(TRUNCATED.len());
    if max_bytes < TRUNCATED.len() {
        return String::new();
    }
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        if out.len() + line.len() > budget {
            break;
        }
        out.push_str(line);
    }
    out.push_str(TRUNCATED);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Vec<String> {
        normalize(s, &[])
    }

    /// State after the baseline and the three warm-up checks of `text`.
    fn warmed(text: &str) -> MonitorState {
        let mut st = MonitorState::default();
        for _ in 0..4 {
            advance(&mut st, n(text));
        }
        st
    }

    /// Runs one check per element, like the runner: check `i` has `i` checks done.
    fn run(seq: &[String], min: usize) -> Vec<Verdict> {
        let mut st = MonitorState::default();
        let mut out = Vec::new();
        for (i, text) in seq.iter().enumerate() {
            let lines = n(text);
            out.push(assess(&st, &lines, i as u32, min));
            advance(&mut st, lines);
        }
        out
    }

    #[test]
    fn timestamp_only_change_is_no_change() {
        let st = warmed("Updated 2026-12-01 10:15\nPosted 3 minutes ago\nBody text here");
        let new = n("Updated 2026-12-02 11:40\nPosted 5 hours ago\nBody text here");
        assert_eq!(assess(&st, &new, 4, 1), Verdict::NoChange);
    }

    #[test]
    fn counter_and_cachebuster_masked() {
        let st = warmed("Views: 1,234,567\n[img](/a.png?v=123)\nBody text here");
        let new = n("Views: 1,234,890\n[img](/a.png?v=456)\nBody text here");
        assert_eq!(assess(&st, &new, 4, 1), Verdict::NoChange);
    }

    #[test]
    fn masks_cover_listed_forms() {
        let got = n("Jan 5, 2026 and 5 January 2026 at 9:05 pm\n\
                      id 123e4567-e89b-12d3-a456-426614174000 hex 0123456789abcdef0123\n\
                      see https://x.test/p?a=1&b=2 and [l](/p?q=1) really?! 12345 1234567\n\
                      2026-12-01T10:15:30.5+01:00 just now");
        assert_eq!(
            got,
            vec![
                "<date> and <date> at <time>",
                "id <id> hex <hex>",
                "see https://x.test/p and [l](/p) really?! 12345 <num>",
                "<date> <ago>",
            ]
        );
    }

    #[test]
    fn rotating_ad_slot_never_alerts_after_warmup() {
        let ads = [
            "Buy the amazing widget today and save big!!",
            "Visit our sponsor for the best deals ever!!",
            "Try the new service with a free month now!!",
        ];
        assert!(ads.iter().all(|a| a.len() == 43));
        let seq: Vec<String> = (0..12)
            .map(|i| format!("Title\nBody line one\nBody line two\n{}", ads[i % 3]))
            .collect();
        let verdicts = run(&seq, 20);
        assert_eq!(verdicts[0], Verdict::Baseline);
        assert_eq!(verdicts[1], Verdict::Warmup);
        assert_eq!(verdicts[2], Verdict::Warmup);
        assert_eq!(verdicts[3], Verdict::Warmup);
        for v in &verdicts[4..] {
            assert_eq!(*v, Verdict::NoChange);
        }
    }

    const SENTENCE: &str = "The release date moved to a later day because of new tests.";

    #[test]
    fn real_edit_alerts() {
        assert_eq!(SENTENCE.len(), 59);
        let line = format!("{SENTENCE}!");
        assert_eq!(line.len(), 60);
        let st = warmed("Title\nBody line one\nBody line two");
        let new = n(&format!("Title\nBody line one\nBody line two\n{line}"));
        assert_eq!(
            assess(&st, &new, 4, 20),
            Verdict::Change {
                added: vec![line],
                removed: vec![],
                changed_chars: 60,
                reverted: false
            }
        );
    }

    #[test]
    fn small_edit_below_threshold() {
        let st = warmed("Title\nBody line one");
        let new = n("Title\nBody line one\nten chars!");
        assert_eq!(assess(&st, &new, 4, 20), Verdict::NoChange);
    }

    #[test]
    fn revert_is_flagged() {
        let v1 = format!("Title\nBody\n{SENTENCE}!");
        let v2 = format!("Title\nBody\n{}", SENTENCE.replace("later", "sooner"));
        let seq = [
            v1.clone(),
            v1.clone(),
            v1.clone(),
            v1.clone(),
            v2.clone(),
            v2.clone(),
            v1.clone(),
        ];
        let verdicts = run(&seq, 20);
        assert_eq!(verdicts[3], Verdict::Warmup);
        assert!(matches!(
            &verdicts[4],
            Verdict::Change {
                reverted: false,
                ..
            }
        ));
        assert_eq!(verdicts[5], Verdict::NoChange);
        match &verdicts[6] {
            Verdict::Change {
                reverted, added, ..
            } => {
                assert!(reverted);
                assert_eq!(added.len(), 1);
            }
            other => panic!("expected a flagged revert, got {other:?}"),
        }
    }

    #[test]
    fn ignore_patterns_remove_lines() {
        let ignore = compile_ignores(&["^Price: .*$".to_string()]).unwrap();
        let raw = compile_ignores(&[r"Updated \d{4}-\d{2}-\d{2}".to_string()]).unwrap();
        assert_eq!(normalize("Updated 2026-12-01 news", &raw), vec!["news"]);
        let a = normalize("Title\nPrice: $10.00\nBody", &ignore);
        let b = normalize("Title\nPrice: $12.50\nBody", &ignore);
        assert_eq!(a, vec!["Title", "Body"]);
        let mut st = MonitorState::default();
        for _ in 0..4 {
            advance(&mut st, a.clone());
        }
        assert_eq!(assess(&st, &b, 4, 1), Verdict::NoChange);
    }

    fn page(variant: &str) -> String {
        format!("Title\nBody line one\n{variant}")
    }

    fn change_flags(verdicts: &[Verdict]) -> Vec<Option<bool>> {
        verdicts
            .iter()
            .map(|v| match v {
                Verdict::Change { reverted, .. } => Some(*reverted),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn flip_flop_after_warmup_keeps_reporting_reverts() {
        let a = page("Version A of the notice, long enough to count.");
        let c = page("Version C of the notice, long enough to count.");
        let mut seq = vec![a.clone(); 4];
        for i in 0..10 {
            seq.push(if i % 2 == 0 { c.clone() } else { a.clone() });
        }
        let flags = change_flags(&run(&seq, 20));
        assert_eq!(flags[4], Some(false));
        assert!(flags[5..].iter().all(|f| *f == Some(true)), "{flags:?}");
        let mut slow = Vec::new();
        for i in 0..6 {
            slow.extend(vec![if i % 2 == 0 { a.clone() } else { c.clone() }; 5]);
        }
        let flags = change_flags(&run(&slow, 20));
        let changes: Vec<_> = flags.iter().flatten().collect();
        assert_eq!(changes.len(), 5, "{flags:?}");
        assert!(changes[1..].iter().all(|r| **r), "{flags:?}");
    }

    #[test]
    fn rotation_shown_two_checks_each_goes_quiet() {
        let variants = [
            "Ad variant one with enough text to count.",
            "Ad variant two with enough text to count.",
            "Ad variant three with enough text to count.",
        ];
        let seq: Vec<String> = (0..42).map(|i| page(variants[(i / 2) % 3])).collect();
        let verdicts = run(&seq, 20);
        assert!(
            verdicts[11..].iter().all(|v| *v == Verdict::NoChange),
            "{verdicts:?}"
        );
    }

    #[test]
    fn a_change_that_stays_alerts_once() {
        let mut seq = vec![page("Version A of the notice, long enough to count."); 4];
        seq.extend(vec![
            page("Version B of the notice, long enough to count.");
            8
        ]);
        let verdicts = run(&seq, 20);
        assert_eq!(change_flags(&verdicts)[4], Some(false));
        assert_eq!(change_flags(&verdicts).iter().flatten().count(), 1);
        assert!(verdicts[5..].iter().all(|v| *v == Verdict::NoChange));
    }

    #[test]
    fn rotating_ad_with_a_real_edit_alerts_once() {
        let ads = [
            "Buy the amazing widget today and save big!!",
            "Visit our sponsor for the best deals ever!!",
            "Try the new service with a free month now!!",
        ];
        let edit = "A brand new sentence announces the second release of the tool.";
        let seq: Vec<String> = (0..24)
            .map(|i| {
                let extra = if i >= 12 {
                    format!("\n{edit}")
                } else {
                    String::new()
                };
                format!("Title\nBody line one{extra}\n{}", ads[i % 3])
            })
            .collect();
        let verdicts = run(&seq, 20);
        let changes: Vec<_> = verdicts
            .iter()
            .enumerate()
            .filter(|(_, v)| matches!(v, Verdict::Change { .. }))
            .collect();
        assert_eq!(changes.len(), 1, "{verdicts:?}");
        assert_eq!(changes[0].0, 12);
        assert!(matches!(
            changes[0].1,
            Verdict::Change {
                reverted: false,
                ..
            }
        ));
    }

    #[test]
    fn ignore_limits() {
        let many = vec!["a".to_string(); 21];
        assert!(matches!(
            compile_ignores(&many),
            Err(MonitorError::BadIgnore(_))
        ));
        assert!(compile_ignores(&vec!["a".to_string(); 20]).is_ok());
        assert!(matches!(
            compile_ignores(&["a".repeat(201)]),
            Err(MonitorError::BadIgnore(_))
        ));
        assert!(matches!(
            compile_ignores(&["(".to_string()]),
            Err(MonitorError::BadIgnore(_))
        ));
        if let Ok(re) = compile_ignores(&["(a+)+".to_string()]) {
            let hostile = format!("{}!", "a".repeat(50_000));
            assert_eq!(normalize(&hostile, &re).len(), 1);
        }
    }

    #[test]
    fn mask_patterns_compile() {
        assert!(masks().is_some());
    }

    #[test]
    fn normalize_caps_lines() {
        let text: String = (0..6000).map(|i| format!("line {i}\n")).collect();
        assert_eq!(n(&text).len(), 2_000);
    }

    fn urls(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| format!("https://e.test/{s}")).collect()
    }

    #[test]
    fn search_results_new_url_alerts_rotating_set_does_not() {
        let mut st = MonitorState::default();
        let rotating = ["x", "y", "z"];
        for i in 0..12u32 {
            let set = urls(&["a", "b", "c", rotating[i as usize % 3]]);
            let v = assess_results(&st, &set, i);
            match i {
                0 => assert_eq!(v, Verdict::Baseline),
                1..=3 => assert_eq!(v, Verdict::Warmup),
                _ => assert_eq!(v, Verdict::NoChange),
            }
            advance_results(&mut st, set);
        }
        let fresh = urls(&["a", "b", "c", "new"]);
        match assess_results(&st, &fresh, 12) {
            Verdict::Change {
                added,
                removed,
                reverted,
                ..
            } => {
                assert_eq!(added, urls(&["new"]));
                assert!(removed.is_empty() && !reverted);
            }
            other => panic!("expected a change, got {other:?}"),
        }
        assert!(st.urls.len() <= 5);
    }

    #[test]
    fn state_keeps_five_versions() {
        let mut st = MonitorState::default();
        for i in 0..9 {
            advance(&mut st, n(&format!("line {i}")));
        }
        assert_eq!(st.versions.len(), 5);
        assert_eq!(st.text, vec!["line 8"]);
        let json = serde_json::to_string(&st).unwrap();
        let back: MonitorState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.versions.len(), 5);
    }

    #[test]
    fn diff_is_capped() {
        let new: Vec<String> = (0..40_000)
            .map(|i| format!("added line number {i} with some text"))
            .collect();
        assert!(new.iter().map(|l| l.len()).sum::<usize>() > 1_000_000);
        let d = unified_diff(&[], &new, 16_384);
        assert!(d.len() <= 16_384, "{}", d.len());
        assert!(d.ends_with("(diff truncated)"));
        let small = unified_diff(&["a".into(), "b".into()], &["a".into(), "c".into()], 16_384);
        assert!(small.contains("-b") && small.contains("+c"));
        assert!(!small.contains("truncated"));
    }
}
