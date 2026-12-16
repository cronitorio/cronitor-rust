//! Thin HTTP layer over `ureq` adding retries and Monitor.io's standard headers.

use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use crate::util::with_in_sdk;
use crate::{Client, Error, Result};

/// The product token of the `User-Agent`: `monitorio-rust/<version>`.
pub const USER_AGENT: &str = concat!("monitorio-rust/", env!("CARGO_PKG_VERSION"));

/// `User-Agent` sent with every request: `monitorio-rust/<version> (<os>/<arch>)`.
pub fn user_agent() -> &'static str {
    static FULL: OnceLock<String> = OnceLock::new();
    FULL.get_or_init(|| {
        format!(
            "{USER_AGENT} ({}/{})",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

/// Number of retries after the initial attempt.
pub(crate) const MAX_RETRIES: u32 = 3;

/// Base delay for exponential backoff between retries (matches the Python SDK).
pub(crate) const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(300);

/// A fully read HTTP response.
#[derive(Debug)]
pub(crate) struct Response {
    pub status: u16,
    pub body: String,
}

impl Client {
    /// Send `request`, retrying connection errors and 5xx responses with
    /// exponential backoff. Any final response, including 4xx/5xx, is returned
    /// as `Ok` so callers can map status codes to SDK errors.
    pub(crate) fn send(&self, request: ureq::Request, body: Option<&str>) -> Result<Response> {
        self.send_with_retries(request, body, MAX_RETRIES)
    }

    /// [`Client::send`] with at most `retries` retries. Requests that are not
    /// safe to repeat, such as creating a resource, pass 0.
    pub(crate) fn send_with_retries(
        &self,
        request: ureq::Request,
        body: Option<&str>,
        retries: u32,
    ) -> Result<Response> {
        // Pings and API calls run on the caller's thread: mark them so the
        // logging integrations ignore the HTTP client's lines about them.
        with_in_sdk(|| read(self.send_attempts(request, body, retries, true)?))
    }

    /// Send the ping that `request` builds for a host to each of the
    /// client's ping hosts in turn, until one answers. A 5xx response is
    /// retried as in [`Client::send`]. A connection error is retried only
    /// when there is one host: with more, each host gets the ping once.
    pub(crate) fn send_ping(&self, request: impl Fn(&str) -> ureq::Request) -> Result<Response> {
        let one_host = self.ping_hosts.len() == 1;
        with_in_sdk(|| {
            let response = self.fallback.walk(&self.ping_hosts, |host| {
                self.send_attempts(request(host), None, MAX_RETRIES, one_host)
            })?;
            read(response)
        })
    }

    /// The response to `request`, of any status. `retry_unanswered` says
    /// whether a connection error is retried like a 5xx response.
    fn send_attempts(
        &self,
        request: ureq::Request,
        body: Option<&str>,
        retries: u32,
        retry_unanswered: bool,
    ) -> Result<ureq::Response, Box<ureq::Error>> {
        let request = request.set("User-Agent", user_agent());
        let mut attempt = 0;
        loop {
            let result = match body {
                Some(body) => request.clone().send_string(body),
                None => request.clone().call(),
            };
            let retryable = match result {
                Ok(resp) => return Ok(resp),
                Err(ureq::Error::Status(code, resp)) => {
                    if code < 500 || attempt >= retries {
                        return Ok(resp);
                    }
                    format!("HTTP {code}")
                }
                Err(err @ ureq::Error::Transport(_)) => {
                    if !retry_unanswered || attempt >= retries {
                        return Err(Box::new(err));
                    }
                    describe_transport(&err)
                }
            };
            let delay = self.retry_backoff * 2u32.pow(attempt);
            log::debug!(
                "monitorio request failed ({retryable}); retry {} of {retries} in {delay:?}",
                attempt + 1
            );
            thread::sleep(delay);
            attempt += 1;
        }
    }
}

fn read(resp: ureq::Response) -> Result<Response> {
    let status = resp.status();
    let body = resp.into_string()?;
    Ok(Response { status, body })
}

/// What went wrong with a request, without its URL: ping URLs hold the API
/// key or the ingest key.
pub(crate) fn describe_transport(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Transport(transport) => transport.kind().to_string(),
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
    }
}

/// What `ureq` prints for `err`, with the scheme, host and port in place of
/// the URL.
pub(crate) fn without_url(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Transport(transport) => {
            let mut text = String::new();
            if let Some(url) = transport.url() {
                text.push_str(&origin(url.as_str()));
                text.push_str(": ");
            }
            text.push_str(&transport.kind().to_string());
            if let Some(message) = transport.message() {
                text.push_str(": ");
                text.push_str(message);
            }
            if let Some(source) = std::error::Error::source(transport) {
                text.push_str(": ");
                text.push_str(&source.to_string());
            }
            text
        }
        ureq::Error::Status(code, response) => {
            format!("{}: status code {code}", origin(response.get_url()))
        }
    }
}

/// `https://host:port` of a URL: no user, path, query or fragment.
fn origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}")
}

/// A description of `err` that is safe to log.
pub(crate) fn describe(err: &Error) -> String {
    match err {
        Error::Http(err) => describe_transport(err),
        other => other.to_string(),
    }
}

/// `Authorization` header value for HTTP Basic auth with the API key as the
/// username and an empty password.
pub(crate) fn basic_auth(api_key: &str) -> String {
    format!("Basic {}", base64(format!("{api_key}:").as_bytes()))
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_reference_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(basic_auth("apiKey123"), "Basic YXBpS2V5MTIzOg==");
    }

    #[test]
    fn retry_constants_match_the_spec() {
        assert_eq!(MAX_RETRIES, 3);
        assert_eq!(DEFAULT_RETRY_BACKOFF, Duration::from_millis(300));
    }
}
