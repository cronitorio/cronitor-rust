use std::fmt;

use crate::http::without_url;

/// Errors returned by the Monitor.io SDK.
///
/// The `Display` and `Debug` forms never print the URL of a request: the URL
/// of a ping holds the API key or the ingest key.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The requested monitor does not exist (HTTP 404 from the Monitor API).
    #[error("monitor not found: {0}")]
    MonitorNotFound(String),

    /// The requested Error App does not exist (HTTP 404).
    #[error("error app not found: {0}")]
    ErrorAppNotFound(String),

    /// The requested error group or error event does not exist (HTTP 404).
    #[error("error group not found: {0}")]
    ErrorGroupNotFound(String),

    /// A local configuration problem, e.g. no config path set or an invalid file.
    #[error("config validation error: {0}")]
    ConfigValidation(String),

    /// The API rejected the submitted data (HTTP 400; 422 from the error
    /// tracking API).
    #[error("API validation error: {0}")]
    ApiValidation(String),

    /// No API key is configured for an operation that requires one, or the
    /// error tracking API rejected it (HTTP 401 or 403).
    #[error("authentication error: {0}")]
    Authentication(String),

    /// The API returned an unexpected response.
    #[error("API error: {0}")]
    Api(String),

    /// A transport-level HTTP failure (connection refused, timeout, TLS, ...).
    ///
    /// It prints the scheme, host and port of the request and what went
    /// wrong, and it has no [`source`](std::error::Error::source). The
    /// wrapped `ureq::Error` prints the whole URL, which for a ping holds the
    /// API key or the ingest key: do not log it or send it anywhere as it is.
    #[error("HTTP error: {}", without_url(.0))]
    Http(Box<ureq::Error>),

    /// A filesystem error while reading or writing a config file.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// A JSON (de)serialisation error.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// A YAML (de)serialisation error.
    #[error(transparent)]
    Yaml(#[from] serde_yaml::Error),
}

impl From<ureq::Error> for Error {
    fn from(err: ureq::Error) -> Self {
        Error::Http(Box::new(err))
    }
}

impl From<Box<ureq::Error>> for Error {
    fn from(err: Box<ureq::Error>) -> Self {
        Error::Http(err)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, value): (&str, &dyn fmt::Debug) = match self {
            Self::MonitorNotFound(text) => ("MonitorNotFound", text),
            Self::ErrorAppNotFound(text) => ("ErrorAppNotFound", text),
            Self::ErrorGroupNotFound(text) => ("ErrorGroupNotFound", text),
            Self::ConfigValidation(text) => ("ConfigValidation", text),
            Self::ApiValidation(text) => ("ApiValidation", text),
            Self::Authentication(text) => ("Authentication", text),
            Self::Api(text) => ("Api", text),
            Self::Http(err) => return f.debug_tuple("Http").field(&without_url(err)).finish(),
            Self::Io(err) => ("Io", err),
            Self::Json(err) => ("Json", err),
            Self::Yaml(err) => ("Yaml", err),
        };
        f.debug_tuple(name).field(value).finish()
    }
}

/// Convenience alias for results produced by this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;
