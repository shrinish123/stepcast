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

fn headers(mut value: Value) -> Value {
    Redactor::new().redact_headers(&mut value);
    value
}

// Issue #13: leaks outside the common flows.

#[test]
fn passphrases_of_several_words_after_a_password_key() {
    assert_eq!(
        text("password: correct horse battery staple"),
        "password: [redacted]"
    );
    assert_eq!(
        text("password: correct horse battery staple\nuser: sam"),
        "password: [redacted]\nuser: sam"
    );
    // The phrase ends at a word that is not one of letters, the next key or
    // a word of a sentence.
    assert_eq!(
        text("password: correct horse user: sam"),
        "password: [redacted] user: sam"
    );
    assert_eq!(
        text("password: hunter2 sent to server"),
        "password: [redacted] sent to server"
    );
    assert_eq!(text("secret: swordfish is wrong"), "secret: [redacted] is wrong");
    // Other keys keep their one-word values.
    assert_eq!(
        text("token: abc123def456 issued today"),
        "token: [redacted] issued today"
    );
}

#[test]
fn a_password_told_in_a_sentence() {
    for (input, expected) in [
        ("Your password is hunter22", "Your password is [redacted]"),
        (
            "Your new password is: p@ssw0rd!",
            "Your new password is: [redacted]!",
        ),
        ("Your passcode was 482913.", "Your passcode was [redacted]."),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    for prose in [
        "Your password is incorrect",
        "Your password was changed successfully.",
        "The password is case-sensitive",
        "Password is 10-128 characters long",
        "password is required",
    ] {
        assert_eq!(text(prose), prose);
    }
}

#[test]
fn separators_written_as_entities_or_in_full_width() {
    for input in [
        "password&#58; hunter22",
        "password&#x3a; hunter22",
        "password&colon; hunter22",
        "password&#61;hunter22",
        "password\u{FF1A}hunter22",
        "password\u{FF1D}hunter22",
    ] {
        let out = text(input);
        assert!(!out.contains("hunter22"), "{input}: {out}");
        assert!(out.starts_with("password"), "{input}: {out}");
    }
    assert_eq!(text("password&#58; hunter22"), "password&#58; [redacted]");
    // Ordinary text with them stays.
    for kept in ["time&#58; 12", "ratio\u{FF1A}1"] {
        assert_eq!(text(kept), kept);
    }
}

#[test]
fn key_value_pairs_encoded_twice_in_text() {
    let out = text("next token%253Dabc123def456 sent");
    assert!(!out.contains("abc123def456"), "{out}");
    let out = text("redirect?next=%2Fcb%3Ftoken%253Dabc123def456");
    assert!(!out.contains("abc123def456"), "{out}");
    let out = text("token%253DZx81Kq0Pw2LmNb7Vc6Xz%2526sid%253DQm9iMTIzNDU2Nzg5");
    assert!(!out.contains("Zx81Kq0Pw2LmNb7Vc6Xz"), "{out}");
    let out = text("%257B%2522password%2522%253A%2522hunter22%2522%257D");
    assert!(!out.contains("hunter22"), "{out}");
    // Ordinary runs encoded twice stay.
    for kept in ["path%252Fto%252Ffile", "q%253Dshoes%2526page%253D2"] {
        assert_eq!(text(kept), kept);
    }
}

#[test]
fn hash_routes_in_text() {
    assert_eq!(
        text("navigate #/reset/AbC123xYz789qwe"),
        "navigate #/reset/[redacted]"
    );
    assert_eq!(
        text("go to #!/cb?token=abc123def456"),
        "go to #!/cb?token=[redacted]"
    );
    for kept in ["see #/settings/profile", "issue #42", "#/users/42"] {
        assert_eq!(text(kept), kept);
    }
}

#[test]
fn okta_state_handle() {
    let out = json(json!({"stateHandle": "02aBcDeFgHiJkLmNoPqRsTuVwXyZ", "identifier": "sam"}));
    assert_eq!(out, json!({"stateHandle": MASK, "identifier": "sam"}));
    assert_eq!(
        url("https://x.okta.com/idp?stateHandle=02aBcDeFgHiJkLmNoPq&lang=en"),
        "https://x.okta.com/idp?stateHandle=[redacted]&lang=en"
    );
}

#[test]
fn aadhaar_misspelt_and_under_uid() {
    for key in ["adhaar", "adhar", "adharNumber", "adhar_no", "adhaarNo"] {
        let out = json(json!({key: "234567890123"}));
        assert_eq!(out[key], MASK, "{key}");
        assert_eq!(
            text(&format!("{key}: 2345 6789 0123")),
            format!("{key}: [redacted]")
        );
    }
    // A bare `uid` is an Aadhaar number only when it passes the Verhoeff check.
    assert_eq!(json(json!({"uid": "234567890124"})), json!({"uid": MASK}));
    assert_eq!(json(json!({"uid": 234567890124_u64})), json!({"uid": MASK}));
    assert_eq!(text("uid: 2345 6789 0124"), "uid: [redacted]");
    for kept in [
        json!({"uid": "234567890123"}),
        json!({"uid": "134567890124"}),
        json!({"uid": "abc123"}),
        json!({"uid": 12345}),
        json!({"uid": "u_8f3a9c2e"}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
}

#[test]
fn bank_account_numbers_by_other_names() {
    for key in [
        "accountNum",
        "acctNum",
        "ac_no",
        "bank_ac_no",
        "acNo",
        "beneficiaryAcNumber",
    ] {
        let out = json(json!({key: "50100123456789"}));
        assert_eq!(out[key], MASK, "{key}");
        assert_eq!(
            text(&format!("{key}=50100123456789")),
            format!("{key}=[redacted]")
        );
    }
    // A plain `account` is an account number beside an IFSC.
    assert_eq!(
        json(json!({"account": "50100123456789", "ifsc": "HDFC0001234"})),
        json!({"account": MASK, "ifsc": "HDFC0001234"})
    );
    assert_eq!(
        json(json!({"acc": 50100123456789_u64, "ifscCode": "HDFC0001234"})),
        json!({"acc": MASK, "ifscCode": "HDFC0001234"})
    );
    for kept in [
        json!({"account": "Savings", "ifsc": "HDFC0001234"}),
        json!({"account": "50100123456789"}),
        json!({"macNo": "001122334455"}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
}

#[test]
fn driving_licence_numbers() {
    for key in ["dl_number", "dlNo", "dl_no", "dlNumber"] {
        let out = json(json!({key: "MH1420110062821"}));
        assert_eq!(out[key], MASK, "{key}");
        assert_eq!(
            text(&format!("{key}: MH1420110062821")),
            format!("{key}: [redacted]")
        );
    }
    let kept = json!({"modelNo": "X200", "downloadCount": 3});
    assert_eq!(json(kept.clone()), kept);
}

#[test]
fn phonepe_x_verify_header() {
    let out = headers(json!({
        "X-VERIFY": "d2a4e1b3c5f60718293a4b5c6d7e8f9012345678abcdef0123456789abcdef01###1",
        "X-MERCHANT-ID": "M1"
    }));
    assert_eq!(out, json!({"X-VERIFY": MASK, "X-MERCHANT-ID": "M1"}));
}

#[test]
fn shaped_secrets_in_console_object_previews() {
    let out = console(
        json!([{"type": "object", "preview": {"type": "object", "properties": [
            {"name": "pan", "type": "string", "value": "ABCDE1234F"},
            {"name": "vid", "type": "string", "value": "9123456789012345"},
            {"name": "card", "type": "string", "value": "4111 1111 1111 1111"},
            {"name": "panel", "type": "string", "value": "left"},
            {"name": "vid", "type": "string", "value": "dQw4w9WgXcQ"}
        ]}}]),
    );
    let properties = &out["args"][0]["preview"]["properties"];
    assert_eq!(properties[0]["value"], MASK);
    assert_eq!(properties[1]["value"], MASK);
    assert_eq!(properties[2]["value"], MASK);
    assert_eq!(properties[3]["value"], "left");
    assert_eq!(properties[4]["value"], "dQw4w9WgXcQ");
    assert_eq!(properties[0]["name"], "pan");
}

#[test]
fn one_time_codes_in_json_inside_console_text() {
    let out = console(json!([string_arg(
        r#"verify {"phone":"+919876543210","code":"482913"}"#
    )]));
    assert!(!out.to_string().contains("482913"), "{out}");
    assert_eq!(
        text(r#"verify {"phone":"+919876543210","code":"482913"} sent"#),
        r#"verify {"phone":"+919876543210","code":"[redacted]"} sent"#
    );
    assert_eq!(
        text(r#"POST {"email": "sam@x.in", "code": 482913}"#),
        r#"POST {"email": "sam@x.in", "code": [redacted]}"#
    );
    // Codes that are not one-time codes stay, as in parsed JSON.
    for kept in [
        r#"failed {"code":404,"message":"Not found"}"#,
        r#"got {"phone":"+919876543210","code":"IN"}"#,
        r#"verify {"code":"482913"}"#,
    ] {
        assert_eq!(text(kept), kept);
    }
}

// Issue #14: over-redaction.

#[test]
fn a_sentence_after_a_password_key() {
    for prose in [
        "password: This field is required.",
        "Invalid password: Your password must have a digit",
    ] {
        assert_eq!(text(prose), prose);
    }
    // A sentence word alone is still the value.
    assert_eq!(text("password: this"), "password: [redacted]");
}

#[test]
fn tokenizer_output_labels_and_form_errors() {
    for kept in [
        json!({"tokens": ["Hello", "world", ",", "▁the", "##ing"]}),
        json!({"login": {"password": "Password", "confirmPassword": "Confirm password"}}),
        json!({"fields": {"password": {"error": "Too short"}}}),
        json!({"errors": {"password": {"type": "minLength", "message": "Too short"}}}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
    assert_eq!(
        text("auth.login.password: Password"),
        "auth.login.password: Password"
    );
    // Secrets stay masked.
    for (input, expected) in [
        (
            json!({"tokens": ["fcm:APA91bHun4MxP5egoKMwt2KZFBaFUH"]}),
            json!({"tokens": [MASK]}),
        ),
        (
            json!({"tokens": ["hunter22", "abc"]}),
            json!({"tokens": [MASK, MASK]}),
        ),
        (json!({"password": "password"}), json!({"password": MASK})),
        (json!({"password": "Hunter22"}), json!({"password": MASK})),
        (
            json!({"password": {"value": "Too short"}}),
            json!({"password": {"value": MASK}}),
        ),
        (
            json!({"password": {"message": "hunter22"}}),
            json!({"password": {"message": MASK}}),
        ),
    ] {
        assert_eq!(json(input.clone()), expected, "{input}");
    }
    assert_eq!(text("password: Password1"), "password: [redacted]");
}

#[test]
fn bank_codes_in_forms_and_urls() {
    assert_eq!(
        form("ifsc_code=HDFC0001234&name=x"),
        "ifsc_code=HDFC0001234&name=x"
    );
    let input = "https://bank.test/x?ifsc_code=HDFC0001234&swift_code=HDFCINBB&bic_code=HDFCINBB&routing_code=021000021&sort_code=401276";
    assert_eq!(url(input), input);
    assert_eq!(
        url("https://x.test/cb?auth_code=abc123def456&ifsc_code=HDFC0001234"),
        "https://x.test/cb?auth_code=[redacted]&ifsc_code=HDFC0001234"
    );
}

#[test]
fn session_and_auth_states() {
    for kept in ["auth: ok", "session: expired", "auth=true"] {
        assert_eq!(text(kept), kept);
    }
    assert_eq!(
        url("https://x.test/a?session=new&tab=1"),
        "https://x.test/a?session=new&tab=1"
    );
    assert_eq!(text("/a?session=new&tab=1"), "/a?session=new&tab=1");
    assert_eq!(
        json(json!({"auth": "ok", "session": "new"})),
        json!({"auth": "ok", "session": "new"})
    );
    // Session ids and credentials are still masked.
    assert_eq!(text("auth: abc123def456"), "auth: [redacted]");
    assert_eq!(
        url("https://x.test/a?session=8f3a9c2e1b&tab=1"),
        "https://x.test/a?session=[redacted]&tab=1"
    );
    assert_eq!(json(json!({"session": "okay123"})), json!({"session": MASK}));
}

// Review of #97: cases where the first version showed what main masked, and
// relaxations that showed real secrets.

#[test]
fn account_numbers_ending_in_a_word_with_an_m() {
    for key in [
        "from_account_no",
        "fromAccNo",
        "custom_acc_no",
        "platform_acct_no",
        "systemAccountNo",
        "from_ac_no",
        "fromAcNo",
        "ACNO",
    ] {
        let out = json(json!({key: "50100123456789"}));
        assert_eq!(out[key], MASK, "{key}");
        assert_eq!(
            text(&format!("{key}=50100123456789")),
            format!("{key}=[redacted]"),
            "{key}"
        );
    }
    for key in ["mac_no", "macNo", "MAC_NO"] {
        let kept = json!({key: "001122334455"});
        assert_eq!(json(kept.clone()), kept, "{key}");
    }
}

#[test]
fn a_run_encoded_twice_keeps_the_key_glued_to_it() {
    let mut r = Redactor::new();
    let out =
        r.redact_text("x %257B%2522token%2522%253A%2522abc123def456%2522%257Dsession=Zx81Kq0Pw2LmNb7Vc6Xz11");
    assert!(!out.contains("Zx81Kq0Pw2LmNb7Vc6Xz11"), "{out}");
    assert!(!out.contains("abc123def456"), "{out}");
    // The session's value is remembered, as when the run is not opened.
    assert_eq!(r.redact_text("later Zx81Kq0Pw2LmNb7Vc6Xz11"), "later [redacted]");
}

#[test]
fn a_passphrase_stops_before_a_dotted_key() {
    let out = text("password: swordfish session.token=abcd1234efgh5678");
    assert!(!out.contains("abcd1234efgh5678"), "{out}");
    assert!(!out.contains("swordfish"), "{out}");
    // A phrase read over several words also remembers its first word.
    let mut r = Redactor::new();
    assert_eq!(
        r.redact_text("password: swordfish sent to server"),
        "password: [redacted]"
    );
    assert_eq!(r.redact_text("login as swordfish"), "login as [redacted]");
}

#[test]
fn a_hash_route_keeps_the_key_glued_to_it_and_private_keys_whole() {
    let out = text("go #/ResetPassword/jd8sK2mQppin=Ida");
    assert!(!out.contains("=Ida"), "{out}");
    let out = text(
        "#/?kEY=-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----",
    );
    assert!(!out.contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"), "{out}");
}

#[test]
fn password_is_followed_by_a_key() {
    let mut r = Redactor::new();
    let out = r.redact_text("password is api_key: Zx81Kq0Pw2LmNb7Vc6Xz11");
    assert!(!out.contains("Zx81Kq0Pw2LmNb7Vc6Xz11"), "{out}");
    assert_eq!(r.redact_text("set api_key now"), "set api_key now");
    for prose in [
        "The password is 6-digit only",
        "Your password is weak/strong",
        "password is null/undefined",
        "password is (optional)",
    ] {
        assert_eq!(text(prose), prose);
    }
}

#[test]
fn secrets_under_error_and_message_fields_stay_masked() {
    for input in [
        json!({"otp": {"type": "debug", "message": "482913"}}),
        json!({"secret": {"type": "api_key", "message": "Zx81Kq0Pw2LmNb7Vc6Xz11"}}),
        json!({"secret": {"type": "api_key", "message": "correct horse battery"}}),
        json!({"session": {"error": null, "message": "Zx81Kq0Pw2LmNb7Vc6Xz11"}}),
        json!({"password": {"error": "Password 'Tr0ub4dor&3' is too common"}}),
        json!({"password": {"error": "Tr0ub4dor&3"}}),
    ] {
        let out = json(input.clone());
        for secret in ["482913", "Zx81Kq0Pw2LmNb7Vc6Xz11", "correct horse", "Tr0ub4dor&3"] {
            assert!(!out.to_string().contains(secret), "{input} -> {out}");
        }
    }
    // Messages in words are kept.
    for kept in [
        json!({"password": {"type": "minLength", "message": "Too short"}}),
        json!({"session": {"error": null, "message": "Session expired, please sign in"}}),
        json!({"password": {"errors": ["Must have a digit", "Too short"]}}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
}

#[test]
fn backup_codes_and_random_strings_under_tokens() {
    for input in [
        json!({"tokens": ["38291047", "10293847"]}),
        json!({"tokens": ["aZqLmWpRtYx", "QwErTyUiOpA"]}),
    ] {
        let out = json(input.clone());
        assert_eq!(out["tokens"], json!([MASK, MASK]), "{input}");
    }
    let kept = json!({"tokens": ["Hello", "world", "42", "##ing"]});
    assert_eq!(json(kept.clone()), kept);
}

#[test]
fn passphrases_that_start_like_a_sentence() {
    for (input, expected) in [
        ("password: Use The Force", "password: [redacted]"),
        ("password: Max Power", "password: [redacted]"),
        (
            "password=This field is required",
            "password=[redacted] field is required",
        ),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
}

#[test]
fn an_ifsc_flag_is_not_an_ifsc() {
    let kept = json!({"account": "50100123456789", "ifscVerified": true});
    assert_eq!(json(kept.clone()), kept);
    assert_eq!(
        json(json!({"account": "50100123456789", "beneficiary_ifsc": "HDFC0001234"}))["account"],
        MASK
    );
}

#[test]
fn a_value_encoded_twice_after_a_key_is_remembered() {
    let mut r = Redactor::new();
    let _ = r.redact_url("javascript:x/MToken=%252Freset%253Ftoken%253DZx81Kq0Pw2;A=<p");
    let out = r.redact_text("see %252Freset%253Ftoken%253DZx81Kq0Pw2");
    assert!(!out.contains("Zx81Kq0Pw2"), "{out}");
}

#[test]
fn passcode_is_followed_by_a_key_and_nested_error_messages() {
    let out = text("passcode is otp_code: 482913");
    assert!(!out.contains("482913"), "{out}");
    let out = json(json!({"auth": {"user": {"error": "x", "message": "Zx81Kq0Pw2LmNb7Vc6Xz"}}}));
    assert!(!out.to_string().contains("Zx81Kq0Pw2LmNb7Vc6Xz"), "{out}");
}

// Main's `off` switch (#109) covers every pass this branch added.

#[test]
fn a_redactor_that_is_off_keeps_what_the_new_passes_mask() {
    let texts = [
        "password: correct horse battery staple",
        "Your password is hunter22",
        "password&#58; hunter22",
        "password\u{FF1A}hunter22",
        "token%253Dabc123def456ghi789",
        "navigate #/reset/AbC123xYz789qwe",
        r#"verify {"phone":"+919876543210","code":"482913"}"#,
        "adhaar: 2345 6789 0123",
        "uid: 2345 6789 0124",
        "bank_ac_no=50100123456789",
        "dl_no: MH1420110062821",
    ];
    for input in texts {
        let mut on = Redactor::new();
        assert_ne!(on.redact_text(input), input, "on: {input}");
        let mut off = Redactor::off();
        assert_eq!(off.redact_text(input), input);
        assert_eq!(
            off.redact_url(&format!("https://x.test/?q={input}")),
            format!("https://x.test/?q={input}")
        );
        assert_eq!(off.count(), 0, "{input}");
    }
    for value in [
        json!({"stateHandle": "02aBcDeFgHiJkLmNoPqRsTuVwXyZ"}),
        json!({"account": "50100123456789", "ifsc": "HDFC0001234"}),
        json!({"adharNumber": "234567890123", "uid": "234567890124", "dlNo": "MH1420110062821"}),
    ] {
        let mut off = Redactor::off();
        let mut kept = value.clone();
        off.redact_json(&mut kept);
        assert_eq!(kept, value);
        let mut on = value.clone();
        Redactor::new().redact_json(&mut on);
        assert_ne!(on, value);
    }
    let mut off = Redactor::off();
    let mut h = json!({"X-VERIFY": "d2a4e1b3c5f60718293a4b5c6d7e8f9012345678abcdef0123456789abcdef01###1"});
    let before = h.clone();
    off.redact_headers(&mut h);
    assert_eq!(h, before);
    let mut params = json!({"type": "log", "args": [{"type": "object", "preview": {"type": "object", "properties": [
        {"name": "pan", "type": "string", "value": "ABCDE1234F"}]}}, string_arg("password: correct horse battery staple")]});
    let before = params.clone();
    let _ = off.redact_cdp_event("Runtime.consoleAPICalled", &mut params);
    assert_eq!(params, before);
    assert_eq!(off.count(), 0);
}

#[test]
fn misspelt_aadhaar_in_prose_without_a_separator() {
    for (input, expected) in [
        ("Adhaar 2345 6789 0123", "Adhaar [redacted]"),
        ("adhar no 234567890123 linked", "adhar no [redacted] linked"),
        ("ADHAAR number: 2345-6789-0123", "ADHAAR number: [redacted]"),
        ("Aadhaar 2345 6789 0123", "Aadhaar [redacted]"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    for kept in ["adhaar card holder", "radhar 2345 6789 0123", "adhaar 2345"] {
        assert_eq!(text(kept), kept);
    }
}

#[test]
fn a_private_key_pasted_into_a_note() {
    let key = "0x4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318";
    for (field, value) in [
        ("note", key.to_string()),
        ("userNotes", key.trim_start_matches("0x").to_string()),
        ("memo", format!(" {key} ")),
        ("comments", key.to_uppercase().replacen("0X", "0x", 1)),
        ("description", key.to_string()),
    ] {
        let mut r = Redactor::new();
        let mut out = json!({ field: value });
        r.redact_json(&mut out);
        assert_eq!(out[field], MASK, "{field}");
        // Remembered, like any other masked value.
        assert_eq!(
            r.redact_text(&format!("key {}", value.trim())),
            "key [redacted]",
            "{field}"
        );
    }
    // Hashes keep their 64 hex digits, under their own keys or inside words.
    for kept in [
        json!({"hash": key, "sha256": key, "txHash": key, "digest": key, "id": key}),
        json!({"note": format!("tx {key} confirmed")}),
        json!({"note": &key[..65]}),
        json!({"note": format!("{key}0")}),
        json!({"keynoteTitle": key}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
    let mut off = Redactor::off();
    let mut kept = json!({"note": key});
    off.redact_json(&mut kept);
    assert_eq!(kept, json!({"note": key}));
}

#[test]
fn a_run_encoded_twice_in_a_body_that_looks_like_a_form() {
    // The form rules read what the text passes leave; a run encoded twice
    // masked before them kept them from masking the value around it.
    let mut r = Redactor::new();
    let out = r.redact_body(
        "GHP_</p>c?Yb%=%=?1/-\"XZ/Y8bX-<<'-:%257B%2522password%2522%253A%2522x%2522%257D",
        Some("text/plain"),
    );
    assert_eq!(out, "GHP_</p>c?Yb%=%=?[redacted]");
    let out = r.redact_body(
        "\"XApP-%257B%2522password%2522%253A%2522x%2522%257D#\\r\\ncc=SK_LIVE_ya29.hF_Password=pasS_word=Cookie:SECRET=\"",
        Some("text/html"),
    );
    assert!(!out.contains("SK_LIVE"), "{out}");
    assert!(!out.contains("%2522password"), "{out}");
    // Remembered from the form rules' reading, as on main.
    assert_eq!(r.redact_text("x SK_LIVE_ya29.hF_Password"), "x [redacted]");
}

// Review round 2 of #97: the label rule showed passwords main masks, and
// the label and state rules changed what was read and remembered around them.

#[test]
fn a_label_is_shown_only_among_ui_strings() {
    for input in [
        json!({"username": "admin", "password": "Password"}),
        json!({"email": "sam@x.test", "password": "Password"}),
        json!({"username": "admin", "password": "PASSWORD"}),
        json!({"client_id": "abc", "client_secret": "Secret"}),
        json!({"password": "Pass Word"}),
        json!({"passphrase": "Passphrase"}),
        json!({"user": {"username": "admin", "password": "Password"}}),
        json!({"title": "Sign in", "username": "admin", "password": "Password"}),
    ] {
        let out = json(input.clone()).to_string();
        for secret in [
            "\"Password\"",
            "\"PASSWORD\"",
            "\"Secret\"",
            "Pass Word",
            "\"Passphrase\"",
        ] {
            assert!(!out.contains(secret), "{input} -> {out}");
        }
    }
    // Masked, a label is remembered as any password.
    for (value, later) in [
        (json!({"password": "Pass Word"}), "typed Pass Word then"),
        (json!({"passphrase": "Passphrase"}), "typed Passphrase then"),
    ] {
        let mut r = Redactor::new();
        let mut v = value.clone();
        r.redact_json(&mut v);
        let out = r.redact_text(later);
        assert_ne!(out, later, "{value}");
    }
    let mut r = Redactor::new();
    assert_eq!(
        r.redact_body(
            "{\"username\":\"admin\",\"password\":\"Password\"}",
            Some("application/json")
        ),
        "{\"username\":\"admin\",\"password\":\"[redacted]\"}"
    );
    assert_eq!(
        r.redact_body(
            "username=admin&password=Password",
            Some("application/x-www-form-urlencoded")
        ),
        "username=admin&password=[redacted]"
    );
    let out = json(json!({"data": "{\"username\":\"admin\",\"password\":\"Password\"}"}));
    assert!(!out.to_string().contains("Password"), "{out}");
    let out = url("https://x.test/u?state=%7B%22user%22%3A%22sam%22%2C%22password%22%3A%22Password%22%7D");
    assert!(!out.contains("Password"), "{out}");
    // In text, only after `: ` under a path (YAML, translation files), never
    // after `=` (properties, env files) or under a quoted key.
    for (input, expected) in [
        (
            "spring.datasource.password=Password",
            "spring.datasource.password=[redacted]",
        ),
        ("app.secret=Secret", "app.secret=[redacted]"),
        ("auth.login.password: Password", "auth.login.password: Password"),
        ("db.password: Password", "db.password: Password"),
    ] {
        assert_eq!(text(input), expected, "{input}");
    }
    let out = text("login {\"user\":\"admin\",\"password\":\"Password\"}");
    assert!(!out.contains("\"Password\""), "{out}");
    let out = text("login {\"user\": \"admin\", \"password\": \"Password\"}");
    assert!(!out.contains("\"Password\""), "{out}");
    for input in ["password: \"Password\"", "pass-word: \"Password\":\"pin=1\""] {
        let out = text(input);
        assert!(!out.contains("Password\""), "{input} -> {out}");
    }
    // UI strings keep their labels.
    for kept in [
        json!({"login": {"title": "Sign in", "email": "Email", "password": "Password", "submit": "Sign in"}}),
        json!({"signup": {"password": "Password", "confirmPassword": "Confirm password", "pin": "PIN"}}),
    ] {
        assert_eq!(json(kept.clone()), kept);
    }
}

#[test]
fn labels_and_states_leave_the_rest_as_main_reads_it() {
    for (before, later) in [
        // A label shown keeps the pairs after it read, and remembered, as before.
        (
            "pass-word: \"Password\":\"pin='password': '日本BEARER api_key=0'\"",
            "later 日本BEARER api_key=0",
        ),
        // So does a state in a URL.
        (
            "token=cardNumbeR=//x.TeSt/P?api_kEy=#auth=0>:-#Z",
            "later cardNumbeR=//x.TeSt/P?api_kEy=#auth",
        ),
        (
            "token=Zx81Kq0Pw2LmNb7Vc6Xz&session=1",
            "later Zx81Kq0Pw2LmNb7Vc6Xz",
        ),
        (
            "password: Zx81Kq0Pw2LmNb7Vc6Xz,auth=ok",
            "later Zx81Kq0Pw2LmNb7Vc6Xz",
        ),
    ] {
        let mut r = Redactor::new();
        let _ = r.redact_text(before);
        let out = r.redact_text(later);
        assert!(out.contains(MASK), "{before:?} then {later:?} -> {out:?}");
    }
    // The states themselves are still shown.
    for kept in [
        "auth: ok",
        "auth=true",
        "/a?session=new&tab=1",
        "see /a?auth=ok&session=1 now",
    ] {
        assert_eq!(text(kept), kept);
    }
    assert_eq!(text("/a?session=8f3a9c2e1b&tab=1"), "/a?session=[redacted]&tab=1");
    // A value read for the secrets in it reads labels and states as secrets:
    // the value around them is masked as before.
    for (input, secret) in [
        ("https://x.test/u#t=x.otp: OTP: hunter22 %2FSE", "hunter22"),
        ("https://x.test/u#t=x.otp: OTP hunter22", "hunter22"),
        (
            "https://x.test/u?next=session=0+Zx81Kq0Pw2LmNb7Vc6Xz",
            "Zx81Kq0Pw2LmNb7Vc6Xz",
        ),
        (
            "https://x.test/u?state=auth%3Dok%20Zx81Kq0Pw2LmNb7Vc6Xz",
            "Zx81Kq0Pw2LmNb7Vc6Xz",
        ),
        (
            "https://x.test/u?msg=form.password:+Password+hunter22",
            "hunter22",
        ),
        ("https://x.test/u?q=auth.login.password%3A%20Password", "Password"),
    ] {
        let out = url(input);
        assert!(!out.contains(secret), "{input} -> {out}");
    }
}
