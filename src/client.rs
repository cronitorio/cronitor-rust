use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::hosts::{ingest_hosts, Fallback};
use crate::http::{basic_auth, DEFAULT_RETRY_BACKOFF};
use crate::ingest::Transport;
use crate::{Config, Monitor};

/// Default base URL for telemetry pings; the API key or ingest key and the
/// monitor key are appended. Pings are sent under [`Config::ingest_url`],
/// whose default gives this value.
pub const DEFAULT_PING_BASE_URL: &str = "https://ingest.monitor.io/p";

/// Default base URL for the Monitor API.
pub const DEFAULT_MONITOR_API_URL: &str = "https://monitor.io/api/monitors";

/// Entry point to the SDK: holds the [`Config`] and the API base URLs.
///
/// A `Client` is cheap to clone; clones share the same HTTP connection pool,
/// queue of monitor attributes, config path, queue of captured events and
/// ingest host that last answered.
#[derive(Debug, Clone)]
pub struct Client {
    pub(crate) config: Config,
    pub(crate) monitor_api_url: String,
    pub(crate) ping_hosts: Vec<String>,
    pub(crate) fallback: Arc<Fallback>,
    pub(crate) retry_backoff: Duration,
    pub(crate) agent: ureq::Agent,
    pub(crate) transport: Arc<Transport>,
    pub(crate) pending_attributes: Arc<Mutex<Vec<Value>>>,
    pub(crate) config_path: Arc<Mutex<Option<PathBuf>>>,
}

impl Default for Client {
    /// Equivalent to [`Client::from_env`].
    fn default() -> Self {
        Self::from_env()
    }
}

impl Client {
    /// Create a client from an explicit [`Config`].
    ///
    /// When [`Config::panic_hook`] is `true` (the default) and the current
    /// thread is not panicking, this installs the process-wide panic hook if
    /// no live copy is already installed and uses this client for panics
    /// unless a client was chosen explicitly with [`Client::install_panic_hook`].
    /// An explicit [`Client::install_panic_hook`] call always wins and keeps
    /// winning over subsequent `Client::new` calls; otherwise the most
    /// recently created client with `panic_hook` enabled is used.
    ///
    /// When [`Config::panic_hook`] is `false`, `Client::new` neither installs
    /// the hook nor changes the hook's client.
    ///
    /// Never blocks on the network and never panics.
    pub fn new(config: Config) -> Self {
        let config_path = config.config_path().map(PathBuf::from);
        let fallback = Arc::new(Fallback::default());
        let transport = Arc::new(Transport::new(&config, fallback.clone()));
        let install_hook = config.panic_hook();
        let client = Self {
            ping_hosts: ingest_hosts(config.ingest_url()),
            fallback,
            config,
            monitor_api_url: DEFAULT_MONITOR_API_URL.to_string(),
            retry_backoff: DEFAULT_RETRY_BACKOFF,
            agent: ureq::AgentBuilder::new()
                .tls_connector(crate::tls::connector())
                .build(),
            transport,
            pending_attributes: Arc::new(Mutex::new(Vec::new())),
            config_path: Arc::new(Mutex::new(config_path)),
        };
        if install_hook {
            crate::capture::install_default_panic_hook(&client);
        }
        client
    }

    /// Create a client configured from the `MONITORIO_*` (or `CRONITOR_*`)
    /// environment variables.
    pub fn from_env() -> Self {
        Self::new(Config::from_env())
    }

    /// Override the Monitor API base URL (default `https://monitor.io/api/monitors`).
    /// Error App and error group calls go to the sibling paths `error-apps`
    /// and `errors` of this URL.
    pub fn with_monitor_api_url(mut self, url: impl Into<String>) -> Self {
        self.monitor_api_url = trim_slash(url.into());
        self
    }

    /// Override the base delay used for exponential backoff between retries
    /// (default 300ms; the delay doubles on each retry).
    pub fn with_retry_backoff(mut self, backoff: Duration) -> Self {
        self.retry_backoff = backoff;
        self
    }

    /// The client's configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The base URL used for telemetry pings: `{ingest_url}/p`. Set the
    /// host with [`Config::with_ingest_url`], which also lists the hosts a
    /// ping goes to when this one does not answer.
    pub fn ping_base_url(&self) -> String {
        format!("{}/p", self.config.ingest_url())
    }

    /// The base URL used for Monitor API calls.
    pub fn monitor_api_url(&self) -> &str {
        &self.monitor_api_url
    }

    /// A [`Monitor`] handle for `key`, sharing this client's configuration.
    pub fn monitor(&self, key: impl Into<String>) -> Monitor {
        Monitor::new(self.clone(), key)
    }

    /// Build an authenticated Monitor API request with the standard headers.
    pub(crate) fn api_request(
        &self,
        method: &str,
        url: &str,
        api_key: &str,
        api_version: Option<&str>,
        timeout: Duration,
    ) -> ureq::Request {
        let mut req = self
            .agent
            .request(method, url)
            .timeout(timeout)
            .set("Authorization", &basic_auth(api_key));
        if let Some(version) = api_version {
            req = req.set("Cronitor-Version", version);
        }
        req
    }

    /// URL of a single monitor on the Monitor API.
    pub(crate) fn monitor_url(&self, key: &str) -> String {
        format!("{}/{}", self.monitor_api_url, key)
    }
}

fn trim_slash(mut url: String) -> String {
    while url.ends_with('/') {
        url.pop();
    }
    url
}
