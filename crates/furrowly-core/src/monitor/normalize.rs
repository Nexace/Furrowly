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

const MAX_LINES: usize = 5_000;
const MAX_IGNORES: usize = 20;
const MAX_IGNORE_BYTES: usize = 200;
const IGNORE_SIZE_LIMIT: usize = 65_536;
/// Versions (and search result sets) kept for comparison.
const HISTORY: usize = 5;
/// Checks after the baseline that only collect history and never alert.
const WARMUP: u32 = 3;
const TRUNCATED: &str = "… (diff truncated)";

/// What a monitor remembers between checks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonitorState {
    /// Normalized lines of the last check.
    pub text: Vec<String>,
    /// Last five versions, one per check (repeats included), oldest first.
    pub versions: VecDeque<Version>,
    /// Last five result URL sets, for search monitors.
    pub urls: VecDeque<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    /// BLAKE3 hex of the whole normalized text.
    pub hash: String,
    /// Sorted, deduplicated [`line_hash`]es of its lines.
    pub lines: Vec<u64>,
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

/// Lines after masking volatile text, removing ignored text, collapsing whitespace and
/// dropping empty lines; at most 5,000 lines.
pub fn normalize(markdown: &str, ignore: &[Regex]) -> Vec<String> {
    markdown
        .lines()
        .map(|l| {
            let mut s = mask(l);
            for re in ignore {
                s = re.replace_all(&s, "").into_owned();
            }
            s.split_whitespace().collect::<Vec<_>>().join(" ")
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
/// it is a revert when the version it replaces had lines no earlier version had (a
/// rotation has shown every one of its lines before).
pub fn assess(
    state: &MonitorState,
    new: &[String],
    checks_done: u32,
    min_change_chars: usize,
) -> Verdict {
    let Some(back) = state.versions.back() else {
        return Verdict::Baseline;
    };
    if checks_done < WARMUP {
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
    if reverted && checks_done > WARMUP && replaced_version_was_novel(state, new) {
        let added = owned(minus(new, &state.text));
        let removed = owned(minus(&state.text, new));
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

/// True when every line the new text drops from the last version is absent from all
/// versions before the trailing run of that version.
fn replaced_version_was_novel(state: &MonitorState, new: &[String]) -> bool {
    let Some(back) = state.versions.back() else {
        return false;
    };
    let run = state
        .versions
        .iter()
        .rev()
        .take_while(|v| v.hash == back.hash)
        .count();
    let earlier = state.versions.len() - run;
    let dropped: Vec<u64> = minus(&state.text, new)
        .into_iter()
        .map(|l| line_hash(l))
        .collect();
    !dropped.is_empty()
        && dropped.iter().all(|h| {
            state
                .versions
                .iter()
                .take(earlier)
                .all(|v| v.lines.binary_search(h).is_err())
        })
}

/// Stores the check: pushes a version (repeats included, so the window is the last five
/// checks), keeps five, and replaces the text.
pub fn advance(state: &mut MonitorState, new: Vec<String>) {
    let mut lines: Vec<u64> = new.iter().map(|l| line_hash(l)).collect();
    lines.sort_unstable();
    lines.dedup();
    state.versions.push_back(Version {
        hash: content_hash(&new),
        lines,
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
    if checks_done < WARMUP {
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

    /// State after the baseline and two warm-up checks of `text`.
    fn warmed(text: &str) -> MonitorState {
        let mut st = MonitorState::default();
        for _ in 0..3 {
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
        assert_eq!(assess(&st, &new, 3, 1), Verdict::NoChange);
    }

    #[test]
    fn counter_and_cachebuster_masked() {
        let st = warmed("Views: 1,234,567\n[img](/a.png?v=123)\nBody text here");
        let new = n("Views: 1,234,890\n[img](/a.png?v=456)\nBody text here");
        assert_eq!(assess(&st, &new, 3, 1), Verdict::NoChange);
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
        for v in &verdicts[3..] {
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
            assess(&st, &new, 3, 20),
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
        assert_eq!(assess(&st, &new, 3, 20), Verdict::NoChange);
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
        assert_eq!(verdicts[3], Verdict::NoChange);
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
        let a = normalize("Title\nPrice: $10.00\nBody", &ignore);
        let b = normalize("Title\nPrice: $12.50\nBody", &ignore);
        assert_eq!(a, vec!["Title", "Body"]);
        let mut st = MonitorState::default();
        for _ in 0..3 {
            advance(&mut st, a.clone());
        }
        assert_eq!(assess(&st, &b, 3, 1), Verdict::NoChange);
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
        assert_eq!(n(&text).len(), 5_000);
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
                1 | 2 => assert_eq!(v, Verdict::Warmup),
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
