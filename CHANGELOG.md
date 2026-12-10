# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [3.1.0] - 2026-12-09

### Added

- Scopes for attaching contextual data to captured events: `Scope`, `User`, `Breadcrumb`,
  `configure_scope`, `with_scope`, `add_breadcrumb`, and `ScopeFutureExt::bind_scope`
  (`ScopeBound`) for isolating async tasks across polls without requiring a specific async
  runtime.
- Default `contexts.os`, `contexts.device`, and `contexts.runtime` on every captured event
  (overridable by scope contexts of the same name).
- Global panic capture, installed by default by `Client::new` (and `Client::from_env` /
  `Client::default`) and disableable with `Config::with_panic_hook(false)` (with
  `Config::panic_hook()` getter). Chained before any previously installed panic hook,
  deduplicated with `Client::job` panic capture, and explicitly selectable or re-armable
  via `Client::install_panic_hook`.
- Optional `anyhow` Cargo feature adding `Client::capture_anyhow` and
  `Monitor::capture_anyhow`, preserving `error.chain()` and using the error's own captured
  backtrace when available (e.g. with `RUST_LIB_BACKTRACE=1`).
- `Config::with_send_default_pii` / `Config::send_default_pii` (default `false`) controlling
  whether HTTP request integrations include cookies, forwarding headers, `env.REMOTE_ADDR`,
  and automatic `user.ip_address`.
- Optional `tracing` Cargo feature (`cronitor::tracing::layer` / `CronitorLayer`) capturing
  `tracing` events and breadcrumbs, with `error` field exception chains (stack trimmed to
  the caller), Loco `error.msg` controller error mapping, and duplicate-target suppression.
- Optional `log` Cargo feature (`cronitor::log::Logger`) wrapping any `log::Log` to capture
  `ERROR` records as events and `WARN`/`INFO` records as breadcrumbs while forwarding all
  records.
- Optional `tower` and `axum` Cargo features (`cronitor::tower::CronitorLayer` /
  `CronitorService`) binding per-request isolated scopes with scrubbed request metadata,
  sensitive header/query filtering, and `axum` `MatchedPath` transactions and `ConnectInfo`
  client IPs.
- Optional `actix` Cargo feature (`cronitor::actix::Cronitor`) providing an `actix-web`
  middleware that binds per-request scopes with scrubbed request metadata and route
  transactions and captures 5xx `actix_web::Error` responses.

### Changed

- Panics inside `Client::job` are captured at level `fatal` (keeping the `"job panicked"`
  value for non-string payloads).
- Oversized (>900 KB) event trimming also drops breadcrumbs (oldest first, skipped when
  dropping them cannot reach the limit) and contexts (largest non-default contexts before
  default `os`/`device`/`runtime`) before trimming stack frames.

## [3.0.0] - 2026-12-05

This release adds error tracking and makes the SDK work like the Python, Ruby and JS
SDKs. See "Upgrading to 3.0" in the README.

### Breaking changes

- `Client::with_ping_base_url` is removed. Pings go to `{ingest_url}/p`; set the host with
  `Config::with_ingest_url` (`CRONITOR_INGEST_URL`, default `https://cronitor.link`), which
  moves pings and error events together. EU accounts set `https://eu.cronitor.link`.
- `Client::ping_base_url` returns a `String`, `{ingest_url}/p`.
- `ConfigSummary` has an `errors` field with the number of monitors under the `errors:` key
  of `cronitor.yaml`. It is part of `total()` and of the `Display` text, so the
  `validate_config` and `apply_config` log line reads
  `6 monitors (3 jobs, 1 checks, 1 heartbeats, 1 errors) validated.`
- Log lines about failed pings do not include the request URL, which holds the API key.
- The `fail` and `complete` messages that `Client::job` sends are cut to 2000 characters.
- With an ingest key set, a job that returns an `Err` or panics sends an error event after
  its `fail` ping and waits up to 2 seconds for it to be sent before it returns.

### Added

- Error tracking. Set an Error App's ingest key (`Config::with_ingest_key` or
  `CRONITOR_INGEST_KEY`) to send errors and messages to Cronitor with
  `Client::capture_error`, `Client::capture_message` and the same methods on `Monitor`.
  `CaptureOptions` sets the monitor, series, level, tags, extra data and fingerprint.
  Events are sent from a background thread with a bounded queue; `Client::flush` waits
  for them. Without an ingest key nothing is sent.
- `Client::job` sends one unhandled error event after the `fail` ping when the job
  returns an `Err` or panics, bound to the same monitor and run series. Turn it off with
  `Config::with_capture_exceptions(false)` or `JobOptions::capture_exceptions(false)`.
  Captures made on the job's thread are bound to its monitor and run.
- `Config::with_ingest_url` (`CRONITOR_INGEST_URL`, default `https://cronitor.link`), the
  host for telemetry pings and error events.
- `Config::with_ingest_timeout` (`CRONITOR_INGEST_TIMEOUT`, default 5 seconds) for each
  ping and error event, and `Config::with_release` (`CRONITOR_RELEASE`). Pings keep the
  5 second default; `timeout` applies to Monitor API calls.
- `ErrorApp` and `ErrorGroup` REST clients: `Client::create_error_app`,
  `Client::list_error_apps`, `Client::error_app`, `Client::list_error_groups` and
  `Client::error_group`, with the new `Error::ErrorAppNotFound` and
  `Error::ErrorGroupNotFound`.

## [2.0.1] - 2026-12-02

### Changed

- README documents that `.metric(name, value)` accepts any metric name and value.

## [2.0.0] - 2026-12-02

### Changed

- HTTPS connections use `rustls` with the `aws-lc-rs` crypto provider by default (feature
  `aws-lc-rs`) and offer the `X25519MLKEM768` hybrid post-quantum key exchange first.
  Building from source requires a C compiler (and CMake on targets without `aws-lc-sys`
  pregenerated bindings and `cc`-based build support).
- Added the `ring` feature (`default-features = false, features = ["ring"]`, without
  post-quantum key exchange) for applications that enable `rustls/ring` and call
  `rustls::ClientConfig::builder()` without installing a process default via
  `rustls::crypto::ring::default_provider().install_default()`.

### Migrating from 1.x

This is a breaking change. HTTPS now uses `rustls` with the `aws-lc-rs` provider by default and offers the `X25519MLKEM768` hybrid post-quantum key exchange. Building from source requires a C compiler (and CMake on targets without `aws-lc-sys` pregenerated bindings).

Applications that enable `rustls`' `ring` feature themselves and call `rustls::ClientConfig::builder()` without setting a provider will panic. Fix: call `rustls::crypto::ring::default_provider().install_default()` (or the `aws-lc-rs` one) at startup, or depend on the SDK with `default-features = false, features = ["ring"]` (no post-quantum key exchange in that mode).

## [1.0.0] - 2026-09-09

### Added

- Initial release of the official Cronitor Rust SDK.
- The `User-Agent` header includes the crate version, for example `cronitor-rust/1.0.0`.
- `Config` read from `CRONITOR_API_KEY`, `CRONITOR_API_VERSION`, `CRONITOR_ENVIRONMENT`,
  `CRONITOR_TIMEOUT` and `CRONITOR_CONFIG`, with builder-style overrides.
- `Client` with overridable ping and Monitor API base URLs, retries with exponential
  backoff on connection errors and 5xx responses.
- `Monitor` with `ping`, `ok`, `pause`, `unpause`, `delete` and `fetch`.
- `Client::list`, `Client::put`, `Client::put_yaml` and `Client::as_yaml`.
- `Client::job` wrapper sending run/complete/fail telemetry with duration metrics, and
  `Client::sync_monitors` for queued monitor attributes.
- YAML configuration helpers: `read_config`, `validate_config`, `apply_config` and
  `generate_config`.
