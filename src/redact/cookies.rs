//! Cookie redaction, for `Cookie` and `Set-Cookie` headers, DevTools cookie
//! objects and cookie strings in text. Every value is masked and every name
//! and `Set-Cookie` attribute kept; only values of cookies with sensitive
//! names (session, sid, token) are remembered, because other cookies churn
//! and are rarely repeated elsewhere.

use super::rules::{self, KeyContext};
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
                        format!("{leading}{}", self.mask(part.trim()))
                    }
                    _ => part.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Masks one cookie value, remembering it only when the cookie's name is
    /// sensitive (session, sid, token).
    pub(super) fn mask_cookie_value(&mut self, name: &str, value: &str) -> String {
        if value == MASK {
            MASK.to_string()
        } else if rules::is_sensitive_key(name, KeyContext::Data) {
            self.mask_key(name, value)
        } else {
            self.mask_only(value)
        }
    }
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
