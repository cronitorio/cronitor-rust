//! Official Rust SDK for [Monitor.io](https://monitor.io) (formerly Cronitor).
//!
//! Monitor.io provides end-to-end monitoring for background jobs, websites, APIs and
//! anything else that can send or receive an HTTP request. This crate wraps the
//! [telemetry API](https://monitor.io/docs/telemetry-api) and the
//! [Monitor API](https://monitor.io/docs/monitor-api), and sends errors and
//! messages to Monitor.io's error tracking.
//!
//! The API is blocking. From an async runtime, call it through
//! `tokio::task::spawn_blocking` (or your runtime's equivalent).
//!
//! ```no_run
//! use monitorio::{Client, PingOptions, State};
//!
//! let client = Client::from_env(); // reads MONITORIO_API_KEY (or CRONITOR_API_KEY) etc.
//! let monitor = client.monitor("send-invoices");
//! monitor.ping(PingOptions::new().state(State::Run))?;
//! # Ok::<(), monitorio::Error>(())
//! ```
//!
//! # Error tracking
//!
//! With the ingest key of an Error App ([`Config::with_ingest_key`] or
//! `MONITORIO_INGEST_KEY` / `CRONITOR_INGEST_KEY`), [`Client::capture_error`] and
//! [`Client::capture_message`] send events, and a job run with
//! [`Client::job`] that returns an `Err` or panics sends one bound to its
//! monitor and run. Events are sent from a background thread:
//! call [`Client::flush`] before the process exits.
//!
//! ```no_run
//! use std::time::Duration;
//! use monitorio::{CaptureOptions, Client};
//!
//! let client = Client::from_env(); // reads MONITORIO_INGEST_KEY (or CRONITOR_INGEST_KEY) etc.
//! if let Err(error) = std::fs::read_to_string("orders.csv") {
//!     client.capture_error(&error, CaptureOptions::new().monitor("import-orders"));
//! }
//! client.flush(Duration::from_secs(2));
//! ```
//!
//! An ingest key alone sends both error events and telemetry pings: pings
//! are sent with the API key when one is set, and with the ingest key
//! otherwise. Syncing monitors and every call to the REST API need an API
//! key.
//!
//! # Hosts
//!
//! Pings and error events go to [`Config::ingest_url`], by default
//! `https://ingest.monitor.io`. EU accounts set it to
//! `https://eu.ingest.monitor.io`. When a host does not answer, the request
//! goes to the next host of the region: see [`Config::with_ingest_url`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod api;
mod before_send;
mod capture;
mod client;
mod config;
mod data;
mod error;
mod error_api;
mod hosts;
mod http;
mod ingest;
mod job;
mod monitor;
#[cfg(any(feature = "tracing", feature = "log"))]
mod pii;
#[cfg(any(feature = "tower", feature = "actix"))]
mod request;
mod scope;
mod scrub;
mod stack;
mod tls;
mod util;
mod yaml_config;

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "log")]
pub mod log;
#[cfg(feature = "tower")]
pub mod tower;
#[cfg(feature = "tracing")]
pub mod tracing;

pub use api::{ListOptions, PutOptions};
pub use before_send::{EventHint, EventKind};
pub use capture::{CaptureOptions, Level};
pub use client::{Client, DEFAULT_MONITOR_API_URL, DEFAULT_PING_BASE_URL};
pub use config::{Config, DEFAULT_INGEST_TIMEOUT, DEFAULT_INGEST_URL, DEFAULT_TIMEOUT};
pub use data::MonitorData;
pub use error::{Error, Result};
pub use error_api::{
    ErrorApp, ErrorAppListOptions, ErrorEventsOptions, ErrorGroup, ErrorGroupListOptions,
};
pub use http::USER_AGENT;
pub use job::JobOptions;
pub use monitor::{Monitor, PingOptions, State};
pub use scope::{
    add_breadcrumb, configure_scope, with_scope, Breadcrumb, Scope, ScopeBound, ScopeFutureExt,
    User,
};
pub use yaml_config::{ConfigSummary, DEFAULT_CONFIG_PATH};
