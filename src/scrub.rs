//! Credentials in free text, such as the text of an error, a panic message
//! or a breadcrumb, replaced before the text leaves the machine.
//!
//! The scrubber knows three shapes:
//!
//! - the userinfo of a URL: `postgres://app:hunter2@db/shop`;
//! - the value of `name=value` and `name: value`, bare or in quotes, when the
//!   name is that of a credential: `token=abc`, `"password": "hunter2"`,
//!   `Authorization: Bearer abc`;
//! - the token after `Bearer` and `Basic`.
//!
//! Everything else stays as written: e-mail addresses and other personal
//! data are not looked for here. Each step reads the text once, so the time
//! it takes grows with the length of the text and no faster. Every position
//! the code cuts at is that of an ASCII byte, so no cut splits a character.

use std::borrow::Cow;

/// What a credential is replaced with.
pub(crate) const FILTERED: &str = "[Filtered]";

/// The text without the credentials the scrubber finds.
pub(crate) fn scrub_text(text: &str) -> Cow<'_, str> {
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    let userinfo = replace_userinfo(text);
    let pairs = scrub_pairs(&userinfo);
    let schemes = scrub_schemes(&pairs);
    if schemes == text {
        return Cow::Borrowed(text);
    }
    Cow::Owned(schemes.into_owned())
}

/// `text` with at most `before` characters scrubbed and the result cut to
/// `limit` characters: a text is scrubbed only up to a length well past
/// what an event keeps of it.
pub(crate) fn scrubbed(text: &str, before: usize, limit: usize) -> String {
    let start = crate::util::truncate(text, before);
    crate::util::truncate(&scrub_text(start), limit).to_string()
}

fn is_upper(c: u8) -> bool {
    c.is_ascii_uppercase()
}
fn is_lower(c: u8) -> bool {
    c.is_ascii_lowercase()
}
fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}
fn is_quote(c: u8) -> bool {
    c == b'"' || c == b'\''
}
fn is_blank(c: u8) -> bool {
    c == b' ' || c == b'\t'
}
fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Whether `c` can be part of a name before `=` or `:`.
fn is_name_byte(c: u8) -> bool {
    is_word_byte(c) || matches!(c, b'-' | b'.' | b'~' | b'%')
}

/// Whether `c` ends a value that is not in quotes.
fn is_value_end(c: u8) -> bool {
    matches!(
        c,
        b' ' | b'\t' | b'\r' | b'\n' | b'&' | b'\'' | b'"' | b'>' | b'#' | b',' | b'}'
    )
}

fn skip_blanks(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && is_blank(s[i]) {
        i += 1;
    }
    i
}

/// The end of the value that starts at `i` and is not in quotes.
fn bare_end(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && !is_value_end(s[i]) {
        i += 1;
    }
    i
}

/// How much of a name in text is looked at, from its end: no credential has
/// a longer name.
const MAX_TEXT_NAME_LENGTH: usize = 128;

/// The names of credentials, as whole words of a name.
const SENSITIVE_WORDS: [&str; 30] = [
    "auth",
    "authorization",
    "token",
    "secret",
    "secretkey",
    "password",
    "passwd",
    "pwd",
    "csrf",
    "csrftoken",
    "xsrf",
    "xsrftoken",
    "credential",
    "credentials",
    "apikey",
    "accesskey",
    "privatekey",
    "subscriptionkey",
    "signature",
    "sig",
    "cookie",
    "cookies",
    "sessionid",
    "sessid",
    "sid",
    "jwt",
    "bearer",
    "otp",
    "pin",
    "ssn",
];

/// Two words that name a credential together, written with `-`, `_` or
/// nothing between them: `api_key`, `session-id`.
const SENSITIVE_PAIRS: [(&str, &str); 8] = [
    ("secret", "key"),
    ("csrf", "token"),
    ("xsrf", "token"),
    ("api", "key"),
    ("access", "key"),
    ("private", "key"),
    ("subscription", "key"),
    ("session", "id"),
];

/// Whether `name`, as written in text before `=` or `:` or as the name of a
/// header, a query parameter or a key, is the name of a credential.
/// `accessToken` and `DBPassword` are read as `access_Token` and
/// `DB_Password`. A part of a word is not enough: `author` and `max_tokens`
/// are no credentials.
pub(crate) fn is_sensitive_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let bytes = &bytes[bytes.len().saturating_sub(MAX_TEXT_NAME_LENGTH)..];
    if bytes.eq_ignore_ascii_case(b"key") {
        return true;
    }
    // words split at `-`, `_`, `.` and where a capital starts a word; the
    // separator before each word is kept to tell `api_key` from `api.key`
    let mut words: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut separator = 0u8;
    for (i, &c) in bytes.iter().enumerate() {
        if matches!(c, b'-' | b'_' | b'.') {
            words.push((separator, std::mem::take(&mut current)));
            separator = c;
            continue;
        }
        if i > 0 && is_upper(c) {
            let prev = bytes[i - 1];
            let next_lower = bytes.get(i + 1).is_some_and(|&n| is_lower(n));
            if is_lower(prev) || is_digit(prev) || (is_upper(prev) && next_lower) {
                words.push((separator, std::mem::take(&mut current)));
                separator = b'_';
            }
        }
        current.push(c.to_ascii_lowercase());
    }
    words.push((separator, current));
    for (i, (_, word)) in words.iter().enumerate() {
        if SENSITIVE_WORDS
            .iter()
            .any(|w| w.as_bytes() == word.as_slice())
        {
            return true;
        }
        if let Some((next_separator, next)) = words.get(i + 1) {
            if matches!(next_separator, b'-' | b'_')
                && SENSITIVE_PAIRS.iter().any(|(a, b)| {
                    a.as_bytes() == word.as_slice() && b.as_bytes() == next.as_slice()
                })
            {
                return true;
            }
        }
    }
    false
}

/// Replaces the userinfo of every URL in `s`, the part before `@` in the
/// authority, with `[Filtered]`.
fn replace_userinfo(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut written = 0;
    let mut i = 0;
    while i + 3 <= b.len() {
        if &b[i..i + 3] != b"://" {
            i += 1;
            continue;
        }
        let start = i + 3;
        let mut end = start;
        let mut at = None;
        while end < b.len() && !b"/?# \t\r\n\"'<>".contains(&b[end]) {
            if b[end] == b'@' {
                at = Some(end);
            }
            end += 1;
        }
        if let Some(at) = at {
            if &b[start..at] != FILTERED.as_bytes() {
                out.push_str(&s[written..start]);
                out.push_str(FILTERED);
                written = at;
            }
        }
        i = end.max(start);
    }
    if written == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[written..]);
    Cow::Owned(out)
}

/// Replaces the value of every `name=value` and `name: value` in `s` whose
/// name is that of a credential. It goes through `s` once, from name to
/// name: after a name that is no credential it goes on right behind that
/// name, so `error: token=abc` is seen as well.
fn scrub_pairs(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut written = 0;
    let mut i = 0;
    while i < b.len() {
        if !is_name_byte(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_name_byte(b[i]) {
            i += 1;
        }
        // The quote that closes a name in quotes, as in JSON, also when the
        // JSON is itself in a string: \"name\".
        let mut sep = i;
        while sep < b.len() && b[sep] == b'\\' {
            sep += 1;
        }
        let quoted_name = sep < b.len() && is_quote(b[sep]);
        if quoted_name {
            sep += 1;
        } else {
            sep = i;
        }
        sep = skip_blanks(b, sep);
        if sep >= b.len() || (b[sep] != b'=' && b[sep] != b':') {
            continue;
        }
        let colon = b[sep] == b':';
        if colon && start > 0 && (b[start - 1] == b'/' || b[start - 1] == b'\\') {
            // The last part of a path: "open /run/secrets/token: no such file".
            continue;
        }
        let name = &s[start..i];
        if !is_sensitive_name(name) {
            continue;
        }
        let value = skip_blanks(b, sep + 1);
        let auth = b"authorization";
        let header = colon
            && name.len() >= auth.len()
            && name.as_bytes()[name.len() - auth.len()..].eq_ignore_ascii_case(auth);
        // A header line: everything after the scheme is the credential.
        let line_end = header.then(|| header_line_end(b, value, start, quoted_name));
        let (from, to) = secret_span(b, value, line_end);
        if from < to && &b[from..to] != FILTERED.as_bytes() {
            out.push_str(&s[written..from]);
            out.push_str(FILTERED);
            written = to;
        }
        if to > i {
            i = to;
        }
    }
    if written == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[written..]);
    Cow::Owned(out)
}

/// Where the value of the header line that starts at `value` ends: at the
/// end of the line, or at the quote that closes a quote opened right before
/// the name of the header.
fn header_line_end(b: &[u8], value: usize, name_start: usize, quoted_name: bool) -> usize {
    let mut end = b[value..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |nl| value + nl);
    if !quoted_name && name_start > 0 && is_quote(b[name_start - 1]) {
        let quote = b[name_start - 1];
        if let Some(q) = b[value..end].iter().position(|&c| c == quote) {
            end = value + q;
        }
    }
    while end > value && (is_blank(b[end - 1]) || b[end - 1] == b'\r') {
        end -= 1;
    }
    end
}

/// The part of `b` to replace for the credential whose value starts at
/// `value`: the text inside quotes, else the text up to the next blank or
/// separator. After the name of a scheme ("Bearer abc") it is the word that
/// follows. `line_end` is the end of a header line: then the span runs up
/// to it.
fn secret_span(b: &[u8], value: usize, line_end: Option<usize>) -> (usize, usize) {
    let mut escapes = value;
    while escapes < b.len() && b[escapes] == b'\\' {
        escapes += 1;
    }
    if escapes < b.len() && is_quote(b[escapes]) && line_end.is_none() {
        let from = escapes + 1;
        if let Some(end) = closing_quote(b, from, b[escapes], escapes > value) {
            return (from, end);
        }
        return (from, bare_end(b, from));
    }
    let (mut from, mut to) = (value, bare_end(b, value));
    let next = skip_blanks(b, to);
    if next > to && is_scheme_name(&b[from..to]) {
        let more = match line_end {
            Some(line_end) => line_end > next,
            None => bare_end(b, next) > next,
        };
        if more {
            from = next;
            to = bare_end(b, next);
        }
    }
    if let Some(line_end) = line_end {
        to = line_end.max(from);
    }
    (from, to)
}

/// The index of the quote that closes a value in quotes starting at `from`.
/// In a value whose opening quote was written with a backslash, the closing
/// one is too, and the backslashes before it are no part of the value.
/// Otherwise a quote after a backslash is part of the value.
fn closing_quote(b: &[u8], from: usize, quote: u8, escaped: bool) -> Option<usize> {
    if escaped {
        let mut end = from + b[from..].iter().position(|&c| c == quote)?;
        while end > from && b[end - 1] == b'\\' {
            end -= 1;
        }
        return Some(end);
    }
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            c if c == quote => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether `word` is an Authorization scheme that a credential follows.
fn is_scheme_name(word: &[u8]) -> bool {
    [&b"bearer"[..], b"basic", b"token", b"digest"]
        .iter()
        .any(|scheme| word.eq_ignore_ascii_case(scheme))
}

/// Replaces the token after the words `Bearer` and `Basic`, in any case,
/// where they stand alone in the text.
fn scrub_schemes(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut written = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] | 0x20 != b'b' || (i > 0 && is_word_byte(b[i - 1])) {
            i += 1;
            continue;
        }
        let word = [&b"bearer"[..], b"basic"]
            .iter()
            .find(|scheme| {
                b.len() - i >= scheme.len() && b[i..i + scheme.len()].eq_ignore_ascii_case(scheme)
            })
            .map_or(0, |scheme| scheme.len());
        if word == 0 {
            i += 1;
            continue;
        }
        let from = skip_blanks(b, i + word);
        if from == i + word {
            i += 1;
            continue;
        }
        let mut to = from;
        while to < b.len() && !is_value_end(b[to]) && !matches!(b[to], b';' | b']' | b')') {
            to += 1;
        }
        if b[from..].starts_with(FILTERED.as_bytes()) {
            to = from;
        }
        if from < to {
            out.push_str(&s[written..from]);
            out.push_str(FILTERED);
            written = to;
            i = to;
        } else {
            i += 1;
        }
    }
    if written == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[written..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const F: &str = FILTERED;

    #[test]
    fn credentials_in_text_are_filtered() {
        let cases: Vec<(String, String)> = vec![
            // Bearer and Basic tokens.
            (
                "upstream said 401 for Bearer abc.def-123".into(),
                format!("upstream said 401 for Bearer {F}"),
            ),
            (
                "sent basic dXNlcjpwYXNz, got 403".into(),
                format!("sent basic {F}, got 403"),
            ),
            (
                "Authorization: Bearer abc.def".into(),
                format!("Authorization: Bearer {F}"),
            ),
            (
                "Authorization: token ghp_abc123 was denied".into(),
                format!("Authorization: token {F}"),
            ),
            (
                "Proxy-Authorization: opaque-value-1".into(),
                format!("Proxy-Authorization: {F}"),
            ),
            (
                r#"curl -H "Authorization: Bearer abc" x"#.into(),
                format!(r#"curl -H "Authorization: Bearer {F}" x"#),
            ),
            ("token: Bearer abc".into(), format!("token: Bearer {F}")),
            // URL userinfo.
            (
                "dial postgres://app:hunter2@db.internal:5432/shop failed".into(),
                format!("dial postgres://{F}@db.internal:5432/shop failed"),
            ),
            (
                "clone ssh://git@example.com/a.git, then https://x:y@h/".into(),
                format!("clone ssh://{F}@example.com/a.git, then https://{F}@h/"),
            ),
            // name=value and name: value.
            (
                "token=abc123 rejected".into(),
                format!("token={F} rejected"),
            ),
            (
                "fetch failed: token=abc123".into(),
                format!("fetch failed: token={F}"),
            ),
            (
                "password: hunter2, user: ada".into(),
                format!("password: {F}, user: ada"),
            ),
            (
                "login with password = 'two words' failed".into(),
                format!("login with password = '{F}' failed"),
            ),
            (
                r#"body {"api_key": "k-1", "plan": "pro"}"#.into(),
                format!(r#"body {{"api_key": "{F}", "plan": "pro"}}"#),
            ),
            (
                r#"body "{\"clientSecret\":\"s-1\",\"n\":1}""#.into(),
                format!(r#"body "{{\"clientSecret\":\"{F}\",\"n\":1}}""#),
            ),
            (
                r#"secret="a \"quoted\" one" next"#.into(),
                format!(r#"secret="{F}" next"#),
            ),
            (
                "DB_PASSWORD=hunter2 accessToken=abc X-Api-Key: k-2 user.otp=123456".into(),
                format!("DB_PASSWORD={F} accessToken={F} X-Api-Key: {F} user.otp={F}"),
            ),
            (
                r#"Get "https://api.example.com/v1?api_key=k-3&page=2&key=k-4": timed out"#.into(),
                format!(
                    r#"Get "https://api.example.com/v1?api_key={F}&page=2&key={F}": timed out"#
                ),
            ),
            (
                "private_key=\"-----BEGIN KEY-----\nMIIE\n-----END KEY-----\" loaded".into(),
                format!("private_key=\"{F}\" loaded"),
            ),
            (
                "password='unterminated value".into(),
                format!("password='{F} value"),
            ),
            (
                "pin=1234&ssn=078-05-1120".into(),
                format!("pin={F}&ssn={F}"),
            ),
            // non-ASCII text around a credential
            (
                "échec: token=été-1 für Bearer ünï".into(),
                format!("échec: token={F} für Bearer {F}"),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(scrub_text(&input), want, "{input}");
        }
    }

    #[test]
    fn scrubbed_text_and_what_is_no_credential_stay_as_written() {
        let already = format!("token={F} https://{F}@h/ Bearer {F}\nAuthorization: Bearer {F}");
        for input in [
            already.as_str(),
            "open /run/secrets/token: permission denied",
            "rpc error: code = Unavailable desc = connection refused",
            "exit code: 2",
            "author: Ann, authority: root, max_tokens=4096, sessions: 3, shipping=fast, spinner: on",
            "oauth2: server_error",
            "mail to ada@example.test failed at 12:34:56",
            "open /srv/app/token.txt: no such file or directory",
            "the token expired; bearers and basics; a basic",
            "token: ",
            "password=",
            "see https://example.com/a?page=2#top and //comment@here",
            "",
        ] {
            assert!(matches!(scrub_text(input), Cow::Borrowed(_)), "{input}");
        }
    }

    #[test]
    fn credential_names() {
        for name in [
            "auth",
            "authorization",
            "token",
            "secret",
            "secret_key",
            "password",
            "passwd",
            "pwd",
            "csrf",
            "csrf_token",
            "xsrf",
            "xsrf-token",
            "credential",
            "credentials",
            "api_key",
            "apikey",
            "access-key",
            "private_key",
            "subscription_key",
            "signature",
            "sig",
            "cookie",
            "cookies",
            "session_id",
            "sessionid",
            "sessid",
            "sid",
            "connect.sid",
            "jwt",
            "bearer",
            "otp",
            "pin",
            "ssn",
            "key",
            "X-Auth-Token",
            "accessToken",
            "DBPassword",
            "AWS_SECRET_ACCESS_KEY",
            "user.password",
        ] {
            assert!(is_sensitive_name(name), "{name}");
        }
        for name in [
            "author",
            "authority",
            "oauth2",
            "tokens",
            "max_tokens",
            "tokenizer",
            "sessions",
            "session",
            "code",
            "keys",
            "monkey",
            "shipping",
            "pinned",
            "passport",
            "api.key",
        ] {
            assert!(!is_sensitive_name(name), "{name}");
        }
    }

    /// Inputs made to hold up a pattern that tries again from every position.
    fn hostile_texts(size: usize) -> Vec<(&'static str, String)> {
        vec![
            ("names", "a".repeat(size)),
            ("pairs", "a:".repeat(size / 2)),
            ("sensitive pairs", "token=".repeat(size / 6)),
            ("open quotes", "token='".repeat(size / 7)),
            (
                "mixed quotes",
                format!("token='{}", "token=\"x ".repeat(size / 9)),
            ),
            ("escapes", format!("secret=\"{}", "\\".repeat(size))),
            ("authorities", "://a".repeat(size / 4)),
            ("at signs", format!("https://{}", "@".repeat(size))),
            ("schemes", "bearer ".repeat(size / 7)),
            ("scheme prefixes", "b".repeat(size)),
            ("blanks", format!("token{}=", " ".repeat(size))),
            ("camel", format!("{}=x", "aB".repeat(size / 2))),
            ("authorization", "Authorization: a\n".repeat(size / 17)),
        ]
    }

    /// The scrubber reads its input once. 100 KB takes milliseconds even in
    /// a debug build; a scan that starts over from every position takes
    /// minutes. 1 MB must take about ten times as long, not a hundred.
    #[test]
    fn scrubbing_takes_time_in_proportion_to_the_text() {
        for (size, bound) in [
            (100 * 1024, Duration::from_secs(2)),
            (1024 * 1024, Duration::from_secs(20)),
        ] {
            for (name, text) in hostile_texts(size) {
                let started = Instant::now();
                let _ = scrub_text(&text);
                let took = started.elapsed();
                assert!(took < bound, "{name}: {} bytes took {took:?}", text.len());
            }
        }
    }
}
