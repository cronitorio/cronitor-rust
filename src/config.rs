use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default timeout for Monitor API calls, in seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default host for telemetry pings and error events.
pub const DEFAULT_INGEST_URL: &str = "https://cronitor.link";

/// Default timeout for each telemetry ping and each error envelope.
pub const DEFAULT_INGEST_TIMEOUT: Duration = Duration::from_secs(5);

/// SDK settings.
///
/// Every setting has an environment-variable default read by [`Config::from_env`]:
///
/// | setting       | environment variable   |
/// |---------------|------------------------|
/// | `api_key`     | `CRONITOR_API_KEY`     |
/// | `api_version` | `CRONITOR_API_VERSION` |
/// | `environment` | `CRONITOR_ENVIRONMENT` |
/// | `timeout`     | `CRONITOR_TIMEOUT` (seconds, default 10) |
/// | `config_path` | `CRONITOR_CONFIG`      |
/// | `ingest_key`  | `CRONITOR_INGEST_KEY`  |
/// | `ingest_url`  | `CRONITOR_INGEST_URL` (default `https://cronitor.link`) |
/// | `ingest_timeout` | `CRONITOR_INGEST_TIMEOUT` (seconds, default 5) |
/// | `release`     | `CRONITOR_RELEASE`     |
///
/// `capture_exceptions` and `panic_hook` (both default `true`) and `send_default_pii`
/// (default `false`) have no environment variables.
///
/// Settings can also be set in code with the builder-style methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    api_key: Option<String>,
    api_version: Option<String>,
    environment: Option<String>,
    timeout: Duration,
    config_path: Option<PathBuf>,
    ingest_key: Option<String>,
    ingest_url: String,
    ingest_timeout: Duration,
    release: Option<String>,
    capture_exceptions: bool,
    send_default_pii: bool,
    panic_hook: bool,
}

impl Default for Config {
    /// Equivalent to [`Config::from_env`].
    fn default() -> Self {
        Self::from_env()
    }
}

impl Config {
    /// An empty configuration that ignores environment variables.
    pub fn new() -> Self {
        Self {
            api_key: None,
            api_version: None,
            environment: None,
            timeout: DEFAULT_TIMEOUT,
            config_path: None,
            ingest_key: None,
            ingest_url: DEFAULT_INGEST_URL.to_string(),
            ingest_timeout: DEFAULT_INGEST_TIMEOUT,
            release: None,
            capture_exceptions: true,
            send_default_pii: false,
            panic_hook: true,
        }
    }

    /// Build a configuration from the `CRONITOR_*` environment variables.
    ///
    /// Empty variables are treated as unset and an unparsable
    /// `CRONITOR_TIMEOUT` falls back to the 10 second default. A
    /// `CRONITOR_INGEST_TIMEOUT` that is not a positive number of seconds
    /// gives the 5 second default.
    pub fn from_env() -> Self {
        let timeout = env_var("CRONITOR_TIMEOUT")
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT);
        Self {
            api_key: env_var("CRONITOR_API_KEY"),
            api_version: env_var("CRONITOR_API_VERSION"),
            environment: env_var("CRONITOR_ENVIRONMENT"),
            timeout,
            config_path: env_var("CRONITOR_CONFIG").map(PathBuf::from),
            ingest_key: env_var("CRONITOR_INGEST_KEY"),
            ingest_url: normalize_ingest_url(&env_var("CRONITOR_INGEST_URL").unwrap_or_default()),
            ingest_timeout: env_var("CRONITOR_INGEST_TIMEOUT")
                .and_then(|s| s.trim().parse::<f64>().ok())
                .and_then(positive_seconds)
                .unwrap_or(DEFAULT_INGEST_TIMEOUT),
            release: env_var("CRONITOR_RELEASE"),
            capture_exceptions: true,
            send_default_pii: false,
            panic_hook: true,
        }
    }

    /// Set the API key used to authenticate pings and Monitor API calls.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API version sent as the `Cronitor-Version` header.
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = Some(api_version.into());
        self
    }

    /// Set the environment sent as the `env` ping parameter.
    pub fn with_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    /// Set the timeout for Monitor API calls.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the path to the `cronitor.yaml` config file.
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    /// Set the ingest key of an Error App. Errors and messages are captured
    /// only when it is set. It is a bare key, not a URL or a DSN.
    pub fn with_ingest_key(mut self, ingest_key: impl Into<String>) -> Self {
        self.ingest_key = Some(ingest_key.into());
        self
    }

    /// Set the host that telemetry pings and error events are sent to
    /// (default `https://cronitor.link`; EU accounts use
    /// `https://eu.cronitor.link`). A value without a scheme gets `https://`
    /// and a path prefix is kept.
    pub fn with_ingest_url(mut self, ingest_url: impl AsRef<str>) -> Self {
        self.ingest_url = normalize_ingest_url(ingest_url.as_ref());
        self
    }

    /// Set the timeout for each telemetry ping and each error envelope
    /// (default 5 seconds). A zero duration gives the default.
    pub fn with_ingest_timeout(mut self, timeout: Duration) -> Self {
        self.ingest_timeout = if timeout.is_zero() {
            DEFAULT_INGEST_TIMEOUT
        } else {
            timeout
        };
        self
    }

    /// Set the release sent with captured errors and messages.
    pub fn with_release(mut self, release: impl Into<String>) -> Self {
        self.release = Some(release.into());
        self
    }

    /// Whether [`crate::Client::job`] captures the error or panic of a failed
    /// job (default `true`). [`crate::JobOptions::capture_exceptions`]
    /// overrides it for one job.
    pub fn with_capture_exceptions(mut self, capture_exceptions: bool) -> Self {
        self.capture_exceptions = capture_exceptions;
        self
    }

    /// Whether HTTP request integrations include personally identifiable
    /// information such as cookies, forwarding headers, and client IP
    /// addresses (default `false`).
    pub fn with_send_default_pii(mut self, send_default_pii: bool) -> Self {
        self.send_default_pii = send_default_pii;
        self
    }

    /// Whether [`crate::Client::new`] installs the process-wide panic hook
    /// (default `true`).
    ///
    /// When set to `false`, creating a client neither installs the panic hook
    /// nor changes the client used by an already installed hook.
    pub fn with_panic_hook(mut self, panic_hook: bool) -> Self {
        self.panic_hook = panic_hook;
        self
    }

    /// The configured API key, if any.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// The configured API version, if any.
    pub fn api_version(&self) -> Option<&str> {
        self.api_version.as_deref()
    }

    /// The configured environment, if any.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// The timeout for Monitor API calls.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The configured path to `cronitor.yaml`, if any.
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// The configured Error App ingest key, if any.
    pub fn ingest_key(&self) -> Option<&str> {
        self.ingest_key.as_deref()
    }

    /// The host for telemetry pings and error events, with a scheme and no
    /// trailing slash.
    pub fn ingest_url(&self) -> &str {
        &self.ingest_url
    }

    /// The timeout for each telemetry ping and each error envelope.
    pub fn ingest_timeout(&self) -> Duration {
        self.ingest_timeout
    }

    /// The configured release, if any.
    pub fn release(&self) -> Option<&str> {
        self.release.as_deref()
    }

    /// Whether failed jobs are captured by default.
    pub fn capture_exceptions(&self) -> bool {
        self.capture_exceptions
    }

    /// Whether HTTP request integrations include default PII.
    pub fn send_default_pii(&self) -> bool {
        self.send_default_pii
    }

    /// Whether [`crate::Client::new`] installs the process-wide panic hook.
    pub fn panic_hook(&self) -> bool {
        self.panic_hook
    }
}

fn normalize_ingest_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_INGEST_URL.to_string();
    }
    let url = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    url.trim_end_matches('/').to_string()
}

fn positive_seconds(seconds: f64) -> Option<Duration> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|d| !d.is_zero())
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}
