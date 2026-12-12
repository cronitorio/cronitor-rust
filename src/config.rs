use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::before_send::{BeforeSend, EventHint};
use crate::util::Secret;

/// Default timeout for Monitor API calls, in seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default host for telemetry pings and error events.
pub const DEFAULT_INGEST_URL: &str = "https://ingest.monitor.io";

/// Default timeout for each telemetry ping and each error envelope.
pub const DEFAULT_INGEST_TIMEOUT: Duration = Duration::from_secs(5);

/// SDK settings.
///
/// Every setting has an environment-variable default read by [`Config::from_env`]:
///
/// | setting          | environment variable (`CRONITOR_*` fallback) |
/// |------------------|----------------------------------------------|
/// | `api_key`        | `MONITORIO_API_KEY` / `CRONITOR_API_KEY` |
/// | `api_version`    | `MONITORIO_API_VERSION` / `CRONITOR_API_VERSION` |
/// | `environment`    | `MONITORIO_ENVIRONMENT` / `CRONITOR_ENVIRONMENT` |
/// | `timeout`        | `MONITORIO_TIMEOUT` / `CRONITOR_TIMEOUT` (seconds, default 10) |
/// | `config_path`    | `MONITORIO_CONFIG` / `CRONITOR_CONFIG` |
/// | `ingest_key`     | `MONITORIO_INGEST_KEY` / `CRONITOR_INGEST_KEY` |
/// | `ingest_url`     | `MONITORIO_INGEST_URL` / `CRONITOR_INGEST_URL` (default `https://ingest.monitor.io`) |
/// | `ingest_timeout` | `MONITORIO_INGEST_TIMEOUT` / `CRONITOR_INGEST_TIMEOUT` (seconds, default 5) |
/// | `release`        | `MONITORIO_RELEASE` / `CRONITOR_RELEASE` |
///
/// `capture_exceptions` and `panic_hook` (both default `true`), `send_default_pii`
/// (default `false`), `in_app_include`, `in_app_exclude` and `before_send` have no
/// environment variable.
///
/// Settings can also be set in code with the builder-style methods.
///
/// The `Debug` form prints `"[redacted]"` for a key that is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    api_key: Option<Secret>,
    api_version: Option<String>,
    environment: Option<String>,
    timeout: Duration,
    config_path: Option<PathBuf>,
    ingest_key: Option<Secret>,
    ingest_url: String,
    ingest_timeout: Duration,
    release: Option<String>,
    capture_exceptions: bool,
    send_default_pii: bool,
    panic_hook: bool,
    in_app_include: Vec<String>,
    in_app_exclude: Vec<String>,
    before_send: Option<BeforeSend>,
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
            in_app_include: Vec::new(),
            in_app_exclude: Vec::new(),
            before_send: None,
        }
    }

    /// Build a configuration from the `MONITORIO_*` environment variables,
    /// falling back to `CRONITOR_*` when a `MONITORIO_*` variable is unset or
    /// empty.
    ///
    /// Empty variables are treated as unset and an unparsable
    /// `MONITORIO_TIMEOUT` / `CRONITOR_TIMEOUT` falls back to the 10 second
    /// default. A `MONITORIO_INGEST_TIMEOUT` / `CRONITOR_INGEST_TIMEOUT` that
    /// is not a positive number of seconds gives the 5 second default.
    pub fn from_env() -> Self {
        let timeout = env_var("TIMEOUT")
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT);
        Self {
            api_key: env_var("API_KEY").map(Secret::new),
            api_version: env_var("API_VERSION"),
            environment: env_var("ENVIRONMENT"),
            timeout,
            config_path: env_var("CONFIG").map(PathBuf::from),
            ingest_key: env_var("INGEST_KEY").map(Secret::new),
            ingest_url: normalize_ingest_url(&env_var("INGEST_URL").unwrap_or_default()),
            ingest_timeout: env_var("INGEST_TIMEOUT")
                .and_then(|s| s.trim().parse::<f64>().ok())
                .and_then(positive_seconds)
                .unwrap_or(DEFAULT_INGEST_TIMEOUT),
            release: env_var("RELEASE"),
            capture_exceptions: true,
            send_default_pii: false,
            panic_hook: true,
            in_app_include: Vec::new(),
            in_app_exclude: Vec::new(),
            before_send: None,
        }
    }

    /// Set the API key used to authenticate pings and Monitor API calls.
    /// Pings are sent with it when it is set, and with the ingest key
    /// otherwise.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(Secret::new(api_key));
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

    /// Set the path to the `monitorio.yaml` (or `cronitor.yaml`) config file.
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    /// Set the ingest key of an Error App. Errors and messages are captured
    /// only when it is set. It is a bare key, not a URL or a DSN.
    ///
    /// An ingest key alone sends both error events and telemetry pings.
    /// Syncing monitors and every call to the REST API need an API key
    /// ([`Config::with_api_key`]).
    pub fn with_ingest_key(mut self, ingest_key: impl Into<String>) -> Self {
        self.ingest_key = Some(Secret::new(ingest_key));
        self
    }

    /// Set the host that telemetry pings and error events are sent to
    /// (default `https://ingest.monitor.io`). EU accounts use
    /// `https://eu.ingest.monitor.io`; `https://eu.cronitor.link` still
    /// works and is treated the same. A value without a scheme gets
    /// `https://` and a path prefix is kept.
    ///
    /// When a host does not answer (DNS, connection or TLS failure, or a
    /// timeout), the request goes to the next host of the region at once:
    /// `ingest.monitor.io`, `cronitor.link`, then `monitor.io`; in the EU
    /// `eu.ingest.monitor.io`, then `eu.cronitor.link`. A host that
    /// answered after an earlier one did not is tried first for the next 5
    /// minutes, before the others in the same order. Any other ingest URL,
    /// such as a proxy, is the only host that is tried.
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

    /// Call `hook` with every event before it is sent, and send what it
    /// returns: the event, changed or not, or `None` to drop it.
    ///
    /// The hook gets every error and message event of the client once:
    /// events of `capture_error`, `capture_anyhow`, `capture_message`,
    /// panics, failed jobs and log records. It is not called for telemetry
    /// pings. The event is the JSON object Monitor.io receives, after the
    /// SDK's own filters and with its stack frames, before it is trimmed to
    /// its size limit. The hook cannot change the `event_id`.
    ///
    /// The hook runs on the client's background sending thread, not on the
    /// thread that captured the event. It fails closed: when it panics, the
    /// event is dropped, a warning is logged, and [`crate::Client::flush`]
    /// counts the event as not delivered. A panic in the hook never reaches
    /// the application.
    ///
    /// ```
    /// use monitorio::Config;
    /// use serde_json::Value;
    ///
    /// let config = Config::new().with_before_send(|mut event, _hint| {
    ///     if let Some(Value::Object(extra)) = event.get_mut("extra") {
    ///         extra.remove("customer_note");
    ///     }
    ///     Some(event)
    /// });
    /// ```
    pub fn with_before_send<F>(mut self, hook: F) -> Self
    where
        F: Fn(Map<String, Value>, &EventHint) -> Option<Map<String, Value>> + Send + Sync + 'static,
    {
        self.before_send = Some(BeforeSend::new(hook));
        self
    }

    /// Mark the stack frames of these crates or modules as the
    /// application's ("in-app"), whatever the default rule says. Each entry
    /// is a module path prefix such as `"mylib"` or `"mylib::jobs"`.
    ///
    /// Monitor.io groups an error by its in-app frames and shows the newest of
    /// them as where the error happened. By default a frame is in-app unless
    /// its source file belongs to the Rust toolchain, the cargo registry or
    /// a git dependency, or its crate is the standard library or a common
    /// runtime or framework crate (`tokio`, `futures`, `hyper`, `tower`,
    /// `axum`, `actix`, `rayon`, `serde`, `tracing` and their families,
    /// among others). A build without debug information has no file names,
    /// so there every other dependency counts as the application: list
    /// those with [`Config::with_in_app_exclude`].
    ///
    /// A build with `debug = "line-tables-only"` names its functions
    /// without their module path (`run`, not `mylib::jobs::run`). There an
    /// entry that names a whole crate (`"mylib"`) matches the frames whose
    /// source file is in that crate's directory of the cargo registry, or
    /// in a git dependency's repository of that name; an entry for a module
    /// matches nothing.
    pub fn with_in_app_include<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.in_app_include = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Mark the stack frames of these crates or modules as not the
    /// application's. Each entry is a module path prefix such as
    /// `"sqlx"` or `"myapp::generated"`. [`Config::with_in_app_include`]
    /// wins when both match.
    ///
    /// A build with `debug = "line-tables-only"` names its functions
    /// without their module path, so there an entry cannot take a module of
    /// the application out. Dependencies from the cargo registry and from
    /// git are not in-app in such a build whatever is listed.
    pub fn with_in_app_exclude<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.in_app_exclude = prefixes.into_iter().map(Into::into).collect();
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

    /// The configured path to `monitorio.yaml` (or `cronitor.yaml`), if any.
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

    /// The hook set with [`Config::with_before_send`].
    pub(crate) fn before_send(&self) -> Option<&BeforeSend> {
        self.before_send.as_ref()
    }

    /// The module path prefixes set with [`Config::with_in_app_include`].
    pub fn in_app_include(&self) -> &[String] {
        &self.in_app_include
    }

    /// The module path prefixes set with [`Config::with_in_app_exclude`].
    pub fn in_app_exclude(&self) -> &[String] {
        &self.in_app_exclude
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

fn env_var(suffix: &str) -> Option<String> {
    read_env(&format!("MONITORIO_{suffix}")).or_else(|| read_env(&format!("CRONITOR_{suffix}")))
}

fn read_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}
