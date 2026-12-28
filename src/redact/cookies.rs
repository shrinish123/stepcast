//! Cookie redaction, for `Cookie` and `Set-Cookie` headers, DevTools cookie
//! objects and cookie strings in text. Every value is masked and every name
//! and `Set-Cookie` attribute kept; only values of cookies with sensitive
//! names (session, sid, token) are remembered, because other cookies churn
//! and are rarely repeated elsewhere.

use super::rules::{self, KeyContext};
use super::text::TextKind;
use super::{MASK, Redactor};

/// `Set-Cookie` attributes, which may follow a comma inside `Expires` but never start a cookie.
const ATTRIBUTES: [&str; 9] = [
    "expires",
    "max-age",
    "domain",
    "path",
    "samesite",
    "secure",
    "httponly",
    "priority",
    "partitioned",
];

impl Redactor {
    /// Masks every cookie value, keeping cookie names and `Set-Cookie`
    /// attributes. Chrome joins several `Set-Cookie` headers with newlines;
    /// some servers fold them into one line with commas
    /// (`sid=…; Path=/, token=…; Path=/`), which is split too.
    pub(super) fn redact_cookies(&mut self, header: &str, value: &str) -> String {
        if self.off {
            return value.to_string();
        }
        let set_cookie = header.eq_ignore_ascii_case("set-cookie");
        value
            .split('\n')
            .map(|line| {
                if set_cookie {
                    split_folded_set_cookie(line)
                        .into_iter()
                        .map(|cookie| self.redact_cookie_line(cookie, true))
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    self.redact_cookie_line(line, false)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One `Cookie` line (`a=1; b=2`) or one `Set-Cookie` cookie with its attributes.
    fn redact_cookie_line(&mut self, line: &str, set_cookie: bool) -> String {
        line.split(';')
            .enumerate()
            .map(|(i, part)| {
                // In Set-Cookie only the first pair is the cookie; the rest are attributes.
                let is_cookie = !set_cookie || i == 0;
                match part.split_once('=') {
                    Some((name, secret)) if is_cookie && !secret.trim().is_empty() => {
                        format!("{name}={}", self.mask_cookie_value(name.trim(), secret))
                    }
                    // A cookie without a name is all value.
                    None if is_cookie && !part.trim().is_empty() => {
                        let leading = &part[..part.len() - part.trim_start().len()];
                        self.remember_inside(part.trim(), true);
                        format!("{leading}{}", self.mask(part.trim()))
                    }
                    _ => part.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Masks one cookie value, remembering it only when the cookie's name is
    /// sensitive (session, sid, token): other cookies churn (tracking ids,
    /// signed preferences), and remembering each would push real secrets out
    /// of the memory. The secrets inside the value are remembered either way
    /// (see [`Redactor::remember_inside`]).
    pub(super) fn mask_cookie_value(&mut self, name: &str, value: &str) -> String {
        if value == MASK {
            return MASK.to_string();
        }
        if rules::is_sensitive_key(name, KeyContext::Data) {
            self.remember_inside(value, true);
            self.mask_key(name, value)
        } else {
            self.remember_inside(value, false);
            self.mask_only(value)
        }
    }

    /// Reads a value about to be masked whole as text, so that the secrets
    /// inside it (a card number, a reset token, `password=…`) are remembered
    /// and masked where they appear again (in a URL, a stylesheet), as they
    /// would be had the value not been masked whole. Nothing is counted: the
    /// value is masked once.
    ///
    /// `sensitive` says the cookie's name is: inside other cookies, which
    /// churn (tracking ids, signed preferences, JWTs), only the secrets under
    /// a password-like name are remembered, so the rest cannot push real
    /// secrets out of the memory; and a value without a separator, an
    /// escape or a tag, which could hold no such name, is not read at all.
    fn remember_inside(&mut self, value: &str, sensitive: bool) {
        if !sensitive && !may_name_a_secret(value) {
            return;
        }
        // Inside a cookie inside a cookie, the outer one's rule holds too.
        let outer = self.churning_inside;
        self.churning_inside = outer || !sensitive;
        self.holds_secret_inside(|r| {
            let _ = r.redact_text_changed(value, TextKind::Free);
        });
        self.churning_inside = outer;
    }
}

/// Whether text could hold a secret under a name: a `key=value` or
/// `key: value` pair, an XML element, or encoded JSON (percent escapes, or
/// base64 of `{"`, `{\r\n`, `{\n `, `[{"`), the only ways the text passes
/// find one by its name.
fn may_name_a_secret(value: &str) -> bool {
    value.contains(['=', ':', '<', '%', '{', '['])
        || ["eyJ", "ew0K", "ewog", "W3si"]
            .iter()
            .any(|prefix| value.contains(prefix))
}

/// Splits a `Set-Cookie` line at commas that start another cookie
/// (`, name=`), but not at the comma inside an `Expires` date.
fn split_folded_set_cookie(line: &str) -> Vec<&str> {
    let mut cookies = Vec::new();
    let mut start = 0;
    for (i, _) in line.match_indices(',') {
        let rest = line[i + 1..].trim_start();
        let name_len = rest.find(['=', ';', ',', ' ']).unwrap_or(rest.len());
        let name = &rest[..name_len];
        let starts_cookie = !name.is_empty()
            && rest[name_len..].starts_with('=')
            && !ATTRIBUTES
                .iter()
                .any(|attribute| name.eq_ignore_ascii_case(attribute));
        if starts_cookie {
            cookies.push(&line[start..i]);
            start = i + 1;
        }
    }
    cookies.push(&line[start..]);
    cookies
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_inside_cookie_values_are_remembered() {
        // Found by the review's fuzzing, minimised: the card number is masked
        // with the cookie, and must stay masked where it shows up again. It
        // is grouped as cards are printed: an ungrouped run with no card word
        // near is no card (#51).
        let mut r = Redactor::new();
        let card = "4111-1111-1111-1111";
        let out = r.redact_text(&format!("'?CoOkIe:{card}A'Pass.Word={card}"));
        assert!(!out.contains(card), "{out}");
        let url = r.redact_url(&format!("https://shop.test/pay?ref={card}"));
        assert!(!url.contains(card), "{url}");
        let css = r.redact_text(&format!(".a{{background:url(/i.png?c={card})}}"));
        assert!(!css.contains(card), "{css}");

        let mut r = Redactor::new();
        let mut headers = serde_json::json!({"Cookie": "pref=a&password=Zk3mQ9xL2pR8sV1wQ7; theme=dark"});
        r.redact_headers(&mut headers);
        assert_eq!(r.count(), 2, "each cookie counts once: {headers}");
        assert_eq!(
            r.redact_text("retry Zk3mQ9xL2pR8sV1wQ7 later"),
            "retry [redacted] later"
        );
    }

    #[test]
    fn tracking_cookies_do_not_push_secrets_out_of_the_memory() {
        // A tracking cookie's own token is masked, not remembered: thousands
        // of them would push the password out of the memory.
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("password=Tr0ub4dor&3xyz"),
            "password=[redacted]&3xyz"
        );
        // Bare, quoted, prefixed, piped, as a bearer token, after a
        // tracking id, under a token's name: inside a cookie that churns.
        let shapes: [fn(&str, u32) -> String; 9] = [
            |j, _| format!("_x={j}; theme=dark"),
            |j, _| format!("_x=\"{j}\"; theme=dark"),
            |j, _| format!("_x=v1.{j}; theme=dark"),
            |j, _| format!("_x=s%3A{j}; theme=dark"),
            |j, i| format!("_x={i}|{j}; theme=dark"),
            |j, _| format!("_x=Bearer%20{j}; theme=dark"),
            |j, i| format!("_ga=GA1.1.{i}.{j}; theme=dark"),
            // Under a name, but a token's: it churns as the cookie does.
            |j, _| format!("_x=%7B%22token%22%3A%22{j}%22%7D; theme=dark"),
            |j, _| format!("prefs=a&access_token={j}; theme=dark"),
        ];
        for i in 0..2000 {
            let jwt = format!("eyJhbGciOiJIUzI1NiJ9.eyJpZCI6{i:08}fQ.c2lnbmF0dXJl{i:08}");
            let cookie = shapes[i as usize % shapes.len()](&jwt, i);
            let mut headers = serde_json::json!({"Cookie": cookie});
            r.redact_headers(&mut headers);
            assert!(!headers.to_string().contains(&jwt));
        }
        assert_eq!(r.redact_text("login with Tr0ub4dor"), "login with [redacted]");
    }

    #[test]
    fn a_kelvin_sign_in_cookie_is_read_as_k() {
        // Only the cookie pass masks an ordinary cookie such as `theme`.
        let out = Redactor::new().redact_text("Coo\u{212A}ie: theme=dark; lang=en");
        assert_eq!(out, "Coo\u{212A}ie: theme=[redacted]; lang=[redacted]");
    }

    #[test]
    fn folded_set_cookie_lines() {
        assert_eq!(
            split_folded_set_cookie("sid=a; Path=/, token=b; Path=/"),
            vec!["sid=a; Path=/", " token=b; Path=/"]
        );
        assert_eq!(
            split_folded_set_cookie("sid=a; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Path=/"),
            vec!["sid=a; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Path=/"]
        );
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_cookies(
                "Set-Cookie",
                "sid=SECRET1; Path=/, token=SECRET2; Expires=Wed, 21 Oct 2026 07:28:00 GMT"
            ),
            "sid=[redacted]; Path=/, token=[redacted]; Expires=Wed, 21 Oct 2026 07:28:00 GMT"
        );
    }
}
