//! Input-safety rules for agent-driven browsing: which fields may never be typed
//! into, which keys may be pressed, and the per-session limits.

use std::time::Duration;

use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

/// What `snapshot.js` reads off a form field (or `document.activeElement`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FieldInfo {
    pub tag: String,
    pub input_type: Option<String>,
    pub autocomplete: Option<String>,
    pub name: Option<String>,
    pub id: Option<String>,
    pub aria_label: Option<String>,
    pub placeholder: Option<String>,
    pub label: Option<String>,
}

pub const ALLOWED_KEYS: [&str; 14] = [
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "PageUp",
    "PageDown",
    "Home",
    "End",
    "Space",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLimits {
    pub max_page_loads: u32,
    pub max_actions: u32,
    pub wall_time: Duration,
    pub idle: Duration,
    pub max_type_chars: usize,
}

impl Default for SessionLimits {
    fn default() -> Self {
        SessionLimits {
            max_page_loads: 20,
            max_actions: 200,
            wall_time: Duration::from_secs(600),
            idle: Duration::from_secs(120),
            max_type_chars: 2_000,
        }
    }
}

/// `Some(reason)` when the field looks like a password, one-time code or payment field.
pub fn sensitive_reason(f: &FieldInfo) -> Option<&'static str> {
    const CONTAINS: [&str; 30] = [
        "password",
        "passwd",
        "passcode",
        "cardnumber",
        "ccnumber",
        "ccnum",
        "creditcard",
        "cvv",
        "cvc",
        "csc",
        "securitycode",
        "cardexp",
        "expirydate",
        "expdate",
        "iban",
        "routingnumber",
        "ssn",
        "socialsecurity",
        "cardnum",
        "cardno",
        "ccexp",
        "ccv",
        "cardcode",
        "cardholder",
        "expmonth",
        "expyear",
        "securitynumber",
        "accountnumber",
        "routingno",
        "sortcode",
    ];
    const EQUALS: [&str; 3] = ["pin", "otp", "cc"];
    if f.input_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("password"))
    {
        return Some("password field");
    }
    if f.autocomplete.as_deref().is_some_and(|ac| {
        ac.split_ascii_whitespace().any(|t| {
            let t = t.to_ascii_lowercase();
            matches!(
                t.as_str(),
                "current-password" | "new-password" | "one-time-code"
            ) || t.starts_with("cc-")
        })
    }) {
        return Some("password or payment field");
    }
    let texts = [&f.name, &f.id, &f.aria_label, &f.placeholder, &f.label];
    for v in texts.into_iter().flatten() {
        // NFKC first, so full-width and other compatibility letters match too.
        let n: String = v
            .nfkc()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        if CONTAINS.iter().any(|w| n.contains(w)) || EQUALS.contains(&n.as_str()) {
            return Some("payment or secret field");
        }
    }
    None
}

/// Page-derived text made safe for one line: control, line-separator and bidi
/// characters removed, at most `max` characters.
pub fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .take(max)
        .collect()
}

/// A short description of an element for error messages, `button "Accept"`, at most
/// 80 characters; the page cannot close the quotes.
pub fn describe(tag: &str, name: &str) -> String {
    let tag = clean(tag, 24);
    let name = clean(name, 80).replace('"', "'");
    let d = if name.is_empty() {
        tag
    } else {
        format!("{tag} \"{name}")
    };
    let mut d = clean(&d, 79);
    if d.contains('"') {
        d.push('"');
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(f: impl FnOnce(&mut FieldInfo)) -> FieldInfo {
        let mut x = FieldInfo {
            tag: "input".into(),
            input_type: Some("text".into()),
            ..FieldInfo::default()
        };
        f(&mut x);
        x
    }

    #[test]
    fn password_and_card_fields_are_sensitive() {
        let cases: [(FieldInfo, &str); 9] = [
            (
                field(|f| f.input_type = Some("password".into())),
                "password field",
            ),
            (
                field(|f| f.autocomplete = Some("billing cc-number".into())),
                "password or payment field",
            ),
            (
                field(|f| f.autocomplete = Some("ONE-TIME-CODE".into())),
                "password or payment field",
            ),
            (
                field(|f| f.name = Some("card_number".into())),
                "payment or secret field",
            ),
            (
                field(|f| f.id = Some("CVV".into())),
                "payment or secret field",
            ),
            (
                field(|f| f.label = Some("Security code".into())),
                "payment or secret field",
            ),
            (
                field(|f| f.name = Some("pin".into())),
                "payment or secret field",
            ),
            (
                field(|f| f.placeholder = Some("Your I.B.A.N.".into())),
                "payment or secret field",
            ),
            (
                field(|f| f.aria_label = Some("O-T-P".into())),
                "payment or secret field",
            ),
        ];
        for (f, want) in cases {
            assert_eq!(sensitive_reason(&f), Some(want), "{f:?}");
        }
    }

    #[test]
    fn wider_words_and_full_width_letters_count() {
        for name in [
            "cardNo",
            "card_num",
            "cc_exp",
            "CCV",
            "card-code",
            "Cardholder name",
            "exp_month",
            "expYear",
            "Security number",
            "Account number",
            "routing_no",
            "Sort code",
            "ｐａｓｓｗｏｒｄ",
            "ＣＶＶ",
            "Ｐｉｎ",
            "\u{1D429}\u{1D41A}\u{1D42C}\u{1D42C}\u{1D430}\u{1D428}\u{1D42B}\u{1D41D}",
        ] {
            let f = field(|f| f.name = Some(name.into()));
            assert_eq!(
                sensitive_reason(&f),
                Some("payment or secret field"),
                "{name}"
            );
        }
        for name in ["pinterest", "shipping", "spinner", "Ｓｈｉｐｐｉｎｇ"] {
            assert_eq!(
                sensitive_reason(&field(|f| f.name = Some(name.into()))),
                None
            );
        }
    }

    #[test]
    fn ordinary_fields_are_not() {
        for f in [
            field(|f| {
                f.input_type = Some("email".into());
                f.name = Some("email".into());
                f.autocomplete = Some("email".into());
            }),
            field(|f| {
                f.input_type = Some("search".into());
                f.aria_label = Some("Search".into());
            }),
            field(|f| f.name = Some("spinner".into())),
            field(|f| f.label = Some("Shipping address".into())),
            field(|f| f.label = Some("Name on card".into())),
            FieldInfo {
                tag: "body".into(),
                ..FieldInfo::default()
            },
        ] {
            assert_eq!(sensitive_reason(&f), None, "{f:?}");
        }
    }

    #[test]
    fn key_allowlist() {
        for k in ["Enter", "Tab", "Escape", "Space", "ArrowDown"] {
            assert!(ALLOWED_KEYS.contains(&k), "{k}");
        }
        for k in ["a", "Meta+R", "Control+w", "F5", "enter", " "] {
            assert!(!ALLOWED_KEYS.contains(&k), "{k}");
        }
    }

    #[test]
    fn descriptions_are_short_and_inert() {
        let d = describe(
            "div",
            &format!("Accept\n[e9] button \"x\"\u{7}{}", "y".repeat(200)),
        );
        assert!(d.starts_with("div \"Accept[e9] button 'x'"), "{d}");
        assert!(d.chars().count() <= 80, "{d}");
        assert!(!d.chars().any(char::is_control));
        assert_eq!(describe("button", ""), "button");
    }
}
