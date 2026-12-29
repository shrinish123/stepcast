//! IP addresses that say where the person recording is: the public address
//! of the machine, as proxies and CDNs pass it on in request and response
//! headers (`X-Forwarded-For`, `X-Client-IP`, `Forwarded: for=…`) and as
//! pages send it back in query parameters (`ip=…`) and data (`"client_ip": …`).
//!
//! Only public addresses are masked. Private, loopback, link-local, shared
//! (carrier NAT), documentation and benchmark ranges, multicast and the
//! reserved ones say nothing about where someone is and help debugging
//! (which proxy hop, which local server), so they are kept.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::Range;

/// Where the public IPv4 and IPv6 addresses in `text` are, in order. An
/// IPv6 address in brackets (`[2001:4860::8888]:443`) is found without them.
pub(super) fn public_address_spans(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_hexdigit() && bytes[i] != b':' {
            i += 1;
            continue;
        }
        // A run of the bytes an address is written with: hex digits, `:`
        // and `.` (an IPv4 address, or one at the end of an IPv6 address).
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || matches!(bytes[i], b':' | b'.')) {
            i += 1;
        }
        // A sentence's full stop, and the `:` of `ip:1.2.3.4`, are no part of it.
        let mut from = start;
        let mut to = i;
        while to > from && bytes[to - 1] == b'.' {
            to -= 1;
        }
        if bytes[from] == b':' && bytes.get(from + 1) != Some(&b':') {
            from += 1;
        }
        // Part of a word (`xyz1.2.3.4`; `host-1.2.3.4` is fine), not an address.
        let glued = |at: Option<&u8>| at.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if glued(from.checked_sub(1).and_then(|at| bytes.get(at))) || glued(bytes.get(to)) {
            continue;
        }
        if let Some(len) = public_address_len(&text[from..to]) {
            spans.push(from..from + len);
        }
    }
    spans
}

/// Where the public addresses in the `for=` values of a `Forwarded` header
/// are (`for=[redacted];proto=https;by=10.1.2.3`): `by=` names a proxy and
/// `host=` the server, so only `for=` is read.
pub(super) fn forwarded_for_spans(text: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut at = 0;
    for part in text.split([',', ';']) {
        let trimmed = part.trim_start();
        let offset = at + (part.len() - trimmed.len());
        at += part.len() + 1;
        let Some((name, value)) = trimmed.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("for") {
            let start = offset + name.len() + 1;
            spans.extend(
                public_address_spans(value)
                    .into_iter()
                    .map(|s| s.start + start..s.end + start),
            );
        }
    }
    spans
}

/// Whether `text` holds a public IP address ([`public_address_spans`]).
pub(super) fn holds_public_address(text: &str) -> bool {
    // An address has a `.` or a `:` and at least seven bytes: `1.2.3.4`.
    text.len() >= 7 && text.contains(['.', ':']) && !public_address_spans(text).is_empty()
}

/// The length of the public address `run` is, whole or (for IPv4 and an
/// IPv6 address followed by `:port`) at its start; `None` when it is none.
fn public_address_len(run: &str) -> Option<usize> {
    if let Ok(v4) = run.parse::<Ipv4Addr>() {
        return is_public_v4(v4).then_some(run.len());
    }
    if run.matches(':').count() >= 2 {
        if let Ok(v6) = run.parse::<Ipv6Addr>() {
            return is_public_v6(v6).then_some(run.len());
        }
        // `2001:4860::8888:443` is ambiguous; `…]:443` was cut at the bracket.
        return None;
    }
    // `203.0.113.7:8080`: the address before its port.
    let (address, port) = run.split_once(':')?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v4 = address.parse::<Ipv4Addr>().ok()?;
    is_public_v4(v4).then_some(address.len())
}

/// Whether an IPv4 address is public: not in a range that is private,
/// loopback, link-local, shared (100.64/10), for documentation or
/// benchmarks, multicast, reserved or "this network".
fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

/// Whether an IPv6 address is public: global unicast (2000::/3) but not for
/// documentation (2001:db8::/32) or benchmarks (2001:2::/48), or an IPv4
/// address mapped into IPv6 that is public.
fn is_public_v6(address: Ipv6Addr) -> bool {
    if let Some(v4) = address.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let [first, second, third, ..] = address.segments();
    first & 0xe000 == 0x2000
        && !(first == 0x2001 && second == 0x0db8)
        && !(first == 0x2001 && second == 0x0002 && third == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<&str> {
        public_address_spans(text)
            .into_iter()
            .map(|span| &text[span])
            .collect()
    }

    #[test]
    fn forwarded_names_the_client_in_for() {
        let text =
            r#"for="[2401:4900:1c2a:8f3e::12]:80";by=49.36.17.9, For=49.36.17.201;host=1.2.3.4.nip.io"#;
        let found: Vec<&str> = forwarded_for_spans(text).into_iter().map(|s| &text[s]).collect();
        assert_eq!(found, ["2401:4900:1c2a:8f3e::12", "49.36.17.201"]);
    }

    #[test]
    fn public_addresses_are_found_and_others_kept() {
        assert_eq!(found("49.36.17.201"), ["49.36.17.201"]);
        assert_eq!(found("49.36.17.201, 10.0.0.2, 127.0.0.1"), ["49.36.17.201"]);
        assert_eq!(
            found("for=49.36.17.201;proto=https;by=10.1.2.3"),
            ["49.36.17.201"]
        );
        assert_eq!(
            found(r#"for="[2401:4900:1c2a:8f3e::12]:4711""#),
            ["2401:4900:1c2a:8f3e::12"]
        );
        assert_eq!(
            found("2401:4900:1c2a:8f3e:a1b2:c3d4:e5f6:789a"),
            ["2401:4900:1c2a:8f3e:a1b2:c3d4:e5f6:789a"]
        );
        assert_eq!(found("::ffff:49.36.17.201"), ["::ffff:49.36.17.201"]);
        assert_eq!(found("49.36.17.201:8080"), ["49.36.17.201"]);
        assert_eq!(found("1.1 49.36.17.201 (squid)"), ["49.36.17.201"]);
        assert_eq!(found("x 8.8.8.8."), ["8.8.8.8"]);
        assert_eq!(found("ip:8.8.8.8"), ["8.8.8.8"]);
        for kept in [
            "10.0.0.1",
            "172.16.4.5",
            "192.168.1.20",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "192.0.2.10",
            "198.51.100.7",
            "203.0.113.9",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
            "0.0.0.0",
            "::1",
            "::",
            "fe80::1ff:fe23:4567:890a",
            "fd12:3456:789a::1",
            "2001:db8::17",
            "ff02::1",
            "::ffff:10.1.2.3",
            // Not addresses.
            "1.2.3.4.5",
            "v1.2.3.4",
            "1.1 varnish",
            "12:30:45",
            "256.1.1.1",
            "1.2.3",
            "max-age=31536000",
            "deadbeef:cafe",
            "abc1.2.3.4",
            "xyz1.2.3.4",
        ] {
            assert!(found(kept).is_empty(), "{kept}: {:?}", found(kept));
            assert!(!holds_public_address(kept), "{kept}");
        }
    }
}
