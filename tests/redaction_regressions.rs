//! Regression tests for leaks, crashes and over-redaction found in review,
//! one test per finding, with the reviewers' own inputs.

use serde_json::{Value, json};
use stepcast::redact::{MASK, Redactor};

fn text(input: &str) -> String {
    Redactor::new().redact_text(input)
}

fn url(input: &str) -> String {
    Redactor::new().redact_url(input)
}

fn json(mut value: Value) -> Value {
    Redactor::new().redact_json(&mut value);
    value
}

fn console(args: Value) -> Value {
    let mut params = json!({"type": "log", "args": args});
    let _ = Redactor::new().redact_cdp_event("Runtime.consoleAPICalled", &mut params);
    params
}

fn string_arg(value: &str) -> Value {
    json!({"type": "string", "value": value})
}

/// Multipart nested in multipart, `levels` deep, around `password=hunter22`.
fn nested_multipart(levels: usize) -> String {
    let mut open = String::new();
    let mut close = String::new();
    for k in 0..levels {
        open.push_str(&format!(
            "--x{k}y\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\n"
        ));
        close = format!("\r\n--x{k}y--{close}");
    }
    format!("{open}password=hunter22{close}")
}

#[test]
fn m1_deeply_nested_multipart_neither_overflows_nor_leaks() {
    // 16,000 levels (about 1 MB) aborted the host; run on a small stack.
    let worker = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            for levels in [1, 3, 4, 5, 16_000] {
                let body = nested_multipart(levels);
                let out = Redactor::new().redact_body(&body, Some("multipart/form-data; boundary=x0y"));
                assert!(!out.contains("hunter22"), "{levels} levels leaked");
            }
        })
        .expect("thread starts");
    worker.join().expect("no stack overflow");
    // A shallow nested part is still redacted field by field.
    let out = Redactor::new().redact_body(&nested_multipart(2), Some("multipart/form-data; boundary=x0y"));
    assert!(out.contains("password=[redacted]"), "{out}");
}

#[test]
fn m3_urls_with_an_at_sign_after_the_authority() {
    for (input, expected) in [
        (
            "http://[::1]:8080/cb?email=a@b.c&token=abc123def456",
            "http://[::1]:8080/cb?email=a@b.c&token=[redacted]",
        ),
        ("http://[::1]:5173/@vite/client", "http://[::1]:5173/@vite/client"),
        (
            "http://[2001:db8::1]/login?user=a@b.c&password=hunter22",
            "http://[2001:db8::1]/login?user=a@b.c&password=[redacted]",
        ),
        (
            "http://[::1]:3000/verify?email=a@b.c#otp=482913",
            "http://[::1]:3000/verify?email=a@b.c#otp=[redacted]",
        ),
        (
            "http://dev:xyz/cb?email=a@b.c&api_key=abcd",
            "http://dev:xyz/cb?email=a@b.c&api_key=[redacted]",
        ),
        (
            "http://[::1]:8080/login?email=sam@example.com",
            "http://[::1]:8080/login?email=sam@example.com",
        ),
        (
            "https://app.test:abc/path?email=a@b.com",
            "https://app.test:abc/path?email=a@b.com",
        ),
        (
            "https://registry.test/@scope/pkg@1.0.0/x.js",
            "https://registry.test/@scope/pkg@1.0.0/x.js",
        ),
        // Passwords that hold `/`, `#` or `?` (round 5) are still found.
        (
            "postgres://admin:wJalr/K7MDENG@db.internal:5432/app?sslmode=require",
            "postgres://admin:[redacted]@db.internal:5432/app?sslmode=require",
        ),
        (
            "redis://default:pa#ss123@cache:6379",
            "redis://default:[redacted]@cache:6379",
        ),
        (
            "amqp://user:pa?ss123@mq:5672/vhost",
            "amqp://user:[redacted]@mq:5672/vhost",
        ),
        (
            "https://user:p/ss@host/x?email=a@b.c&token=abc123def456",
            "https://user:[redacted]@host/x?email=a@b.c&token=[redacted]",
        ),
        (
            "https://user:p/ss@[::1]:8080/x",
            "https://user:[redacted]@[::1]:8080/x",
        ),
    ] {
        assert_eq!(url(input), expected, "{input}");
    }
    // Many `user:pass/x@` parts do not recurse once per `@`.
    let many = format!("https://{}h/", "a:b/x@".repeat(50_000));
    let worker = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || Redactor::new().redact_url(&many).len())
        .expect("thread starts");
    assert!(worker.join().expect("no stack overflow") > 0);
}

#[test]
fn m4_card_codes_pins_and_otps_are_not_prose() {
    for (input, expected) in [
        ("cvv: 123 entered by user", "cvv: [redacted] entered by user"),
        ("card cvc: 737 accepted", "card cvc: [redacted] accepted"),
        ("cvv=123 ok", "cvv=[redacted] ok"),
        ("csc: 123 was valid", "csc: [redacted] was valid"),
        ("pin: 123 is set", "pin: [redacted] is set"),
        ("otp: 482 sent", "otp: [redacted] sent"),
        ("password: 123 is set", "password: [redacted] is set"),
        ("otp1: 4 otp2: 8", "otp1: [redacted] otp2: [redacted]"),
        (
            "refresh_token: abcdefghijklmnopqrstuvwxyzabcdef expired",
            "refresh_token: [redacted] expired",
        ),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    // Prose after other keys, and ordinary words after these, stay readable.
    for input in [
        "[HMR] connected. session: 3 updates",
        "auth: login succeeded for sam",
        "otp: not received? resend",
        "Invalid password: must be 8 characters",
    ] {
        assert_eq!(text(input), input);
    }
}

#[test]
fn m5_grouped_aadhaar_and_card_numbers() {
    for (input, expected) in [
        (
            "card_number: 4111 1111 1111 1111 exp 12/29",
            "card_number: [redacted] exp 12/29",
        ),
        ("cardNumber=4111-1111-1111-1111", "cardNumber=[redacted]"),
        ("aadhaar=2345 6789 0123&name=x", "aadhaar=[redacted]&name=x"),
        ("aadhaar: 2345 6789 0123 verified", "aadhaar: [redacted] verified"),
        ("Aadhaar 2345 6789 0123 linked", "Aadhaar [redacted] linked"),
        ("Aadhaar No. 2345-6789-0123", "Aadhaar No. [redacted]"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    // Groups end at a word or the 19th digit.
    assert_eq!(
        text("card: 4111 1111 1111 1111 1234 5678"),
        "card: [redacted] 1234 5678"
    );
    assert_eq!(
        text("order 2345 6789 0123 shipped"),
        "order 2345 6789 0123 shipped"
    );
}

#[test]
fn m6_pan_numbers() {
    let out = json(
        json!({"pan": "ABCDE1234F", "panNo": "ABCDE1234F", "pan_no": "ABCDE1234F",
        "panCard": "ABCDE1234F", "PAN": "ABCDE1234F", "panName": "SAM", "pan_number": "ABCDE1234F",
        "panel": "settings"}),
    );
    for key in ["pan", "panNo", "pan_no", "panCard", "PAN", "pan_number"] {
        assert_eq!(out[key], MASK, "{key}");
    }
    assert_eq!(out["panName"], "SAM");
    assert_eq!(out["panel"], "settings");
    for (input, expected) in [
        ("pan: ABCDE1234F", "pan: [redacted]"),
        ("panCard=ABCDE1234F", "panCard=[redacted]"),
        ("PAN ABCDE1234F on file", "PAN [redacted] on file"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
}

#[test]
fn m7_console_arguments_after_a_secret_name() {
    for args in [
        json!([string_arg("password"), string_arg("hunter22")]),
        json!([string_arg("Password:"), string_arg("hunter22")]),
        json!([string_arg("access token:"), string_arg("q1w2e3r4t5")]),
        json!([string_arg("aadhaar"), string_arg("2345 6789 0123")]),
        json!([string_arg("password: %s"), string_arg("hunter22")]),
        json!([
            string_arg("user %s password %s"),
            string_arg("sam"),
            string_arg("hunter22")
        ]),
        json!([string_arg("Your OTP is"), {"type": "number", "value": 482913, "description": "482913"}]),
    ] {
        let out = console(args.clone()).to_string();
        for secret in ["hunter22", "q1w2e3r4t5", "2345 6789 0123", "482913"] {
            assert!(!out.contains(secret), "{args} -> {out}");
        }
    }
    let out =
        console(json!([string_arg("otp"), {"type": "number", "value": 482913, "description": "482913"}]));
    assert_eq!(
        out["args"][1],
        json!({"type": "number", "value": MASK, "description": MASK})
    );
    let out =
        console(json!([string_arg("upi pin"), {"type": "number", "value": 1234, "description": "1234"}]));
    assert_eq!(out["args"][1]["value"], MASK);
    // The format string keeps its placeholder; only the argument is masked.
    let out = console(json!([string_arg("password: %s"), string_arg("hunter22")]));
    assert_eq!(out["args"][0]["value"], "password: %s");
    // Log entries too.
    let mut params = json!({"entry": {"source": "violation", "level": "verbose", "text": "x",
        "args": [string_arg("password"), string_arg("hunter22")]}});
    let _ = Redactor::new().redact_cdp_event("Log.entryAdded", &mut params);
    assert_eq!(params["entry"]["args"][1]["value"], MASK);
    // Ordinary arguments, and a sentence that only mentions a secret, are kept.
    for args in [
        json!([string_arg("user"), string_arg("sam")]),
        json!([string_arg("debug signup sam SECRET_pw"), string_arg("kept")]),
        json!([string_arg("Loaded %d tokens"), {"type": "number", "value": 3, "description": "3"}]),
    ] {
        assert_eq!(console(args.clone())["args"], args);
    }
}

#[test]
fn s1_secrets_in_object_keys() {
    let out = json(json!({"ROOT_MUTATION": {
        "verifyOtp({\"otp\":\"482913\",\"phone\":\"+919876543210\"})": {"ok": true},
        "resetPassword({\"token\":\"abc123def456\",\"password\":\"hunter22\"})": true},
        "/api/me?access_token=abc123def456": {"data": {"n": 1}},
        "https://u:hunter22@h.test/x": 1,
        "sessions": {"sk_live_abcdefghij1234567890": {"active": true}, "sk_live_zyxwvutsrq0987654321": {"active": false}},
        "theme": "dark"}));
    let rendered = out.to_string();
    for secret in ["482913", "abc123def456", "hunter22", "sk_live_"] {
        assert!(!rendered.contains(secret), "{rendered}");
    }
    assert!(out.get("/api/me?access_token=[redacted]").is_some(), "{out}");
    // Two keys that become the same mask are both kept, in order.
    let sessions: Vec<&String> = out["sessions"].as_object().unwrap().keys().collect();
    assert_eq!(sessions, ["[redacted]", "[redacted] #2"]);
    assert_eq!(out["theme"], "dark");
}

#[test]
fn s2_urls_glued_to_escapes_and_words() {
    for (input, expected) in [
        (
            "msg=failed%0Ahttps://h.test/login?next=%2Freset%3Ftoken%3Dabc123def456",
            "msg=failed%0Ahttps://h.test/login?next=[redacted]",
        ),
        (
            "a%20https://h.test/?token=abc123def456",
            "a%20https://h.test/?token=[redacted]",
        ),
        (
            "url_https://u:hunter22x@h.test/",
            "url_https://u:[redacted]@h.test/",
        ),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
}

#[test]
fn s3_one_time_codes_and_two_word_keys() {
    let out = json(
        json!({"ChallengeResponses": {"USERNAME": "sam", "SMS_MFA_CODE": "482913",
        "EMAIL_OTP_CODE": "123456", "SOFTWARE_TOKEN_MFA_CODE": "654321"}}),
    );
    assert_eq!(
        out,
        json!({"ChallengeResponses": {"USERNAME": "sam", "SMS_MFA_CODE": MASK, "EMAIL_OTP_CODE": MASK,
            "SOFTWARE_TOKEN_MFA_CODE": MASK}})
    );
    for (input, expected) in [
        ("API Key: abcdef123456", "API Key: [redacted]"),
        ("\"api key\": \"abcdef123456\"", "\"api key\": \"[redacted]\""),
        ("Access Key: AbCd1234EfGh", "Access Key: [redacted]"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    for input in ["Sort key: name", "Primary Key: id", "keydown key: Enter"] {
        assert_eq!(text(input), input);
    }
}

#[test]
fn s4_seed_phrases_and_passphrases() {
    for (input, expected) in [
        (
            "mnemonic=abandon ability able about above absent absorb abstract absurd abuse access accident",
            "mnemonic=[redacted]",
        ),
        (
            "seed_phrase: abandon ability able about above absent absorb abstract\nnext line",
            "seed_phrase: [redacted]\nnext line",
        ),
        (
            "passphrase: correct horse battery staple",
            "passphrase: [redacted]",
        ),
        (
            "recovery phrase: x y z, done",
            "recovery phrase: [redacted], done",
        ),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    let out = json(json!({"mnemonic": "abandon ability able", "seedPhrase": "abandon ability"}));
    assert_eq!(out, json!({"mnemonic": MASK, "seedPhrase": MASK}));
}

#[test]
fn s5_encrypted_json_web_tokens() {
    let jwe = "eyJhbGciOiJkaXIiLCJlbmMiOiJBMjU2R0NNIn0..Xy7kP2qWm9Lz_abc.QWERTYuiop1234567890asdfghJKLzxcvbnm-_QWERTYuiop.Abc123Def456Ghi789";
    assert_eq!(
        text(&format!("session cookie value {jwe}")),
        "session cookie value [redacted]"
    );
    assert_eq!(
        url(&format!("https://app.test/x?t={jwe}")),
        "https://app.test/x?t=[redacted]"
    );
    assert_eq!(
        text("eyJhbGciOiJSU0EtT0FFUCJ9.abcdefghijk.lmnopqrstuv.wxyzABCDEFG.HIJKLMNOPQR"),
        MASK
    );
}

#[test]
fn s6_cookie_pairs_only_in_cookie_contexts() {
    for input in [
        "status=200; duration=35ms; cache=hit",
        "width=1280; height=720",
        "width=device-width; initial-scale=1",
        "charset=utf-8; boundary=abc",
        "camera=(); microphone=()",
    ] {
        assert_eq!(text(input), input);
    }
    // Real cookie strings are still masked whole.
    assert_eq!(
        text("_ga=GA1.1.123; theme=dark"),
        "_ga=[redacted]; theme=[redacted]"
    );
    assert_eq!(
        text("prefs=abc123def456ghi; lang=en"),
        "prefs=[redacted]; lang=[redacted]"
    );
    let mut headers = json!({"alt-svc": "h3=\":443\"; ma=86400", "keep-alive": "timeout=5; max=100",
        "x-ratelimit": "limit=100; remaining=99; reset=60", "x-session-token": "abc123def456"});
    Redactor::new().redact_headers(&mut headers);
    assert_eq!(
        headers,
        json!({"alt-svc": "h3=\":443\"; ma=86400", "keep-alive": "timeout=5; max=100",
            "x-ratelimit": "limit=100; remaining=99; reset=60", "x-session-token": MASK})
    );
}

#[test]
fn s7_json_hidden_in_encodings() {
    use base64::Engine;
    let standard = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let url_safe = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    let inner =
        r#"{"merchantId":"M1","password":"hunter22","card":{"number":"4111111111111111","cvv":"123"}}"#;
    assert_eq!(
        json(json!({"request": standard(inner)})),
        json!({"request": MASK})
    );
    assert_eq!(
        Redactor::new().redact_body(
            &format!("data={}&x=1", url_safe(inner)),
            Some("application/x-www-form-urlencoded")
        ),
        "data=[redacted]&x=1"
    );
    let state = url_safe(r#"{"returnTo":"/reset?token=abc123def456","nonce":"n-0S6_WzA2Mj"}"#);
    assert_eq!(
        url(&format!("https://app.test/cb?x=1&state={state}")),
        "https://app.test/cb?x=1&state=[redacted]"
    );
    assert_eq!(
        text(&format!(
            "saved session {}",
            standard(r#"{"access_token":"q1w2e3r4t5y6u7i8"}"#)
        )),
        "saved session [redacted]"
    );
    // Base64 JSON with nothing secret inside is kept.
    let plain = standard(r#"{"theme":"dark","n":1}"#);
    assert_eq!(text(&format!("prefs {plain}")), format!("prefs {plain}"));
    for (input, expected) in [
        (
            "payload=%7B%22password%22%3A%22hunter22%22%7D",
            "payload=[redacted]",
        ),
        ("body: %7B%22password%22%3A%22hunter22%22%7D", "body: [redacted]"),
        ("sent password%3Dhunter22%26user%3Dsam", "sent [redacted]"),
        (
            "Redirecting to /login?next=%2Freset%3Ftoken%3Dabc123def456",
            "Redirecting to /login?next=[redacted]",
        ),
        (
            "Open /reset-password/AbC123xYz789qwe to continue",
            "Open /reset-password/[redacted] to continue",
        ),
        (
            r#"{\u0022password\u0022:\u0022hunter22\u0022}"#,
            r#"{\u0022password\u0022:\u0022[redacted]\u0022}"#,
        ),
        (
            r#"\x22password\x22:\x22hunter22\x22"#,
            r#"\x22password\x22:\x22[redacted]\x22"#,
        ),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    assert_eq!(
        text("payload=%7B%22theme%22%3A%22dark%22%7D"),
        "payload=%7B%22theme%22%3A%22dark%22%7D"
    );
}

#[test]
fn s9_bodies_that_only_look_like_forms() {
    for (body, expected) in [
        (
            "v=1&<password>hunter22</password>",
            "v=1&<password>[redacted]</password>",
        ),
        (
            "user:sam;password:hunter22;v=2",
            "user:sam;password:[redacted];v=2",
        ),
        ("password=hunter22;user=sam", "password=[redacted];user=sam"),
        (
            "Server=db;Database=app;Uid=sam;Pwd=hunter22;",
            "Server=db;Database=app;Uid=sam;Pwd=[redacted];",
        ),
    ] {
        assert_eq!(
            Redactor::new().redact_body(body, Some("text/plain;charset=UTF-8")),
            expected,
            "{body}"
        );
    }
    assert_eq!(
        Redactor::new().redact_body(
            "user=sam;password=hunter22",
            Some("application/x-www-form-urlencoded")
        ),
        "user=sam;password=[redacted]"
    );
    // A `;` inside a value does not split it.
    assert_eq!(
        url("https://a.test/?password=ab;cd&x=1"),
        "https://a.test/?password=[redacted]&x=1"
    );
}

#[test]
fn s10_indian_banking_and_identity_keys() {
    let out = json(
        json!({"bankAccount": "1234567890", "acc_no": "1234567890", "beneficiaryAccount": "1234567890",
        "passport": "K1234567", "voterId": "ABC1234567", "drivingLicence": "KA0120110012345",
        "drivingLicense": "KA0120110012345", "vid": "9123 4567 8901 2345", "ifsc": "HDFC0001234",
        "bankAccountType": "savings"}),
    );
    for key in [
        "bankAccount",
        "acc_no",
        "beneficiaryAccount",
        "passport",
        "voterId",
        "drivingLicence",
        "drivingLicense",
        "vid",
    ] {
        assert_eq!(out[key], MASK, "{key}");
    }
    assert_eq!(out["ifsc"], "HDFC0001234");
    assert_eq!(out["bankAccountType"], "savings");
    // A `vid` that is not an Aadhaar virtual id is kept (often a video id).
    assert_eq!(json(json!({"vid": "dQw4w9WgXcQ"})), json!({"vid": "dQw4w9WgXcQ"}));
}

#[test]
fn more_token_shapes_and_command_lines() {
    for (input, expected) in [
        (
            "sk.eyJ1Ijoic2FtIiwiYSI6ImNrMTIzNDU2Nzg5In0.abcdefghijklmnopqrstuv",
            MASK,
        ),
        (
            "Bot MTIzNDU2Nzg5MDEyMzQ1Njc4.GhIjKl.abcdefghijklmnopqrstuvwxyz0123456",
            "Bot [redacted]",
        ),
        (
            "auth token 0123456789abcdef0123456789abcdef",
            "auth token [redacted]",
        ),
        (
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQOYBF0abc\n-----END PGP PRIVATE KEY BLOCK-----",
            MASK,
        ),
        (
            "curl -u sam:hunter22 https://api.test/",
            "curl -u sam:[redacted] https://api.test/",
        ),
        ("mysql -usam -phunter22 -h db", "mysql -usam -p[redacted] -h db"),
        (
            "Your OTP is 482913. Do not share it.",
            "Your OTP is [redacted]. Do not share it.",
        ),
        ("Enter UPI PIN 123456 to pay", "Enter UPI PIN [redacted] to pay"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    // Lookalikes stay readable.
    for input in [
        "Bot protection enabled",
        "Bangalore PIN 560001",
        "docker run -u 1000:1000 img",
        "git push -u origin main",
    ] {
        assert_eq!(text(input), input);
    }
}

#[test]
fn over_redaction_nits() {
    // JSON Schema of a sensitive field, LLM log probabilities, login state.
    let schema = json!({"tools": [{"name": "login", "input_schema": {"type": "object", "properties": {
        "password": {"type": "string", "description": "The user's password", "minLength": 8},
        "token": {"type": "string", "format": "jwt", "example": "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl"}},
        "required": ["password"]}}]});
    let out = json(schema.clone());
    let properties = &out["tools"][0]["input_schema"]["properties"];
    assert_eq!(
        properties["password"],
        schema["tools"][0]["input_schema"]["properties"]["password"]
    );
    assert_eq!(properties["token"]["format"], "jwt");
    assert_eq!(properties["token"]["example"], MASK);
    // A settings entry that only looks like a schema is still masked.
    assert_eq!(
        json(json!({"password": {"type": "string", "value": "hunter22"}})),
        json!({"password": {"type": "string", "value": MASK}})
    );
    let logprobs = json!({"logprobs": {"content": [{"token": "Hello", "logprob": -0.1,
        "top_logprobs": [{"token": "Hi", "logprob": -2.0}]}]}});
    assert_eq!(json(logprobs.clone()), logprobs);
    let auth = json!({"auth": {"status": "authenticated", "provider": "google", "user": {"name": "Sam"}}});
    assert_eq!(json(auth.clone()), auth);
    assert_eq!(
        json(json!({"auth": {"username": "sam", "password": "hunter22", "key": "abc"}})),
        json!({"auth": {"username": "sam", "password": MASK, "key": MASK}})
    );
    // Google Analytics' session start, the working directory, YAML lists.
    let ga = "https://region1.google-analytics.com/g/collect?v=2&sid=1735000000&sct=3";
    assert_eq!(url(ga), ga);
    assert_eq!(
        url("https://a.test/?sid=abc123def456"),
        "https://a.test/?sid=[redacted]"
    );
    assert_eq!(text("pwd: /home/sam/project"), "pwd: /home/sam/project");
    assert_eq!(text("pwd: hunter22"), "pwd: [redacted]");
    assert_eq!(
        text("secrets:\n  - abc123def456\n  - ghi789jkl012\nother: 1"),
        "secrets:\n  - [redacted]\n  - [redacted]\nother: 1"
    );
    // Multipart in any case, without a content type.
    let body = "--b\r\ncontent-disposition: form-data; name=\"password\"\r\n\r\nhunter22\r\n--b--\r\n";
    assert!(!Redactor::new().redact_body(body, None).contains("hunter22"));
    // Header values in an array.
    let mut headers = json!({"Authorization": ["Bearer abcdefghijklmnop"], "Accept": ["*/*"]});
    Redactor::new().redact_headers(&mut headers);
    assert_eq!(
        headers,
        json!({"Authorization": ["Bearer [redacted]"], "Accept": ["*/*"]})
    );
}

#[test]
fn cookie_lists_keep_their_attributes_through_the_general_pass() {
    let mut r = Redactor::new();
    let mut received = json!({"requestId": "1", "headers": {"set-cookie": "sid=abc123"},
        "blockedCookies": [{"blockedReasons": ["SameSiteLax"], "cookieLine": "sid=abc123def456; SameSite=Lax; Path=/",
            "cookie": {"name": "sid", "value": "abc123def456", "domain": "a.test", "path": "/"}}]});
    let _ = r.redact_cdp_event("Network.responseReceivedExtraInfo", &mut received);
    assert_eq!(
        received["blockedCookies"][0]["cookieLine"],
        "sid=[redacted]; SameSite=Lax; Path=/"
    );
    assert_eq!(r.count(), 3, "one per masked value: {received}");
}

#[test]
fn relative_urls_in_escaped_json_keep_their_escapes() {
    assert_eq!(
        text(r#"payload {\"next\":\"/cb?code=abc123\",\"n\":1}"#),
        r#"payload {\"next\":\"/cb?code=[redacted]\",\"n\":1}"#
    );
}

fn form(input: &str) -> String {
    Redactor::new().redact_body(input, Some("application/x-www-form-urlencoded"))
}

fn multipart_field(name: &str, value: &str) -> String {
    format!("--b\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n--b--\r\n")
}

#[test]
fn shaped_secrets_in_forms_queries_and_multipart() {
    for (input, expected) in [
        (
            "name=Sam&pan=ABCDE1234F&dob=1990-01-01",
            "name=Sam&pan=[redacted]&dob=1990-01-01",
        ),
        ("PAN=ABCDE1234F", "PAN=[redacted]"),
        (
            "number=4111111111111111&cvc=123",
            "number=[redacted]&cvc=[redacted]",
        ),
        ("card=4111111111111111", "card=[redacted]"),
        ("cc=4111111111111111", "cc=[redacted]"),
        ("vid=9134567890123456", "vid=[redacted]"),
        // Ordinary fields under the same keys stay readable.
        ("number=3&page=2", "number=3&page=2"),
        ("pan=left&vid=abc123", "pan=left&vid=abc123"),
    ] {
        assert_eq!(form(input), expected, "{input}");
    }
    assert_eq!(
        url("https://api.test/verify-pan?pan=ABCDE1234F&consent=Y"),
        "https://api.test/verify-pan?pan=[redacted]&consent=Y"
    );
    assert_eq!(
        url("https://api.test/list?number=3&page=2"),
        "https://api.test/list?number=3&page=2"
    );
    let multipart = Some("multipart/form-data; boundary=b");
    for (name, value) in [("pan", "ABCDE1234F"), ("number", "4111111111111111")] {
        let out = Redactor::new().redact_body(&multipart_field(name, value), multipart);
        assert_eq!(out, multipart_field(name, MASK), "{name}");
    }
    let out = Redactor::new().redact_body(&multipart_field("number", "3"), multipart);
    assert_eq!(out, multipart_field("number", "3"));
}

#[test]
fn paytm_card_info_with_pipes() {
    let out = json(json!({"paymentMode": "CREDIT_CARD", "cardInfo": "|4111111111111111|123|122032"}));
    assert_eq!(out, json!({"paymentMode": "CREDIT_CARD", "cardInfo": MASK}));
    assert_eq!(
        form("paymentMode=CREDIT_CARD&cardInfo=%7C4111111111111111%7C123%7C122032"),
        "paymentMode=CREDIT_CARD&cardInfo=[redacted]"
    );
    // Pipes without a card number in them are not a card.
    let out = json(json!({"cardInfo": "|VISA|credit|"}));
    assert_eq!(out["cardInfo"], "|VISA|credit|");
}

#[test]
fn one_time_codes_next_to_a_phone_session() {
    let out = json(json!({"sessionInfo": "AJOnW4R6xYzAbCdEfGhIjKlMnOp", "code": "482913"}));
    assert_eq!(out, json!({"sessionInfo": MASK, "code": MASK}));
    for input in [
        json!({"phoneNumber": "+919876543210", "code": "482913"}),
        json!({"email": "sam@x.in", "code": "482913"}),
        json!({"method_id": "phone-number-test-x", "code": 482913}),
        json!({"verificationId": "abc", "code": "4829"}),
    ] {
        let out = json(input.clone());
        assert_eq!(out["code"], MASK, "{input}");
        assert!(!out.to_string().contains("482913"), "{out}");
    }
    // Codes that are not one-time codes stay as they are.
    for input in [
        json!({"code": "US"}),
        json!({"code": 404, "message": "Not found"}),
        json!({"code": "482913"}),
        json!({"phone": "+919876543210", "code": "IN"}),
        json!({"email": "sam@x.in", "code": 12}),
    ] {
        assert_eq!(json(input.clone()), input, "{input}");
    }
}

#[test]
fn a_memory_cache_event_is_redacted_like_any_other() {
    // Chrome sends the request's ID only; anything else it came to carry is
    // still covered before the event is saved.
    let mut params =
        json!({"requestId": "1000.2", "url": "https://app.test/a?access_token=hunter22hunter22"});
    let _ = Redactor::new().redact_cdp_event("Network.requestServedFromCache", &mut params);
    assert_eq!(params["requestId"], "1000.2");
    assert!(!params.to_string().contains("hunter22"), "{params}");
}

#[test]
fn worker_console_copied_into_log_entries() {
    // Chrome copies a dedicated worker's `console.log('password', pw)` into
    // the page's `Log.entryAdded` as one text, its arguments joined by spaces.
    let log = |text: &str| {
        let mut params = json!({"entry": {"source": "worker", "level": "info", "text": text,
            "url": "http://127.0.0.1:8000/frames/worker.js", "workerId": "FE814BE6C39669ED9B5ABC99EC90106E"}});
        let _ = Redactor::new().redact_cdp_event("Log.entryAdded", &mut params);
        params["entry"]["text"].as_str().unwrap().to_string()
    };
    for text in [
        "password SECRET_WORKER_CONSOLE_7f3a9c21",
        "token: SECRET_WORKER_CONSOLE_7f3a9c21",
        "api_key= SECRET_WORKER_CONSOLE_7f3a9c21",
        "user ana password SECRET_WORKER_CONSOLE_7f3a9c21 ok",
        "password: %s SECRET_WORKER_CONSOLE_7f3a9c21",
    ] {
        let out = log(text);
        assert!(!out.contains("SECRET"), "{text} => {out}");
        assert!(out.contains(MASK), "{out}");
    }
    assert_eq!(log("password reset email sent"), "password reset email sent");
}

/// #105: the worker console text shapes main showed, each masked, and the
/// prose beside them that stays shown.
#[test]
fn worker_console_shapes_from_issue_105() {
    let log = |text: &str| {
        let mut params = json!({"entry": {"source": "worker", "level": "info", "text": text,
            "url": "http://127.0.0.1:8000/frames/worker.js", "workerId": "FE814BE6C39669ED9B5ABC99EC90106E"}});
        let _ = Redactor::new().redact_cdp_event("Log.entryAdded", &mut params);
        params["entry"]["text"].as_str().unwrap().to_string()
    };
    let seed = "seed abandon ability able about above absent absorb abstract absurd abuse access accident";
    for (text, secret) in [
        ("password !@#$%12^&*( rejected", "12^"),
        ("password **12** was wrong", "**12**"),
        ("password ##99## failed again", "##99##"),
        ("token refreshed abc123def456", "abc123def456"),
        ("otp sent: 482913", "482913"),
        ("user %s logged in with password %s ana hunter2", "hunter2"),
        ("creds ana hunter2", "hunter2"),
        ("basic YW5hOmh1bnRlcjI=", "YW5h"),
        ("password,hunter2", "hunter2"),
        ("code 482913", "482913"),
        (seed, "abandon"),
    ] {
        let out = log(text);
        assert!(!out.contains(secret), "{text} => {out}");
        assert!(out.contains(MASK), "{out}");
    }
    for text in [
        "wrong password 3 times",
        "token refreshed in 250ms",
        "otp sent to ana",
        "creds for ana",
        "basic auth enabled",
        "password,email,name",
        "exit code 1234",
        "seed data loaded",
    ] {
        assert_eq!(log(text), text);
    }
}

/// Review of #129: ordinary log lines (auth libraries, the AWS SDK, Prisma,
/// Socket.IO and WebSocket close codes, Next.js, seeding) that main keeps
/// are kept, in a worker's console text and in a page's console call.
#[test]
fn ordinary_worker_lines_from_review_129_are_kept() {
    for line in include_str!("fixtures/worker_ordinary_lines.txt").lines() {
        let mut params = json!({"entry": {"source": "worker", "level": "info", "text": line}});
        let mut redactor = Redactor::new();
        let _ = redactor.redact_cdp_event("Log.entryAdded", &mut params);
        assert_eq!(params["entry"]["text"], line);
        assert_eq!(redactor.count(), 0, "{line}");
        let out = console(json!([string_arg(line)]));
        assert_eq!(out["args"][0]["value"], line);
    }
}

/// Review of #129: the shapes masked in a worker's console text, in a page's
/// console call, where each argument is exactly one value.
#[test]
fn page_console_shapes_from_review_129() {
    let call = |args: &[Value]| {
        let args: Vec<Value> = args
            .iter()
            .map(|arg| match arg {
                Value::String(text) => string_arg(text),
                Value::Number(n) => json!({"type": "number", "value": n, "description": n.to_string()}),
                other => other.clone(),
            })
            .collect();
        console(Value::Array(args))
    };
    let shown = |out: &Value| -> Vec<String> {
        out["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| {
                // An object shows its description, and its preview is
                // masked with it.
                let shown = if arg.get("value").is_some() {
                    &arg["value"]
                } else {
                    &arg["description"]
                };
                if arg
                    .get("preview")
                    .is_some_and(|preview| preview.to_string().contains("hunter2"))
                {
                    return "preview shows hunter2".to_string();
                }
                shown.as_str().map_or_else(|| shown.to_string(), str::to_string)
            })
            .collect()
    };
    let seed = "abandon ability able about above absent absorb abstract absurd abuse access accident";
    for (args, masked) in [
        (
            vec![
                json!("user %s logged in with password %s"),
                json!("ana"),
                json!("hunter2"),
            ],
            vec![2],
        ),
        (
            vec![
                json!("user %o logged in with password %o"),
                json!("ana"),
                json!("hunter2"),
            ],
            vec![2],
        ),
        (
            vec![json!("logged in with password %s"), json!("hunter2")],
            vec![1],
        ),
        (
            vec![json!("password for %s is %s"), json!("ana"), json!("hunter2")],
            vec![2],
        ),
        (
            vec![json!("Password for user %s: %s"), json!("ana"), json!("hunter2")],
            vec![2],
        ),
        (
            vec![
                json!("setting password for %s to %s"),
                json!("ana"),
                json!("hunter2"),
            ],
            vec![2],
        ),
        (
            vec![json!("token for %s: %s"), json!("ana"), json!("abc123def456")],
            vec![2],
        ),
        (
            vec![json!("login %s / %s"), json!("ana"), json!("hunter2")],
            vec![2],
        ),
        (
            vec![json!("signing in %s:%s"), json!("ana"), json!("hunter2")],
            vec![2],
        ),
        (vec![json!("token refreshed %s"), json!("abc123def456")], vec![1]),
        (vec![json!("otp sent: %s"), json!(482913)], vec![1]),
        (vec![json!("otp sent:"), json!(482913)], vec![1]),
        (vec![json!("token refreshed"), json!("abc123def456")], vec![1]),
        (vec![json!("creds"), json!("ana"), json!("hunter2")], vec![1, 2]),
        (vec![json!("code"), json!("482913")], vec![1]),
        (vec![json!("seed"), json!(seed)], vec![1]),
        (vec![json!("basic"), json!("YW5hOmh1bnRlcjI=")], vec![1]),
        // Review of #129, round 2: the call is read as it came, so the
        // argument main masks after `token` does not hide the token.
        (
            vec![json!("token"), json!("refreshed"), json!("abc123def456")],
            vec![1, 2],
        ),
        (
            vec![json!("authorization:"), json!("Bearer"), json!("abc123def456")],
            vec![1, 2],
        ),
        (vec![json!("Bearer"), json!("abc123def456")], vec![1]),
        (
            vec![
                json!("user %s logged in with password %s"),
                json!({"type": "object", "className": "Object", "description": "Object",
                    "preview": {"type": "object", "description": "Object", "overflow": false,
                        "properties": [{"name": "name", "type": "string", "value": "ana"}]}}),
                json!("hunter2"),
            ],
            vec![2],
        ),
        (
            vec![
                json!("creds"),
                json!({"type": "object", "className": "Array", "description": "Array", "subtype": "array",
                    "preview": {"type": "object", "description": "Array", "overflow": false, "subtype": "array",
                        "properties": [{"name": "0", "type": "string", "value": "ana"},
                            {"name": "1", "type": "string", "value": "hunter2"}]}}),
            ],
            vec![1],
        ),
    ] {
        let out = call(&args);
        let values = shown(&out);
        for (i, value) in values.iter().enumerate() {
            if masked.contains(&i) {
                // A string, a number or an object without a preview masked
                // whole; an object's preview masked where it showed it.
                let object = args[i].get("preview").is_some();
                assert!(
                    value == MASK || (object && value != "preview shows hunter2"),
                    "{args:?} => {values:?}"
                );
            } else {
                assert_ne!(value, MASK, "{args:?} => {values:?}");
            }
        }
    }
    for args in [
        vec![json!("the user reset their password %s"), json!("failed")],
        vec![json!("token refreshed in %s"), json!("250ms")],
        vec![json!("token refreshed"), json!("250ms")],
        vec![
            json!("user %s logged in from %s"),
            json!("ana"),
            json!("10.0.0.1"),
        ],
        vec![json!("close code"), json!(1006)],
        vec![json!("creds"), json!("provider"), json!("aws_sso")],
        vec![json!("seed"), json!("data for every user")],
        vec![json!("basic"), json!("auth")],
        vec![json!("[auth] code 1006 abnormal closure")],
        vec![json!("Your code 2048 lines long")],
        vec![json!("token fetched 2001")],
        vec![json!(
            "InvalidSignatureException: Signature expired: 20261228T101500Z"
        )],
    ] {
        let out = call(&args);
        assert!(
            !shown(&out).iter().any(|value| value == MASK),
            "{args:?} => {out}"
        );
    }
}
