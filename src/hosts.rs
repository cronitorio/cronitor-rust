//! The hosts that take pings and error events, and the walk from one host
//! to the next when a host does not answer.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::http::describe_transport;

/// Cronitor's ingest hosts of one region, in the order they are tried.
struct Region {
    /// These take pings and error events. An ingest URL that is one of them
    /// selects the region.
    ingest: [&'static str; 2],
    /// These take pings only and are tried after the others.
    pings_only: &'static [&'static str],
}

const REGIONS: [Region; 2] = [
    Region {
        ingest: ["https://ingest.monitor.io", "https://cronitor.link"],
        pings_only: &["https://cronitor.io"],
    },
    Region {
        ingest: ["https://eu.ingest.monitor.io", "https://eu.cronitor.link"],
        pings_only: &[],
    },
];

/// How long requests start at a host that answered after an earlier one did not.
const REMEMBER: Duration = Duration::from_secs(5 * 60);

/// The base URLs that pings for `ingest_url` are sent to, in order: every
/// host of its region when it is one of Cronitor's, otherwise only itself.
pub(crate) fn ping_hosts(ingest_url: &str) -> Vec<String> {
    hosts(ingest_url, true)
}

/// Like [`ping_hosts`], for error events.
pub(crate) fn error_hosts(ingest_url: &str) -> Vec<String> {
    hosts(ingest_url, false)
}

fn hosts(ingest_url: &str, pings: bool) -> Vec<String> {
    let region = REGIONS.iter().find(|region| {
        region
            .ingest
            .iter()
            .any(|host| host.eq_ignore_ascii_case(ingest_url))
    });
    let Some(region) = region else {
        return vec![ingest_url.to_string()];
    };
    let pings_only = if pings { region.pings_only } else { &[] };
    region
        .ingest
        .iter()
        .chain(pings_only)
        .map(|host| host.to_string())
        .collect()
}

/// The host that answered after an earlier one did not, and when. One is
/// shared by the pings and the error events of a client and its clones.
#[derive(Debug, Default)]
pub(crate) struct Fallback(Mutex<Option<(String, Instant)>>);

impl Fallback {
    /// Call `send` with each of `hosts` in turn until one answers, and
    /// return what that call returned, or the error of the last host when
    /// none answered. `hosts` is not empty.
    ///
    /// A host answered when `send` returned a response of any status. For 5
    /// minutes after a host other than the first one answered, a walk of a
    /// list that has that host tries it first and then the others in order.
    pub(crate) fn walk<T>(
        &self,
        hosts: &[String],
        mut send: impl FnMut(&str) -> Result<T, Box<ureq::Error>>,
    ) -> Result<T, Box<ureq::Error>> {
        let remembered = self.remembered(hosts);
        let mut order: Vec<usize> = (0..hosts.len()).collect();
        if let Some(at) = remembered {
            order[..=at].rotate_right(1);
        }
        let mut tried = 0;
        loop {
            let at = order[tried];
            let host = &hosts[at];
            match send(host) {
                Err(err) if matches!(*err, ureq::Error::Transport(_)) => {
                    if tried + 1 == order.len() {
                        return Err(err);
                    }
                    log::debug!(
                        "cronitor host {host} did not answer ({}); trying the next one",
                        describe_transport(&err)
                    );
                    tried += 1;
                }
                answer => {
                    if remembered != Some(at) {
                        let mut answered = self.0.lock().unwrap_or_else(|e| e.into_inner());
                        if at > 0 {
                            *answered = Some((host.clone(), Instant::now()));
                        } else if remembered.is_some() {
                            *answered = None;
                        }
                    }
                    return answer;
                }
            }
        }
    }

    /// Where in `hosts` the remembered host is, while it is remembered.
    fn remembered(&self, hosts: &[String]) -> Option<usize> {
        let answered = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (host, at) = answered.as_ref()?;
        if at.elapsed() >= REMEMBER {
            return None;
        }
        hosts.iter().position(|h| h == host)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    use httpmock::prelude::*;

    use super::*;
    use crate::{Client, Config, Error, PingOptions, State};

    const US: [&str; 3] = [
        "https://ingest.monitor.io",
        "https://cronitor.link",
        "https://cronitor.io",
    ];
    const EU: [&str; 2] = ["https://eu.ingest.monitor.io", "https://eu.cronitor.link"];
    /// Nothing listens on this port; the connection is refused.
    const REFUSING: &str = "http://127.0.0.1:9";

    /// A local host that closes every connection without a response, and
    /// the number of connections it got.
    fn silent_host() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        (url, connections)
    }

    /// A client with the default configuration, before its pings are sent
    /// to local hosts.
    fn client() -> Client {
        let config = Config::new().with_api_key("key").with_panic_hook(false);
        let client = Client::new(config).with_retry_backoff(std::time::Duration::from_millis(1));
        assert_eq!(client.ping_hosts, US);
        client
    }

    #[test]
    fn an_ingest_url_selects_its_region_or_only_itself() {
        for url in [US[0], US[1], "https://Cronitor.Link"] {
            assert_eq!(ping_hosts(url), US);
            assert_eq!(error_hosts(url), US[..2]);
        }
        for url in [EU[0], EU[1]] {
            assert_eq!(ping_hosts(url), EU);
            assert_eq!(error_hosts(url), EU);
        }
        for url in [
            "http://127.0.0.1:8080/proxy",
            "http://cronitor.link",
            "https://cronitor.link:8443",
            "https://cronitor.io",
        ] {
            assert_eq!(ping_hosts(url), [url]);
            assert_eq!(error_hosts(url), [url]);
        }
    }

    #[test]
    fn a_ping_goes_to_each_host_once_and_starts_at_the_one_that_answered() {
        let (silent, connections) = silent_host();
        let server = MockServer::start();
        let pings = server.mock(|when, then| {
            when.method(GET)
                .path("/p/key/nightly")
                .query_param("state", "run");
            then.status(200);
        });
        let mut client = client();
        let ping = |client: &Client| {
            client
                .monitor("nightly")
                .ping(PingOptions::new().state(State::Run))
        };

        client.ping_hosts = vec![REFUSING.to_string(), silent.clone()];
        let err = ping(&client).unwrap_err();
        assert!(matches!(err, Error::Http(_)), "{err:?}");
        assert_eq!(connections.load(Ordering::SeqCst), 1);

        client.ping_hosts = vec![REFUSING.to_string(), silent, server.base_url()];
        ping(&client).unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        pings.assert_hits(1);

        ping(&client).unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        pings.assert_hits(2);
    }

    #[test]
    fn an_http_error_response_is_not_sent_to_the_next_host() {
        let first = MockServer::start();
        let failing = first.mock(|when, then| {
            when.any_request();
            then.status(500);
        });
        let second = MockServer::start();
        let other = second.mock(|when, then| {
            when.any_request();
            then.status(200);
        });
        let mut client = client();
        client.ping_hosts = vec![first.base_url(), second.base_url()];

        let err = client
            .monitor("nightly")
            .ping(PingOptions::new())
            .unwrap_err();
        assert!(matches!(err, Error::Api(_)), "{err:?}");
        // 1 initial attempt + 3 retries
        failing.assert_hits(4);
        other.assert_hits(0);
    }
}
