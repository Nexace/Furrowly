//! Deterministic content-quality check for a fetched or rendered page: is this a usable
//! document, a page that needs JavaScript, or something that must never replace a good stored
//! copy (an empty page, a soft 404, a login wall, a bot check)?
//!
//! Text only plus a few cheap HTML signals, no network, no randomness. Short legitimate pages
//! pass: a short page is judged by what it says, not by how little it says.

use crate::status::ScrapeStatus;
use crate::store::ContentKind;

/// Text shorter than this, in a page with scripts, makes `render: auto` render it.
pub const THIN_TEXT_CHARS: usize = 200;
/// A wall, error page or bot check is short: longer text is a real document that mentions one.
const WALL_MAX_CHARS: usize = 600;
/// A scripted page with less text than this is a shell, not a short document.
pub const SHELL_MAX_CHARS: usize = 80;
const HTML_SCAN_BYTES: usize = 256 * 1024;

/// Phrases a bot check shows in its body. A bare "captcha" is not one: docs mention it.
const INTERSTITIAL_BODY: [&str; 8] = [
    "checking your browser",
    "just a moment...",
    "verify you are human",
    "verify that you are human",
    "are you a robot",
    "enable javascript and cookies",
    "unusual traffic",
    "completing the captcha",
];

/// Titles of bot checks. Never enough alone.
const INTERSTITIAL_TITLE: [&str; 6] = [
    "just a moment",
    "attention required",
    "security check",
    "access denied",
    "are you a robot",
    "verify you are human",
];

const NOT_FOUND: [&str; 12] = [
    "page not found",
    "404 not found",
    "not found",
    "no longer available",
    "does not exist",
    "doesn't exist",
    "seite nicht gefunden",
    "page introuvable",
    "página no encontrada",
    "pagina non trovata",
    "страница не найдена",
    "找不到页面",
];

/// Words of a sign-in prompt. Bare "password" is not one: docs and generators say it.
const LOGIN: [&str; 12] = [
    "sign in",
    "log in",
    "login",
    "anmelden",
    "se connecter",
    "iniciar sesión",
    "登录",
    "ログイン",
    "forgot password",
    "forgot your password",
    "passwort vergessen",
    "mot de passe oublié",
];

/// What the raw HTML says besides its text. Cheap byte scans over the first 256 KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HtmlSignals {
    pub html_bytes: usize,
    pub scripted: bool,
    pub password_input: bool,
    /// A `<noscript>` that asks for JavaScript.
    pub needs_js_prompt: bool,
    /// A CAPTCHA or challenge widget (reCAPTCHA, hCaptcha, Turnstile, Cloudflare challenge).
    pub captcha_widget: bool,
}

impl HtmlSignals {
    pub fn of(html: &str) -> HtmlSignals {
        let bytes = &html.as_bytes()[..html.len().min(HTML_SCAN_BYTES)];
        let lower = bytes.to_ascii_lowercase();
        let has = |needle: &str| find(&lower, needle.as_bytes());
        let noscript = has("<noscript");
        HtmlSignals {
            html_bytes: html.len(),
            scripted: runs_code(&lower),
            password_input: has("type=\"password\"")
                || has("type='password'")
                || has("type=password"),
            captcha_widget: ["g-recaptcha", "h-captcha", "cf-turnstile", "cf-challenge"]
                .iter()
                .any(|w| has(w)),
            needs_js_prompt: noscript
                && [
                    "enable javascript",
                    "requires javascript",
                    "javascript is required",
                ]
                .iter()
                .any(|p| has(p)),
        }
    }
}

/// [`HtmlSignals::of`] on Tokio's blocking pool: the scan (a lowercase copy and byte searches
/// over up to 256 KiB, about 1-3 ms on a large page) stays off the runtime thread. The page is
/// handed back unchanged, so it is not copied.
pub async fn signals_off_thread(
    html: String,
) -> Result<(String, HtmlSignals), tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let signals = HtmlSignals::of(&html);
        #[cfg(test)]
        SCANNERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((html.len(), std::thread::current().id()));
        (html, signals)
    })
    .await
}

/// The page length and thread of each off-thread scan (tests only).
#[cfg(test)]
static SCANNERS: std::sync::Mutex<Vec<(usize, std::thread::ThreadId)>> =
    std::sync::Mutex::new(Vec::new());

/// Whether the HTML has a `<script>` that runs code. Data blocks (JSON-LD, JSON, import maps,
/// templates) do not build a page.
fn runs_code(lower: &[u8]) -> bool {
    let mut at = 0;
    // First `>` at or after the current `<script`; only moves forward, so the scan stays linear.
    let mut gt = 0;
    while let Some(i) = lower[at..].windows(7).position(|w| w == b"<script") {
        let start = at + i;
        if gt < start {
            gt = start;
        }
        while gt < lower.len() && lower[gt] != b'>' {
            gt += 1;
        }
        let tag = &lower[start..gt];
        let data = [&b"json"[..], b"importmap", b"template", b"speculationrules"]
            .iter()
            .any(|t| find(tag, t));
        if !data {
            return true;
        }
        at = start + 7;
    }
    false
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A page that must not be stored or returned as a success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    Empty,
    SoftNotFound,
    LoginWall,
    Interstitial,
    /// A script shell: the text only a browser would fill in is missing.
    JsRequired,
}

impl Unusable {
    pub fn status(self) -> ScrapeStatus {
        match self {
            Unusable::LoginWall | Unusable::Interstitial => ScrapeStatus::AccessDenied,
            Unusable::Empty | Unusable::SoftNotFound | Unusable::JsRequired => {
                ScrapeStatus::ExtractionFailed
            }
        }
    }

    /// Fixed text: safe to show to any caller.
    pub fn message(self) -> &'static str {
        match self {
            Unusable::Empty => "the page has no extractable text",
            Unusable::SoftNotFound => "the page looks like a not-found page",
            Unusable::LoginWall => "the page is a login wall",
            Unusable::Interstitial => "the page is a bot check or access interstitial",
            Unusable::JsRequired => "the page needs JavaScript to show its content",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A document.
    Ok,
    /// Short HTML without scripts: legitimate, but the caller may mention it.
    Thin,
    /// Short HTML whose scripts probably build the page: worth a render.
    NeedsJs,
    /// Little text in a lot of markup, with scripts: worth a render when one is allowed, but
    /// not a failure (a short real page on a heavy template looks the same).
    Sparse,
    Unusable(Unusable),
}

impl Verdict {
    /// Why the page must not be stored or returned as a success. A script shell counts: once
    /// the browser step is done (or not allowed), a page that still needs JavaScript is a
    /// failed extraction.
    pub fn unusable(self) -> Option<Unusable> {
        match self {
            Verdict::Unusable(u) => Some(u),
            Verdict::NeedsJs => Some(Unusable::JsRequired),
            _ => None,
        }
    }

    pub fn is_thin(self) -> bool {
        matches!(self, Verdict::Thin | Verdict::NeedsJs | Verdict::Sparse)
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Judges a page from its extracted `title` and `text`, its content `kind` and HTML `signals`
/// (default for a PDF, Office file or text file).
pub fn assess(title: &str, text: &str, kind: ContentKind, signals: &HtmlSignals) -> Verdict {
    let chars = text.chars().count();
    if text.trim().is_empty() {
        return Verdict::Unusable(Unusable::Empty);
    }
    let head: String = text
        .chars()
        .take(WALL_MAX_CHARS)
        .collect::<String>()
        .to_lowercase();
    let title = title.to_lowercase();
    if chars < WALL_MAX_CHARS && kind == ContentKind::Html {
        // A bot check needs body evidence (a phrase or a challenge widget) plus a second
        // sign: a title, or a body too short to be a document. A title alone never counts.
        let body_hit = contains_any(&head, &INTERSTITIAL_BODY) || signals.captcha_widget;
        if body_hit && (contains_any(&title, &INTERSTITIAL_TITLE) || chars < THIN_TEXT_CHARS) {
            return Verdict::Unusable(Unusable::Interstitial);
        }
        // A login wall is a short page with a password field and a sign-in prompt.
        if signals.password_input
            && chars < 400
            && (contains_any(&head, &LOGIN) || contains_any(&title, &LOGIN))
        {
            return Verdict::Unusable(Unusable::LoginWall);
        }
        // A 404 title ("404", "Page not found") over a short body; a longer page that merely
        // mentions "not found" is a document.
        let numeric_404 = |s: &str| s.split(|c: char| !c.is_alphanumeric()).any(|w| w == "404");
        if (chars < 400 || signals.scripted)
            && (contains_any(&title, &NOT_FOUND) || numeric_404(&title))
            || (chars < 200 && head.contains("404") && contains_any(&head, &NOT_FOUND))
        {
            return Verdict::Unusable(Unusable::SoftNotFound);
        }
    }
    if kind == ContentKind::Html && chars < THIN_TEXT_CHARS {
        // A short page with a script is a shell only when it has hardly any text (or says it
        // needs JavaScript); a short legitimate page with an analytics tag is a thin page.
        return if signals.needs_js_prompt || (signals.scripted && chars < SHELL_MAX_CHARS) {
            Verdict::NeedsJs
        } else {
            Verdict::Thin
        };
    }
    // Large markup with almost no text (under 1%) and scripts: a shell that fills in later.
    if kind == ContentKind::Html
        && signals.scripted
        && signals.html_bytes >= 10_000
        && chars < 500
        && chars * 100 < signals.html_bytes
    {
        return Verdict::Sparse;
    }
    Verdict::Ok
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_code_scan_is_linear_on_unterminated_script_tags() {
        let page = "<script json".repeat(30_000);
        let t = std::time::Instant::now();
        assert!(!super::runs_code(page.to_ascii_lowercase().as_bytes()));
        assert!(t.elapsed().as_secs() < 2, "took {:?}", t.elapsed());
    }

    use super::*;

    /// The scan runs on the blocking pool, returns the page unchanged and the same signals
    /// as the inline scan.
    #[tokio::test]
    async fn signals_off_thread_matches_the_inline_scan_and_leaves_the_runtime_thread() {
        let html = format!(
            "<html><script>go()</script><input type=password>{}</html>",
            "x".repeat(300_000)
        );
        let (back, signals) = signals_off_thread(html.clone()).await.unwrap();
        assert_eq!(back, html);
        assert_eq!(signals, HtmlSignals::of(&html));
        assert!(signals.scripted && signals.password_input);
        let scanned_on = SCANNERS
            .lock()
            .unwrap()
            .iter()
            .find(|(len, _)| *len == html.len())
            .map(|(_, t)| *t);
        assert!(scanned_on.is_some());
        assert_ne!(scanned_on, Some(std::thread::current().id()));
    }

    const NONE: HtmlSignals = HtmlSignals {
        html_bytes: 0,
        scripted: false,
        password_input: false,
        needs_js_prompt: false,
        captcha_widget: false,
    };

    fn html(title: &str, text: &str) -> Verdict {
        assess(title, text, ContentKind::Html, &NONE)
    }

    fn long(s: &str) -> String {
        format!(
            "{s} {}",
            "Ownership is the central idea of Rust. ".repeat(40)
        )
    }

    #[test]
    fn empty_page_is_unusable() {
        assert_eq!(html("T", "  \n"), Verdict::Unusable(Unusable::Empty));
        assert_eq!(
            assess("", "", ContentKind::Pdf, &NONE),
            Verdict::Unusable(Unusable::Empty)
        );
    }

    #[test]
    fn short_legitimate_pages_pass() {
        assert_eq!(
            html("Hello", "Hello, world. This page is short on purpose."),
            Verdict::Thin
        );
        // Short, scriptless, no wall words: a legitimate page, not a failure.
        assert!(
            html("Status", "All systems operational.")
                .unusable()
                .is_none()
        );
        // A short note about login that is not a wall.
        assert!(
            html(
                "Release notes",
                "Fixed a typo in the docs for the password field."
            )
            .unusable()
            .is_none()
        );
        // A short text file and a short PDF are fine.
        assert_eq!(
            assess("n", "tiny note", ContentKind::Text, &NONE),
            Verdict::Ok
        );
        assert_eq!(
            assess("n", "tiny note", ContentKind::Pdf, &NONE),
            Verdict::Ok
        );
        // A title that happens to contain "not found" above a real article.
        assert_eq!(
            html("Not found: a history", &long("A book review.")),
            Verdict::Ok
        );
    }

    #[test]
    fn multilingual_text_is_judged_by_characters() {
        assert_eq!(
            html("日本語", &"日本語のページです。".repeat(30)),
            Verdict::Ok
        );
        assert!(
            html("Übersicht", "Größe und Maße der Straße: kurz, aber echt.")
                .unusable()
                .is_none()
        );
        assert_eq!(
            html("Seite nicht gefunden", "Die Seite wurde nicht gefunden."),
            Verdict::Unusable(Unusable::SoftNotFound)
        );
    }

    #[test]
    fn soft_404s() {
        for (title, body) in [
            (
                "404 Not Found",
                "The requested URL was not found on this server.",
            ),
            ("Page not found", "Sorry, we could not find that page."),
            ("Oops", "404 - page not found"),
            ("Example", "This page is no longer available. 404 not found"),
        ] {
            assert_eq!(
                html(title, body),
                Verdict::Unusable(Unusable::SoftNotFound),
                "{title}"
            );
        }
        // A long document titled like an error is still a document.
        assert_eq!(html("404 and other numbers", &long("")), Verdict::Ok);
    }

    #[test]
    fn login_walls() {
        let pw = HtmlSignals {
            password_input: true,
            ..NONE
        };
        assert_eq!(
            assess(
                "Welcome",
                "Please sign in to continue. Email Password",
                ContentKind::Html,
                &pw
            ),
            Verdict::Unusable(Unusable::LoginWall)
        );
        assert_eq!(
            assess(
                "Anmelden",
                "Bitte anmelden. Passwort vergessen?",
                ContentKind::Html,
                &pw
            ),
            Verdict::Unusable(Unusable::LoginWall)
        );
        // A real article with a login box in the sidebar is a document.
        assert_eq!(
            assess("Guide", &long("Log in"), ContentKind::Html, &pw),
            Verdict::Ok
        );
    }

    #[test]
    fn login_words_without_a_password_field_are_not_a_wall() {
        // An API reference page about login, and a title that says "sign in" with no form.
        assert!(
            html(
                "Login API",
                "POST /login: log in a user with username and password"
            )
            .unusable()
            .is_none()
        );
        assert!(
            html("Sign in", "Log in with your password. Forgot password?")
                .unusable()
                .is_none()
        );
        // A password generator has a password field but no sign-in prompt.
        let pw = HtmlSignals {
            password_input: true,
            ..NONE
        };
        assert!(
            assess(
                "Password generator",
                "Pick a length and copy a strong password.",
                ContentKind::Html,
                &pw
            )
            .unusable()
            .is_none()
        );
    }

    #[test]
    fn interstitials() {
        let widget = HtmlSignals {
            captcha_widget: true,
            ..NONE
        };
        for text in [
            "Just a moment... Checking your browser before accessing the site.",
            "Please verify you are human by completing the captcha.",
            "Unusual traffic from your network. Are you a robot?",
        ] {
            assert_eq!(
                html("Security check", text),
                Verdict::Unusable(Unusable::Interstitial)
            );
        }
        assert_eq!(
            assess("Oops", "Please prove yourself.", ContentKind::Html, &widget),
            Verdict::Unusable(Unusable::Interstitial)
        );
        assert_eq!(html("Guide", &long("A captcha is a test.")), Verdict::Ok);
    }

    #[test]
    fn a_title_alone_is_never_a_bot_check() {
        let body = "Open the admin page, choose Security and set the CAPTCHA threshold. \
                    The value is checked on every request. Save the page to apply it.";
        for title in [
            "CAPTCHA settings",
            "reCAPTCHA integration",
            "Just a moment of silence",
            "Access denied errors",
        ] {
            assert!(html(title, body).unusable().is_none(), "{title}");
        }
        // A short post that quotes a phrase has no corroborating title or brevity.
        assert_eq!(html("Poem", &long("Just a moment...")), Verdict::Ok);
    }

    #[test]
    fn js_shells_ask_for_a_render() {
        let scripted = HtmlSignals {
            scripted: true,
            html_bytes: 900,
            ..NONE
        };
        assert_eq!(
            assess("App", "Loading", ContentKind::Html, &scripted),
            Verdict::NeedsJs
        );
        // A shell is a failure once no render fixed it.
        assert_eq!(
            assess("App", "Loading", ContentKind::Html, &scripted).unusable(),
            Some(Unusable::JsRequired)
        );
        // A short page with an analytics script is a thin page, not a shell.
        let short = "Release 1.2 is out. It fixes the parser, adds two new flags for the command line tool and updates the docs.";
        assert_eq!(
            assess("Notes", short, ContentKind::Html, &scripted),
            Verdict::Thin
        );
        let prompt = HtmlSignals {
            needs_js_prompt: true,
            ..NONE
        };
        assert_eq!(
            assess("App", "You need to enable it.", ContentKind::Html, &prompt),
            Verdict::NeedsJs
        );
        // Mostly markup, little text: a shell even above the thin limit.
        let big = HtmlSignals {
            scripted: true,
            html_bytes: 120_000,
            ..NONE
        };
        let sparse = assess("App", &"word ".repeat(60), ContentKind::Html, &big);
        assert_eq!(sparse, Verdict::Sparse);
        // Advisory only: a short real page in heavy markup is not a failure.
        assert_eq!(sparse.unusable(), None);
        // A text-rich scripted page is a document.
        assert_eq!(
            assess("Doc", &long(""), ContentKind::Html, &big),
            Verdict::Ok
        );
    }

    #[test]
    fn malformed_script_tags_scan_in_linear_time() {
        // Many data-block `<script` starts with no `>` used to rescan the rest for every tag.
        let html = "<script json".repeat(20_000);
        let started = std::time::Instant::now();
        let signals = HtmlSignals::of(&html);
        assert!(started.elapsed().as_secs() < 2, "{:?}", started.elapsed());
        assert!(!signals.scripted);
        // Still finds a real script tag after a long data block.
        let html = format!("<script json{}<script>go()</script>", " ".repeat(1000));
        assert!(HtmlSignals::of(&html).scripted);
    }

    #[test]
    fn signals_read_the_html() {
        let s = HtmlSignals::of(
            "<html><body><form><INPUT TYPE=\"password\"></form><script>x</script>\
             <noscript>Please enable JavaScript</noscript></body></html>",
        );
        assert!(s.scripted && s.password_input && s.needs_js_prompt);
        // Data blocks are not code.
        let s = HtmlSignals::of(
            "<script type=\"application/ld+json\">{}</script><script type=importmap>{}</script>",
        );
        assert!(!s.scripted);
        let s = HtmlSignals::of("<p>plain</p>");
        assert!(!s.scripted && !s.password_input && !s.needs_js_prompt);
        assert_eq!(s.html_bytes, 12);
    }
}
