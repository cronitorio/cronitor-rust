//! Masking of e-mail and IP addresses in text that comes from the
//! application's log output (log and `tracing` breadcrumbs, and events made
//! from log records) when `send_default_pii` is off. Exception values,
//! `capture_message` text, tags, extra and the user are not masked: the
//! application chose to send those.

use std::borrow::Cow;

#[cfg(feature = "tracing")]
use serde_json::Value;

use crate::scrub::FILTERED;
#[cfg(feature = "tracing")]
use crate::scrub::{is_sensitive_name, scrub_text};

/// The text of a log record: addresses masked unless PII is sent.
pub(crate) fn log_text(text: String, send_default_pii: bool) -> String {
    if send_default_pii {
        return text;
    }
    match mask_addresses(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(masked) => masked,
    }
}

/// A field of a log record kept in a breadcrumb: `[Filtered]` when its name
/// is that of a credential; text has its credentials filtered, and its
/// addresses masked unless PII is sent.
#[cfg(feature = "tracing")]
pub(crate) fn log_field(name: &str, value: Value, send_default_pii: bool) -> Value {
    if is_sensitive_name(name) {
        return Value::String(FILTERED.to_string());
    }
    match value {
        Value::String(text) => {
            let text = scrub_text(&text).into_owned();
            Value::String(log_text(text, send_default_pii))
        }
        other => other,
    }
}

/// `text` with its e-mail, IPv4 and IPv6 addresses replaced by `[Filtered]`.
/// Linear in the length of `text`.
pub(crate) fn mask_addresses(text: &str) -> Cow<'_, str> {
    let b = text.as_bytes();
    let mut spans = Vec::new();
    emails(b, &mut spans);
    ipv4s(b, &mut spans);
    ipv6s(b, &mut spans);
    if spans.is_empty() {
        return Cow::Borrowed(text);
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, end) in spans {
        if end <= copied {
            continue;
        }
        let start = start.max(copied);
        // spans start and end at ASCII bytes, so at character boundaries
        out.push_str(&text[copied..start]);
        if !out.ends_with(FILTERED) || start > copied {
            out.push_str(FILTERED);
        }
        copied = end;
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// `local@domain.tld`, with a top-level domain of two or more letters.
/// The scans between two `@` do not overlap, so the work is linear.
fn emails(b: &[u8], spans: &mut Vec<(usize, usize)>) {
    let local = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-');
    let domain = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-');
    for at in memchr_all(b, b'@') {
        let mut start = at;
        while start > 0 && local(b[start - 1]) {
            start -= 1;
        }
        while start < at && b[start] == b'.' {
            start += 1;
        }
        if start == at {
            continue;
        }
        let mut end = at + 1;
        while end < b.len() && domain(b[end]) {
            end += 1;
        }
        while end > at + 1 && matches!(b[end - 1], b'.' | b'-') {
            end -= 1;
        }
        let host = &b[at + 1..end];
        let Some(dot) = host.iter().rposition(|&c| c == b'.') else {
            continue;
        };
        let tld = &host[dot + 1..];
        if host.first().is_some_and(u8::is_ascii_alphanumeric)
            && tld.len() >= 2
            && tld.iter().all(u8::is_ascii_alphabetic)
        {
            spans.push((start, end));
        }
    }
}

fn memchr_all(b: &[u8], needle: u8) -> impl Iterator<Item = usize> + '_ {
    b.iter()
        .enumerate()
        .filter(move |(_, &c)| c == needle)
        .map(|(i, _)| i)
}

/// Four dotted numbers of at most 255, not inside a longer dotted number or
/// a word. Runs do not overlap, so the work is linear.
fn ipv4s(b: &[u8], spans: &mut Vec<(usize, usize)>) {
    let mut i = 0;
    while i < b.len() {
        let starts = b[i].is_ascii_digit() && (i == 0 || !(is_word(b[i - 1]) || b[i - 1] == b'.'));
        if !starts {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < b.len() && (b[end].is_ascii_digit() || b[end] == b'.') {
            end += 1;
        }
        let next = end;
        let mut trimmed = end;
        while trimmed > i && b[trimmed - 1] == b'.' {
            trimmed -= 1;
        }
        let run = &b[i..trimmed];
        let ends = next >= b.len() || !is_word(b[next]);
        let parts: Vec<&[u8]> = run.split(|&c| c == b'.').collect();
        let valid = parts.len() == 4
            && parts.iter().all(|part| {
                (1..=3).contains(&part.len())
                    && part.iter().fold(0u32, |n, &d| n * 10 + u32::from(d - b'0')) <= 255
            });
        if ends && valid {
            spans.push((i, trimmed));
        }
        i = next;
    }
}

/// The full eight-group form, and the `::` form when it has a group with a
/// digit or at least three groups (`fe80::1`, `::1`, but not `Dead::Beef`).
/// Runs do not overlap, so the work is linear.
fn ipv6s(b: &[u8], spans: &mut Vec<(usize, usize)>) {
    let part = |c: u8| c.is_ascii_hexdigit() || c == b':';
    let mut i = 0;
    while i < b.len() {
        let starts =
            part(b[i]) && (i == 0 || !(is_word(b[i - 1]) || matches!(b[i - 1], b':' | b'.')));
        if !starts {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < b.len() && part(b[end]) {
            end += 1;
        }
        if (end >= b.len() || !is_word(b[end])) && is_ipv6(&b[i..end]) {
            spans.push((i, end));
        }
        i = end.max(i + 1);
    }
}

fn is_ipv6(run: &[u8]) -> bool {
    if !run.contains(&b':') || run.windows(3).any(|w| w == b":::") {
        return false;
    }
    let compressed = run.windows(2).filter(|w| *w == b"::").count();
    let groups: Vec<&[u8]> = run
        .split(|&c| c == b':')
        .filter(|g| !g.is_empty())
        .collect();
    if groups.iter().any(|g| g.len() > 4) {
        return false;
    }
    match compressed {
        0 => groups.len() == 8 && run.split(|&c| c == b':').all(|g| !g.is_empty()),
        1 => {
            // a single `:` may only stand between two groups
            let inner_ok = !(run.starts_with(b":") && !run.starts_with(b"::"))
                && !(run.ends_with(b":") && !run.ends_with(b"::"));
            inner_ok
                && groups.len() <= 7
                && (groups.len() >= 3 || groups.iter().any(|g| g.iter().any(u8::is_ascii_digit)))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn masks_email_and_ip_addresses() {
        for (text, expected) in [
            (
                "mail jane.doe+x@mail.example.com now",
                "mail [Filtered] now",
            ),
            ("from 192.168.1.20:8080", "from [Filtered]:8080"),
            ("net 120.0.0.0 ok", "net [Filtered] ok"),
            (
                "v6 2001:0db8:0000:0000:0000:ff00:0042:8329 end",
                "v6 [Filtered] end",
            ),
            ("link fe80::1 up", "link [Filtered] up"),
            ("peer 2001:db8::8a2e:370:7334.", "peer [Filtered]."),
            ("local (::1) only", "local ([Filtered]) only"),
            ("a@b.co and c@d.io", "[Filtered] and [Filtered]"),
        ] {
            assert_eq!(mask_addresses(text), expected, "{text}");
        }
    }

    #[test]
    fn leaves_look_alikes_alone() {
        for text in [
            "at 12:34:56 today",
            "Foo::Bar failed",
            "ActiveRecord::Base",
            "Dead::Beef",
            "version 1.2.3",
            "user@ is incomplete",
            "@host alone",
            "std::io::Error",
            "a::b::c",
            "v1.2.3.4.5",
            "999.1.1.1",
            "id 0x1f",
        ] {
            assert_eq!(mask_addresses(text), text, "{text}");
        }
    }

    #[test]
    fn is_linear() {
        let pieces = ["a@", "1.", "::", "f:", "@b.", "x"];
        for piece in pieces {
            let mut times = Vec::new();
            for size in [100_000, 1_000_000] {
                let text = piece.repeat(size / piece.len());
                let started = Instant::now();
                let _ = mask_addresses(&text);
                times.push(started.elapsed());
            }
            assert!(
                times[1] < times[0] * 30 + Duration::from_millis(50),
                "{piece}: {times:?}"
            );
        }
    }
}
