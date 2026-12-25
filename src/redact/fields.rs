//! Whether what is typed into a form field of the replayed page is secret,
//! told from the field's attributes by the rules extension/content/fields.js
//! uses for the steps and, in the page, for the replay.
//!
//! The extension sees more than these attributes (a field's label, a style
//! that shows dots), so a field it calls secret may look plain here; rrweb
//! has masked its value then, and the stars stay stars. What this module
//! calls secret, the extension calls secret too, so the replay never masks
//! a value whose step prints it. The word lists are a copy of fields.js's,
//! which the tests below compare.

use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// Words in a field's name, id, placeholder or label that mark it secret,
/// matched as whole words (`SECRET_WORDS` in fields.js).
const SECRET_WORDS: [&str; 33] = [
    "password",
    "passwd",
    "pass",
    "pwd",
    "passcode",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "otp",
    "totp",
    "mfa",
    "2fa",
    "pin",
    "card",
    "cardnumber",
    "cardno",
    "cardnum",
    "creditcard",
    "ccnumber",
    "ccnum",
    "cvv",
    "cvv2",
    "cvc",
    "cvc2",
    "csc",
    "cvn",
    "iban",
    "ssn",
    "acct",
    "aadhaar",
    "aadhar",
    "pan",
];

/// `SECRET_PHRASES` in fields.js, matched in the hints as they are.
const SECRET_PHRASES_SOURCE: &str = r"\bcc[\s_-]?(num|number|no)\b|api[\s_-]?key|one[\s_-]?time|(security|verification|auth|recovery)[\s_-]?code|social[\s_-]?security|access[\s_-]?key|private[\s_-]?key|seed[\s_-]?phrase";
/// `SECRET_WORD_PAIRS` in fields.js, matched in the hints' words.
const SECRET_WORD_PAIRS_SOURCE: &str =
    r"\b(account|routing) (number|num|no)\b|\bsecurity (answer|question)\b";
/// `SECRET_AUTOCOMPLETE` in fields.js: passwords, one-time codes and card details.
const SECRET_AUTOCOMPLETE_SOURCE: &str =
    r"\b(current-password|new-password|one-time-code|cc-number|cc-csc|cc-exp(-month|-year)?)\b";

static SECRET_PHRASES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("(?i){SECRET_PHRASES_SOURCE}")).expect("secret phrase pattern is valid")
});
static SECRET_WORD_PAIRS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SECRET_WORD_PAIRS_SOURCE).expect("secret word pair pattern is valid"));
static SECRET_AUTOCOMPLETE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SECRET_AUTOCOMPLETE_SOURCE).expect("autocomplete pattern is valid"));

/// The kinds of form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Input,
    Textarea,
    Select,
}

/// The attributes of a field that tell whether it is secret, as they are now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FieldHints {
    control: Control,
    input_type: String,
    name: String,
    id: String,
    placeholder: String,
    aria_label: String,
    autocomplete: String,
    maxlength: String,
    inputmode: String,
}

impl FieldHints {
    pub(super) fn new(control: Control, attributes: &Map<String, Value>) -> Self {
        let mut hints = Self {
            control,
            input_type: String::new(),
            name: String::new(),
            id: String::new(),
            placeholder: String::new(),
            aria_label: String::new(),
            autocomplete: String::new(),
            maxlength: String::new(),
            inputmode: String::new(),
        };
        hints.update(attributes);
        hints
    }

    /// Takes in changed attributes; `null` removes one.
    pub(super) fn update(&mut self, attributes: &Map<String, Value>) {
        for (name, value) in attributes {
            let slot = match name.to_ascii_lowercase().as_str() {
                "type" => &mut self.input_type,
                "name" => &mut self.name,
                "id" => &mut self.id,
                "placeholder" => &mut self.placeholder,
                "aria-label" => &mut self.aria_label,
                "autocomplete" => &mut self.autocomplete,
                "maxlength" => &mut self.maxlength,
                "inputmode" => &mut self.inputmode,
                _ => continue,
            };
            *slot = match value {
                Value::String(text) => text.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
        }
    }

    /// An `<input>`'s type as the page reads it (`el.type`): `text` when
    /// missing; an unknown one is not one of those looked for either way.
    fn input_type(&self) -> String {
        match self.control {
            Control::Input if self.input_type.is_empty() => "text".into(),
            Control::Input => self.input_type.to_ascii_lowercase(),
            Control::Textarea | Control::Select => String::new(),
        }
    }

    /// A hidden field, whose value is the page's (a CSRF token), never shown.
    pub(super) fn is_hidden(&self) -> bool {
        self.input_type() == "hidden"
    }

    /// Whether the attributes make the field secret, as `looksSecret` in
    /// fields.js finds it from them (it also reads the field's labels and
    /// style, which a replay does not carry).
    pub(super) fn looks_secret(&self) -> bool {
        let input_type = self.input_type();
        if input_type == "password" || SECRET_AUTOCOMPLETE.is_match(&self.autocomplete) {
            return true;
        }
        let code_box = is_zero_or_one(&self.maxlength)
            && (matches!(
                self.inputmode.trim().to_ascii_lowercase().as_str(),
                "numeric" | "decimal"
            ) || matches!(input_type.as_str(), "number" | "tel"));
        if code_box {
            return true;
        }
        // fields.js joins the name, id, placeholder, aria-label and the
        // accessible name; this is the start of that text.
        let hints = [self.name.as_str(), &self.id, &self.placeholder, &self.aria_label].join(" ");
        let split = words(&hints);
        SECRET_PHRASES.is_match(&hints)
            || SECRET_WORD_PAIRS.is_match(&split.join(" "))
            || split.iter().any(|word| SECRET_WORDS.contains(&word.as_str()))
    }
}

/// `/^\s*[01]\s*$/`, as fields.js reads a `maxlength`.
fn is_zero_or_one(text: &str) -> bool {
    matches!(text.trim(), "0" | "1")
}

/// The hints in lowercase words: camelCase split, then cut at everything but
/// ASCII letters and digits, as `words` in fields.js does.
fn words(text: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(text.len() + 8);
    let mut previous: Option<char> = None;
    for c in text.chars() {
        if previous.is_some_and(|p| p.is_ascii_lowercase()) && c.is_ascii_uppercase() {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    spaced
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIELDS_JS: &str = include_str!("../../extension/content/fields.js");

    fn input(attributes: Value) -> FieldHints {
        FieldHints::new(Control::Input, attributes.as_object().expect("an object"))
    }

    /// The text of `const NAME = ...;` in fields.js, up to the line that ends it.
    fn js_constant(name: &str) -> String {
        let start = FIELDS_JS
            .find(&format!("const {name} ="))
            .unwrap_or_else(|| panic!("const {name} in fields.js"));
        let rest = &FIELDS_JS[start..];
        let end = rest.find(";\n").expect("end of the constant");
        rest[..end].to_string()
    }

    /// The pattern of a regex literal in fields.js.
    fn js_regex(name: &str) -> String {
        let constant = js_constant(name);
        let start = constant.find('/').expect("a regex literal") + 1;
        let end = constant.rfind('/').expect("its end");
        constant[start..end].to_string()
    }

    #[test]
    fn the_rules_are_those_of_fields_js() {
        let constant = js_constant("SECRET_WORDS");
        let mut js: Vec<&str> = constant.split('\'').skip(1).step_by(2).collect();
        js.sort_unstable();
        js.dedup();
        let mut here = SECRET_WORDS.to_vec();
        here.sort_unstable();
        here.dedup();
        assert_eq!(here, js);
        assert_eq!(js_regex("SECRET_PHRASES"), SECRET_PHRASES_SOURCE);
        assert!(
            js_constant("SECRET_PHRASES").ends_with("/i"),
            "matched ignoring case"
        );
        assert_eq!(js_regex("SECRET_WORD_PAIRS"), SECRET_WORD_PAIRS_SOURCE);
        assert_eq!(js_regex("SECRET_AUTOCOMPLETE"), SECRET_AUTOCOMPLETE_SOURCE);
    }

    #[test]
    fn secret_fields_are_found_by_their_attributes() {
        for attributes in [
            json!({"type": "password"}),
            json!({"type": "PASSWORD"}),
            json!({"name": "cvv2"}),
            json!({"id": "cvc2"}),
            json!({"name": "creditCardNumber"}),
            json!({"name": "cardNo"}),
            json!({"placeholder": "API key"}),
            json!({"aria-label": "Verification code"}),
            json!({"name": "account_number"}),
            json!({"autocomplete": "one-time-code"}),
            json!({"autocomplete": "cc-exp-month"}),
            json!({"maxlength": "1", "inputmode": "numeric"}),
            json!({"maxlength": 1, "type": "tel"}),
        ] {
            assert!(input(attributes.clone()).looks_secret(), "{attributes}");
        }
    }

    #[test]
    fn plain_fields_are_not_secret() {
        for attributes in [
            json!({"type": "search", "name": "q"}),
            json!({"name": "shipping"}),
            json!({"name": "spinner"}),
            json!({"name": "company"}),
            json!({"maxlength": "1"}),
            json!({"maxlength": "1", "inputmode": "text"}),
            json!({"maxlength": "10", "inputmode": "numeric"}),
            // Case counts in an autocomplete token, as in fields.js.
            json!({"autocomplete": "email"}),
            json!({}),
        ] {
            assert!(!input(attributes.clone()).looks_secret(), "{attributes}");
        }
        let textarea = FieldHints::new(
            Control::Textarea,
            json!({"type": "password"}).as_object().unwrap(),
        );
        assert!(!textarea.looks_secret(), "a textarea has no type");
    }

    #[test]
    fn changed_attributes_are_taken_in() {
        let mut hints = input(json!({"name": "q"}));
        assert!(!hints.looks_secret());
        hints.update(json!({"type": "password"}).as_object().unwrap());
        assert!(hints.looks_secret());
        hints.update(json!({"type": null}).as_object().unwrap());
        assert!(!hints.looks_secret());
        assert!(input(json!({"type": "hidden"})).is_hidden());
        assert!(!input(json!({})).is_hidden());
    }

    #[test]
    fn words_split_as_in_fields_js() {
        assert_eq!(words("creditCardNumber"), ["credit", "card", "number"]);
        assert_eq!(words("cc-num  2FA_code"), ["cc", "num", "2fa", "code"]);
        assert_eq!(words("passé"), ["pass"]);
    }
}
