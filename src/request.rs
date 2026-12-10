//! Shared HTTP request normalization and PII/sensitive-field scrubbing for
//! web framework integrations.

use serde_json::{json, Map, Value};

use crate::scrub::is_sensitive_name;

const FILTERED: &str = "[Filtered]";

/// The most characters of a header, cookie or query value that are sent.
const MAX_VALUE_LENGTH: usize = 4000;

const SENSITIVE_NAME_SUBSTRINGS: [&str; 22] = [
    "token",
    "secret",
    "password",
    "passwd",
    "api-key",
    "apikey",
    "api_key",
    "private-key",
    "private_key",
    "privatekey",
    "access-key",
    "access_key",
    "accesskey",
    "authorization",
    "authentication",
    "jwt",
    "bearer",
    "session",
    "csrf",
    "xsrf",
    "signature",
    "credential",
];

const SENSITIVE_QUERY_EXACT: [&str; 5] = ["pwd", "key", "sig", "code", "otp"];

const PII_HEADERS: [&str; 12] = [
    "cookie",
    "set-cookie",
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "cf-connecting-ip",
    "true-client-ip",
    "x-client-ip",
    "x-cluster-client-ip",
    "fastly-client-ip",
    "x-original-forwarded-for",
    "x-envoy-external-address",
];

const AUTH_ALLOWLIST: [&str; 6] = [
    "author",
    "authors",
    "authored",
    "authority",
    "authorities",
    "authuser",
];

fn has_sensitive_auth(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part.contains("auth") && !AUTH_ALLOWLIST.contains(&part))
}

fn matches_sensitive_name(lower: &str) -> bool {
    SENSITIVE_NAME_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
        || has_sensitive_auth(lower)
}

pub(crate) fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches_sensitive_name(&lower)
        || lower.ends_with("-key")
        || lower.ends_with("_key")
        || is_sensitive_name(name)
}

fn is_pii_header_name(lower_name: &str) -> bool {
    PII_HEADERS.contains(&lower_name)
        || lower_name.contains("client-ip")
        || lower_name.contains("forwarded-for")
        || lower_name.ends_with("-ip")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query_key(key: &str) -> String {
    let bytes = key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_sensitive_query_key(key: &str) -> bool {
    let decoded = percent_decode_query_key(key);
    let lower = decoded.to_ascii_lowercase();
    SENSITIVE_QUERY_EXACT.contains(&lower.as_str())
        || matches_sensitive_name(&lower)
        || is_sensitive_name(&decoded)
}

/// `text` cut to [`MAX_VALUE_LENGTH`] characters.
fn cut(text: &str) -> &str {
    match text.char_indices().nth(MAX_VALUE_LENGTH) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// The query with the value of every parameter `[Filtered]` when PII is
/// not sent, else with the values of credentials `[Filtered]`. Names are
/// kept, and so is a parameter without a value.
pub(crate) fn filter_query_string(query: &str, send_default_pii: bool) -> String {
    query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((key, _)) if !send_default_pii || is_sensitive_query_key(key) => {
                format!("{}={FILTERED}", cut(key))
            }
            Some((key, value)) => format!("{}={}", cut(key), cut(value)),
            None => cut(part).to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// A header value that holds a URL (`Referer`, `Origin`, `Location`, ...):
/// its user info becomes `[Filtered]` and its query goes through
/// [`filter_query_string`]. Other values are returned as they are.
fn filter_url_value(value: &str, send_default_pii: bool) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_string();
    };
    let (rest, fragment) = match value.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (value, None),
    };
    let (base, query) = match rest.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (rest, None),
    };
    let authority_start = scheme_end + 3;
    let mut out = String::with_capacity(value.len());
    match base.get(authority_start..) {
        Some(after) => {
            let authority_end = after.find('/').map_or(base.len(), |i| authority_start + i);
            let authority = &base[authority_start..authority_end];
            out.push_str(&base[..authority_start]);
            match authority.rsplit_once('@') {
                Some((_, host)) => {
                    out.push_str(FILTERED);
                    out.push('@');
                    out.push_str(host);
                }
                None => out.push_str(authority),
            }
            out.push_str(&base[authority_end..]);
        }
        None => out.push_str(base),
    }
    if let Some(query) = query {
        out.push('?');
        out.push_str(&filter_query_string(query, send_default_pii));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

fn scrub_cookie_header(value: &str, cookies: &mut Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for segment in value.split(';') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, val)) = trimmed.split_once('=') {
            let name = name.trim();
            let val = val.trim();
            if !name.is_empty() {
                let scrubbed = if is_sensitive_header_name(name) {
                    FILTERED
                } else {
                    cut(val)
                };
                cookies.insert(name.to_string(), Value::String(scrubbed.to_string()));
                parts.push(format!("{name}={scrubbed}"));
                continue;
            }
        }
        parts.push(trimmed.to_string());
    }
    parts.join("; ")
}

fn scrub_set_cookie_header(value: &str) -> String {
    let (first, rest) = match value.split_once(';') {
        Some((first, rest)) => (first, Some(rest)),
        None => (value, None),
    };
    let Some((name, _)) = first.split_once('=') else {
        return value.to_string();
    };
    if !is_sensitive_header_name(name.trim()) {
        return value.to_string();
    }
    match rest {
        Some(rest) => format!("{}={FILTERED};{rest}", name.trim()),
        None => format!("{}={FILTERED}", name.trim()),
    }
}

pub(crate) fn normalize_forwarded_proto(value: &str) -> Option<&'static str> {
    let first = value.split(',').next()?.trim();
    if first.eq_ignore_ascii_case("https") {
        Some("https")
    } else if first.eq_ignore_ascii_case("http") {
        Some("http")
    } else {
        None
    }
}

pub(crate) fn sanitize_host(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let host = match trimmed.split_once('@') {
        Some((_, rest)) => rest,
        None => trimmed,
    };
    if host.is_empty()
        || host.contains(['/', '?', '#', '@'])
        || host.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(host)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_request_json<'a, I>(
    method: &str,
    scheme: &str,
    host: Option<&str>,
    path: &str,
    query: Option<&str>,
    headers: I,
    client_ip: Option<&str>,
    send_default_pii: bool,
) -> Value
where
    I: IntoIterator<Item = (&'a str, &'a str, bool)>,
{
    let host = host.and_then(sanitize_host);
    let url = match host {
        Some(host) => format!("{scheme}://{host}{path}"),
        None => path.to_string(),
    };

    let mut header_map: Map<String, Value> = Map::new();
    let mut cookies: Map<String, Value> = Map::new();

    for (name, value, is_sensitive_value) in headers {
        let lower = name.to_ascii_lowercase();
        if !send_default_pii && is_pii_header_name(&lower) {
            continue;
        }

        // cookies are filtered one by one, by their names
        let clean_value = if is_sensitive_value {
            FILTERED.to_string()
        } else if lower == "cookie" {
            scrub_cookie_header(value, &mut cookies)
        } else if lower == "set-cookie" {
            scrub_set_cookie_header(value)
        } else if is_sensitive_header_name(&lower) {
            FILTERED.to_string()
        } else {
            filter_url_value(value, send_default_pii)
        };
        let clean_value = cut(&clean_value).to_string();

        let separator = if lower == "cookie" { "; " } else { ", " };
        match header_map.get_mut(&lower) {
            Some(Value::String(existing)) => {
                if existing != FILTERED {
                    if clean_value == FILTERED {
                        *existing = FILTERED.to_string();
                    } else if !clean_value.is_empty() {
                        if !existing.is_empty() {
                            existing.push_str(separator);
                        }
                        existing.push_str(&clean_value);
                    }
                }
            }
            _ => {
                header_map.insert(lower, Value::String(clean_value));
            }
        }
    }

    let mut request = Map::new();
    request.insert("url".into(), Value::String(url));
    request.insert("method".into(), Value::String(method.to_string()));
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        request.insert(
            "query_string".into(),
            Value::String(filter_query_string(query, send_default_pii)),
        );
    }
    request.insert("headers".into(), Value::Object(header_map));
    if send_default_pii && !cookies.is_empty() {
        request.insert("cookies".into(), Value::Object(cookies));
    }
    if send_default_pii {
        if let Some(ip) = client_ip.filter(|ip| !ip.is_empty()) {
            request.insert("env".into(), json!({"REMOTE_ADDR": ip}));
        }
    }
    Value::Object(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_sensitive_query_parameters_without_false_positives() {
        let filtered = filter_query_string(
            "page=2&token=abc&api_key=k1&api%5Fkey=k2&p%61ssword=pw&pwd=secret&key=raw&sig=s1&code=c1&otp=123456&laptop=ok&jwt=j1&bearer=b1&private_key=pk&access_key=ak&my+auth=a1&authorization=az&authentication=an&authkey=ak1&authcode=ac1&oauth_verifier=ov1&x-authkey=xak&.ASPXAUTH=asp&authcookie=ac2&x-auth=xa&author_auth=aa&author=jane&x-author=bob&authors=ab&authored=yes&authority=gov&authorities=all&authuser=0&monkey=ok&zipcode=94107&design=v2&access_token=at&refresh_token=rt&flag",
            true,
        );
        assert_eq!(
            filtered,
            "page=2&token=[Filtered]&api_key=[Filtered]&api%5Fkey=[Filtered]&p%61ssword=[Filtered]&pwd=[Filtered]&key=[Filtered]&sig=[Filtered]&code=[Filtered]&otp=[Filtered]&laptop=ok&jwt=[Filtered]&bearer=[Filtered]&private_key=[Filtered]&access_key=[Filtered]&my+auth=[Filtered]&authorization=[Filtered]&authentication=[Filtered]&authkey=[Filtered]&authcode=[Filtered]&oauth_verifier=[Filtered]&x-authkey=[Filtered]&.ASPXAUTH=[Filtered]&authcookie=[Filtered]&x-auth=[Filtered]&author_auth=[Filtered]&author=jane&x-author=bob&authors=ab&authored=yes&authority=gov&authorities=all&authuser=0&monkey=ok&zipcode=94107&design=v2&access_token=[Filtered]&refresh_token=[Filtered]&flag"
        );
    }

    #[test]
    fn validates_forwarded_proto_and_host_and_scrubs_headers() {
        assert_eq!(normalize_forwarded_proto("HTTPS, http"), Some("https"));
        assert_eq!(normalize_forwarded_proto("http"), Some("http"));
        assert_eq!(normalize_forwarded_proto("javascript"), None);
        assert_eq!(normalize_forwarded_proto("https://evil.example/#"), None);

        assert_eq!(sanitize_host("user:pw@shop.test"), Some("shop.test"));
        assert_eq!(sanitize_host("[::1]:8080"), Some("[::1]:8080"));
        assert_eq!(sanitize_host("a@b@shop.test"), None);
        assert_eq!(sanitize_host("evil.example/phish?"), None);
        assert_eq!(sanitize_host("evil.example#frag"), None);
        assert_eq!(sanitize_host("evil example"), None);

        let headers = [
            ("Authorization", "Bearer secret", false),
            ("Authentication", "secret", false),
            ("Proxy-Authorization", "Basic secret", false),
            ("Ocp-Apim-Subscription-Key", "k1", false),
            ("X_Custom_Key", "k2", false),
            ("X-Auth-Token", "t1", false),
            ("X-Auth", "xa", false),
            ("Authkey", "ak", false),
            ("X-Authkey", "xak", false),
            ("Authcode", "ac", false),
            ("Oauth", "oa", false),
            ("Oauth-Verifier", "ov", false),
            ("Authcookie", "ck", false),
            ("My_Auth", "a1", false),
            ("Author", "alice", false),
            ("X-Author", "jane", false),
            ("X-Goog-Authuser", "0", false),
            ("Authority", "shop.test", false),
            ("X-Client-IP", "198.51.100.1", false),
            ("X-Cluster-Client-IP", "198.51.100.2", false),
            ("Fastly-Client-IP", "198.51.100.3", false),
            ("X-Original-Forwarded-For", "198.51.100.4", false),
            ("X-Envoy-External-Address", "198.51.100.5", false),
            ("X-Custom-IP", "198.51.100.6", false),
        ];
        let req = build_request_json(
            "GET",
            "http",
            Some("evil.example/phish?"),
            "/items",
            None,
            headers,
            None,
            false,
        );
        assert_eq!(req["url"], "/items");
        for filtered in [
            "authorization",
            "authentication",
            "proxy-authorization",
            "ocp-apim-subscription-key",
            "x_custom_key",
            "x-auth-token",
            "x-auth",
            "authkey",
            "x-authkey",
            "authcode",
            "oauth",
            "oauth-verifier",
            "authcookie",
            "my_auth",
        ] {
            assert_eq!(req["headers"][filtered], "[Filtered]", "{filtered} leaked");
        }
        assert_eq!(req["headers"]["author"], "alice");
        assert_eq!(req["headers"]["x-author"], "jane");
        assert_eq!(req["headers"]["x-goog-authuser"], "0");
        assert_eq!(req["headers"]["authority"], "shop.test");
        for dropped in [
            "x-client-ip",
            "x-cluster-client-ip",
            "fastly-client-ip",
            "x-original-forwarded-for",
            "x-envoy-external-address",
            "x-custom-ip",
        ] {
            assert!(req["headers"].get(dropped).is_none(), "{dropped} leaked");
        }
    }

    #[test]
    fn builds_request_with_and_without_pii() {
        let headers = [
            ("Host", "api.example.com", false),
            ("Authorization", "Bearer topsecret", false),
            ("X-Api-Key", "k_live_123", false),
            ("X-Custom", "hello", false),
            (
                "Cookie",
                "session_id=s123; .ASPXAUTH=asp; authcookie=ck; author=jane; theme=dark",
                false,
            ),
            ("X-Forwarded-For", "198.51.100.7", false),
        ];

        let no_pii = build_request_json(
            "POST",
            "https",
            Some("api.example.com"),
            "/orders/42",
            Some("token=abc&page=1"),
            headers,
            Some("203.0.113.5"),
            false,
        );
        assert_eq!(no_pii["url"], "https://api.example.com/orders/42");
        // without PII every query value is filtered, names are kept
        assert_eq!(no_pii["query_string"], "token=[Filtered]&page=[Filtered]");
        assert_eq!(no_pii["method"], "POST");
        assert_eq!(no_pii["headers"]["authorization"], "[Filtered]");
        assert_eq!(no_pii["headers"]["x-api-key"], "[Filtered]");
        assert_eq!(no_pii["headers"]["x-custom"], "hello");
        assert!(no_pii["headers"].get("cookie").is_none());
        assert!(no_pii["headers"].get("x-forwarded-for").is_none());
        assert!(no_pii.get("cookies").is_none());
        assert!(no_pii.get("env").is_none());

        let with_pii = build_request_json(
            "POST",
            "https",
            Some("api.example.com"),
            "/orders/42",
            Some("token=abc&page=1"),
            headers,
            Some("203.0.113.5"),
            true,
        );
        assert_eq!(with_pii["headers"]["authorization"], "[Filtered]");
        assert_eq!(with_pii["headers"]["x-api-key"], "[Filtered]");
        assert_eq!(with_pii["headers"]["x-forwarded-for"], "198.51.100.7");
        assert_eq!(
            with_pii["headers"]["cookie"],
            "session_id=[Filtered]; .ASPXAUTH=[Filtered]; authcookie=[Filtered]; author=jane; theme=dark"
        );
        assert_eq!(
            with_pii["cookies"],
            json!({
                "session_id": "[Filtered]",
                ".ASPXAUTH": "[Filtered]",
                "authcookie": "[Filtered]",
                "author": "jane",
                "theme": "dark"
            })
        );
        assert_eq!(with_pii["env"], json!({"REMOTE_ADDR": "203.0.113.5"}));
    }

    fn request_with(headers: &[(&str, &str)], query: &str, pii: bool) -> Value {
        build_request_json(
            "GET",
            "https",
            Some("api.example.com"),
            "/orders",
            Some(query),
            headers.iter().map(|(name, value)| (*name, *value, false)),
            None,
            pii,
        )
    }

    #[test]
    fn without_pii_query_values_are_filtered_and_names_kept() {
        let req = request_with(&[], "email=a%40b.example&page=2&flag&ssn=1", false);
        assert_eq!(
            req["query_string"],
            "email=[Filtered]&page=[Filtered]&flag&ssn=[Filtered]"
        );
        // with PII the names decide, and otp, pin and ssn are credentials
        let req = request_with(
            &[],
            "email=a%40b.example&page=2&flag&ssn=1&pin=1234&otp=9",
            true,
        );
        assert_eq!(
            req["query_string"],
            "email=a%40b.example&page=2&flag&ssn=[Filtered]&pin=[Filtered]&otp=[Filtered]"
        );
    }

    #[test]
    fn otp_pin_and_ssn_headers_are_filtered() {
        let headers = [
            ("X-OTP", "123456"),
            ("X-User-Pin", "1234"),
            ("X-SSN", "078-05-1120"),
            ("X-Spinner", "on"),
        ];
        for pii in [false, true] {
            let req = request_with(&headers, "", pii);
            assert_eq!(req["headers"]["x-otp"], "[Filtered]");
            assert_eq!(req["headers"]["x-user-pin"], "[Filtered]");
            assert_eq!(req["headers"]["x-ssn"], "[Filtered]");
            assert_eq!(req["headers"]["x-spinner"], "on");
        }
    }

    #[test]
    fn url_valued_headers_go_through_the_query_filter() {
        let headers = [
            (
                "Referer",
                "https://user:pw@ref.example/landing?token=t1&utm=1#top",
            ),
            ("Origin", "https://app.example"),
            ("X-Return-To", "https://app.example/back?page=3&flag"),
        ];
        let req = request_with(&headers, "", false);
        assert_eq!(
            req["headers"]["referer"],
            "https://[Filtered]@ref.example/landing?token=[Filtered]&utm=[Filtered]#top"
        );
        assert_eq!(req["headers"]["origin"], "https://app.example");
        assert_eq!(
            req["headers"]["x-return-to"],
            "https://app.example/back?page=[Filtered]&flag"
        );
        let req = request_with(&headers, "", true);
        assert_eq!(
            req["headers"]["referer"],
            "https://[Filtered]@ref.example/landing?token=[Filtered]&utm=1#top"
        );
    }

    #[test]
    fn header_and_query_values_are_cut() {
        let long = "a".repeat(10_000);
        let query = format!("q={long}");
        let req = request_with(&[("X-Long", long.as_str())], &query, true);
        let header = req["headers"]["x-long"].as_str().unwrap();
        assert_eq!(header.chars().count(), MAX_VALUE_LENGTH);
        let query = req["query_string"].as_str().unwrap();
        assert_eq!(query.chars().count(), MAX_VALUE_LENGTH + "q=".len());
    }
}
