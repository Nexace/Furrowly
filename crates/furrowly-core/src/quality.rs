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
const HTML_SCAN_BYTES: usize = 256 * 1024;

const INTERSTITIAL: [&str; 10] = [
    "checking your browser",
    "just a moment",
    "verify you are human",
    "verify that you are human",
    "are you a robot",
    "enable javascript and cookies",
    "attention required",
    "unusual traffic",
    "captcha",
    "request blocked",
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

const LOGIN: [&str; 12] = [
    "sign in",
    "log in",
    "login",
    "password",
    "anmelden",
    "passwort",
    "se connecter",
    "mot de passe",
    "iniciar sesión",
    "contraseña",
    "登录",
    "ログイン",
];

/// What the raw HTML says besides its text. Cheap byte scans over the first 256 KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HtmlSignals {
    pub html_bytes: usize,
    pub scripted: bool,
    pub password_input: bool,
    /// A `<noscript>` that asks for JavaScript.
    pub needs_js_prompt: bool,
}

impl HtmlSignals {
    pub fn of(html: &str) -> HtmlSignals {
        let bytes = &html.as_bytes()[..html.len().min(HTML_SCAN_BYTES)];
        let lower = bytes.to_ascii_lowercase();
        let has = |needle: &str| find(&lower, needle.as_bytes());
        let noscript = has("<noscript");
        HtmlSignals {
            html_bytes: html.len(),
            scripted: has("<script"),
            password_input: has("type=\"password\"")
                || has("type='password'")
                || has("type=password"),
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
}

impl Unusable {
    pub fn status(self) -> ScrapeStatus {
        match self {
            Unusable::LoginWall | Unusable::Interstitial => ScrapeStatus::AccessDenied,
            Unusable::Empty | Unusable::SoftNotFound => ScrapeStatus::ExtractionFailed,
        }
    }

    /// Fixed text: safe to show to any caller.
    pub fn message(self) -> &'static str {
        match self {
            Unusable::Empty => "the page has no extractable text",
            Unusable::SoftNotFound => "the page looks like a not-found page",
            Unusable::LoginWall => "the page is a login wall",
            Unusable::Interstitial => "the page is a bot check or access interstitial",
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
    Unusable(Unusable),
}

impl Verdict {
    pub fn unusable(self) -> Option<Unusable> {
        match self {
            Verdict::Unusable(u) => Some(u),
            _ => None,
        }
    }

    pub fn is_thin(self) -> bool {
        matches!(self, Verdict::Thin | Verdict::NeedsJs)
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
        if contains_any(&head, &INTERSTITIAL) || contains_any(&title, &INTERSTITIAL) {
            return Verdict::Unusable(Unusable::Interstitial);
        }
        let login_words = LOGIN.iter().filter(|w| head.contains(**w)).count();
        let login_title = contains_any(&title, &LOGIN);
        if (signals.password_input && (login_words >= 1 || login_title))
            || (login_title && login_words >= 2 && chars < 300)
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
        return if signals.scripted || signals.needs_js_prompt {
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
        return Verdict::NeedsJs;
    }
    Verdict::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: HtmlSignals = HtmlSignals {
        html_bytes: 0,
        scripted: false,
        password_input: false,
        needs_js_prompt: false,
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
            html("Sign in", "Log in with your password. Forgot password?"),
            Verdict::Unusable(Unusable::LoginWall)
        );
        assert_eq!(
            assess(
                "Anmelden",
                "Bitte anmelden. Passwort",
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
    fn interstitials() {
        for text in [
            "Just a moment... Checking your browser before accessing the site.",
            "Please verify you are human by completing the captcha.",
            "Attention required! Unusual traffic from your network.",
        ] {
            assert_eq!(
                html("Security check", text),
                Verdict::Unusable(Unusable::Interstitial)
            );
        }
        assert_eq!(html("Guide", &long("A captcha is a test.")), Verdict::Ok);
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
        assert_eq!(
            assess("App", &"word ".repeat(60), ContentKind::Html, &big),
            Verdict::NeedsJs
        );
        // A text-rich scripted page is a document.
        assert_eq!(
            assess("Doc", &long(""), ContentKind::Html, &big),
            Verdict::Ok
        );
    }

    #[test]
    fn signals_read_the_html() {
        let s = HtmlSignals::of(
            "<html><body><form><INPUT TYPE=\"password\"></form><script>x</script>\
             <noscript>Please enable JavaScript</noscript></body></html>",
        );
        assert!(s.scripted && s.password_input && s.needs_js_prompt);
        let s = HtmlSignals::of("<p>plain</p>");
        assert!(!s.scripted && !s.password_input && !s.needs_js_prompt);
        assert_eq!(s.html_bytes, 12);
    }
}
