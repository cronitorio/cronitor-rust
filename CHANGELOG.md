# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [3.3.0] - 2026-12-15

- Send `User-Agent: monitorio-rust/<version> (<os>/<arch>)` with every request. Added `monitorio::user_agent()`; `USER_AGENT` stays the `monitorio-rust/<version>` token.

## [3.2.1] - 2026-12-12

- Complete Monitor.io brand rename (`MonitorioLayer`, `MonitorioService`, `MonitorioMiddleware`) and docs.

## [3.2.0] - 2026-12-12

Initial release of the `monitorio` crate (matching `cronitor-sdk` 3.2.0), the official
Rust SDK for Monitor.io.

### Added

- `MONITORIO_*` environment variables (`MONITORIO_API_KEY`, `MONITORIO_API_VERSION`,
  `MONITORIO_ENVIRONMENT`, `MONITORIO_TIMEOUT`, `MONITORIO_CONFIG`, `MONITORIO_INGEST_KEY`,
  `MONITORIO_INGEST_URL`, `MONITORIO_INGEST_TIMEOUT`, `MONITORIO_RELEASE`), each falling
  back to the corresponding `CRONITOR_*` environment variable when unset or empty.
- An ingest key alone sends job pings: `Monitor::ping` and `Client::job` use the ingest key
  (`Config::with_ingest_key`, `MONITORIO_INGEST_KEY` / `CRONITOR_INGEST_KEY`) when no API key is set. With an API key,
  pings are sent with it as before, and `Monitor::with_api_key` still wins. Syncing monitors
  and every call to the REST API still need an API key.
- Pings and error events go to the next of Monitor.io's hosts when one does not answer (a DNS,
  connection or TLS failure, or a timeout): `ingest.monitor.io`, `cronitor.link`, then
  `monitor.io`; for EU accounts `eu.ingest.monitor.io`, then `eu.cronitor.link`. A host that
  answered after an earlier one did not is tried first for the next 5 minutes. Any other
  ingest URL, such as a proxy, is the only host that is tried.

### Changed

- Published as crate `monitorio` (library name `monitorio`, imported as `use monitorio::...`).
- `USER_AGENT` and the error-tracking SDK name are now `monitorio-rust/<version>` and
  `monitorio-rust`.
- `DEFAULT_CONFIG_PATH` is now `./monitorio.yaml`, with automatic fallback to `./cronitor.yaml`
  when no config path is explicitly configured and `./monitorio.yaml` does not exist.
- The default ingest URL (`DEFAULT_INGEST_URL`) is `https://ingest.monitor.io`, and
  `DEFAULT_PING_BASE_URL` is `https://ingest.monitor.io/p`. EU accounts set the ingest URL to
  `https://eu.ingest.monitor.io`; `https://eu.cronitor.link` still works and is treated the
  same.
- The default REST API base URL (`DEFAULT_MONITOR_API_URL`) is
  `https://monitor.io/api/monitors`; it was `https://cronitor.io/api/monitors`. Paths and
  authentication are the same, and `Client::with_monitor_api_url` still overrides it. REST
  calls go to that one host, with the retries they had.
- A ping that gets no connection to one of Cronitor's hosts is no longer retried on that
  host: it goes to the next host at once, and it fails when none of them answers, after one
  request to each. Retries of `5xx` responses, and all retries of a ping to any other ingest
  URL, are unchanged.
- The error that `Monitor::ping` logs without a key names both keys.
- A failed ping that `Client::job` logs has `<key>` in place of the API key or ingest key
  (it was `<api key>`).
## [3.1.0]

**Group hashes change.** The fixes under "Grouping" change what Cronitor hashes for an
error, so an error that 3.0.0 sent to one group goes to a new group after the upgrade. The
old group stops receiving events and can be resolved.

**A panic hook is installed by default.** From 3.1.0, `Client::new` (and
`Client::from_env` / `Client::default`) installs a process-wide panic hook that reports
every panic to Cronitor, before the panic hook that was there. To keep 3.0.0's behavior,
create the client with `Config::with_panic_hook(false)`.

### Added

- `Config::with_before_send`: a hook that gets every error and message event (with an
  `EventHint` that names its `EventKind`) before it is sent and returns it, changed, or
  `None` to drop it. A hook that panics drops the event with a warning.
- Scopes for attaching contextual data to captured events: `Scope`, `User`, `Breadcrumb`,
  `configure_scope`, `with_scope`, `add_breadcrumb`, and `ScopeFutureExt::bind_scope`
  (`ScopeBound`) for isolating async tasks across polls without requiring a specific async
  runtime. A scope keeps the newest 50 breadcrumbs, as many as Cronitor stores.
- Default `contexts.os`, `contexts.device`, and `contexts.runtime` on every captured event
  (overridable by scope contexts of the same name).
- Global panic capture, installed by default by `Client::new` (and `Client::from_env` /
  `Client::default`) and disableable with `Config::with_panic_hook(false)` (with
  `Config::panic_hook()` getter). Chained before any previously installed panic hook,
  deduplicated with `Client::job` panic capture, and explicitly selectable or re-armable
  via `Client::install_panic_hook`.
  The hook queues the event and returns. It waits for the event (up to 2 seconds) only
  where the process is about to end: on the main thread and with `panic = "abort"`. A
  panic inside `Client::job` is waited for by the job, after its `fail` ping.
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
- `Config::with_in_app_include` and `Config::with_in_app_exclude` take module path
  prefixes (`"mylib"`, `"myapp::generated"`) whose frames are, or are not, the
  application's, whatever the default rule says. Include wins over exclude. In a build
  with `debug = "line-tables-only"`, where function names have no module path, an include
  entry for a whole crate matches by the crate's directory in the cargo registry.

### Grouping

- Every stack frame with a Rust path has a `module` (`myapp::jobs` for `myapp::jobs::run`),
  which Cronitor groups by instead of the file path. In 3.0.0 the group of an error
  depended on the directory the process was started from. `filename` no longer depends on
  the working directory or the build directory either (`src/jobs/import.rs`), and
  `abs_path` is absolute.
- Function names are normalized before they are sent: `{closure#3}` and the `{{closure}}`
  of Rust 1.75 are both `{closure}`, generic arguments and a trailing `::h<hash>` are
  removed, and a method is `myapp::Worker::run` for every compiler. In 3.0.0 a group
  changed with the compiler version, with a closure added earlier in the same function and
  with a changed type argument. The name as the compiler wrote it is sent as
  `raw_function` when it differs.
- `in_app` is decided by the source file and then by the crate. Frames from the Rust
  toolchain, the cargo registry and git dependencies are not in-app, nor are the standard
  library and a default list of runtime and framework crates (`tokio`, `futures`, `hyper`,
  `tower`, `axum`, `actix`, `rayon`, `serde`, `tracing` and their families, among others).
  In 3.0.0 a release build without debug information had every dependency in-app, and a
  release build with `debug = "line-tables-only"` had most application frames not in-app,
  because inlined functions have names without a path there.
- The SDK's own frames are removed by their source file as well as by their name, so the
  inlined `capture_error<...>` and `job_with<...>` frames of an optimized build no longer
  appear in the stack.
- A stack with no in-app frame is not sent. A binary built with `strip = true` has no
  function names, and its events carried a stack of `<unknown>` and C library frames that
  put every error of the program into one group. Such an event now has no `stacktrace`,
  and Cronitor groups it by its type and message.
- A `dyn Error` is named `Error` unless its `Debug` form starts with the name of a type or
  enum variant (`ParseIntError { .. }`, `NotFound(..)`, `DiskFull`). In 3.0.0 the first
  word of the `Debug` form was the type, so an error whose `Debug` prints its message
  (`user 12345 not found`) had the type `user`, and one that starts with an id had a
  group for every id.

### Changed

- `tracing` and `log`: with `send_default_pii` off, e-mail and IP addresses in breadcrumb
  messages, breadcrumb text fields and messages of events made from log records are
  `[Filtered]`. Breadcrumb fields named like credentials are `[Filtered]`, and credentials
  in breadcrumb field text are filtered.

- HTTP request data (`tower`, `axum`, `actix`): with `send_default_pii` off, every query
  value is `[Filtered]` and only the names are sent. Header values that are URLs
  (`Referer`, ...) get the same query filter and lose their user info. `otp`, `pin` and
  `ssn` are credential names. Header, cookie and query values are cut to 4000 characters.

- The ingest key is sent in the `Authorization` header (`Sentry sentry_key=…`) instead of
  `X-Sentry-Auth`. The HTTP client logs every request with its headers at `DEBUG` and hides
  only `Authorization` and `Cookie`, so an application logging at `DEBUG` printed the key.
- Credentials in the text of errors, messages, panics and breadcrumb messages are replaced
  with `[Filtered]` before the event is sent: `Bearer` and `Basic` tokens, URL user info,
  and `name=value` or `name: value` with the name of a credential. Cronitor removed these
  on its side already; now they do not leave the machine. E-mail addresses are not masked.
- The same credentials are replaced in ping messages: the `fail` message that `Client::job`
  builds from an error or a panic, the `complete` message built from the return value, and
  a message set with `PingOptions::message`. The message stays cut to 2000 characters.
- A panic inside `Client::job` is captured at level `fatal` (keeping the `"job panicked"`
  value for non-string payloads). It was `error`, the same as a job that returned an
  `Err`. An alert rule on `level: [fatal]` now matches job panics. With the panic hook on
  (the default) the event comes from the hook, with the mechanism `panic`; with
  `Config::with_panic_hook(false)` it comes from the job, with the mechanism
  `cronitor.job`.
- The event of a job that returned an `Err` has the error's causes in its value when the
  error prints them in its alternate (`{:#}`) form, as `anyhow::Error` and `eyre::Report`
  do: `nightly import: read orders.csv: No such file or directory` instead of
  `nightly import`. Other errors are sent as before, and so is the `fail` ping.
- `Client::flush` returns `true` only when Cronitor accepted every event queued since the
  last call. In 3.0.0 it returned `true` as soon as the queue was empty, also when the
  events in it had been rate limited, rejected or lost to a network error, which is not
  what the README said. A caller that treats `false` as "timed out" now also gets it for
  lost events.
- The stack of an event is recorded where the error is captured and resolved (function
  names, files, source lines) on the background thread that sends it. In 3.0.0 the first
  `capture_error` of a process blocked its caller for 130 to 440 ms while the process
  read its own debug information; it now returns in under a millisecond.
- Events are trimmed to what Cronitor stores: 200 KB of JSON (the size every Cronitor SDK uses) and 170 KB compressed, where
  3.0.0 trimmed at 900 KB. Between the two sizes the server removed all of `extra` from
  an event without a trace. An oversized event loses its source context first, then
  `extra`, then breadcrumbs (oldest first, skipped when dropping them cannot reach the
  limit), then contexts (the largest first, the default `os`, `device` and `runtime`
  last), then all but the last 20 frames, then the remaining breadcrumbs, and
  `extra._trimmed` says so.
- An `extra` value is cut to the 1000 characters that Cronitor keeps of it (a value that
  is not a string is kept as the start of its JSON text), and at most 49 values are sent.
  `extra._trimmed` says how many values were cut or left out. This holds for the values
  of a scope too; the values of the capture call come first.
- The event queue holds at most about 20 MB of events as well as at most 1000 events. In
  3.0.0 only the count was bounded: with an ingest host that did not answer, 1000 large
  events held more than 800 MB. An event that does not fit is dropped and counted by
  `Client::flush`.

### Fixed

- Documentation: the `capture_error` docs showed `error.as_ref()` for an `anyhow` error,
  which does not compile (`&*error` does); `ErrorGroupListOptions::status` listed
  `unresolved`, the statuses are `open`, `resolved` and `ignored`; the crate description
  and the crate-level docs now mention error tracking; the README says that Rust 1.75 needs
  the dependency versions of the committed `Cargo.lock`, that a process which aborts sends
  no `fail` ping, and what each build profile gives a stack frame.
- The published crate no longer contains `.github/`, `.cargo/config.toml` and
  `.gitignore`.
- Envelopes are sent with `User-Agent: cronitor-rust/<version>`, as pings and API calls
  are. They were sent with `cronitor-rust` and no version.
- The API key is no longer printed by the SDK's own types. `Error::Http`, which a failed
  ping returns, printed the request URL in its `Display` and `Debug` forms, and the URL of
  a ping holds the API key; it now prints the scheme, host and port and what went wrong
  (`HTTP error: https://cronitor.link: Connection Failed: ...`), and it no longer has a
  `source()`, because the wrapped `ureq::Error` prints the URL too. The `Debug` forms of
  `Config`, `Client`, `Monitor`, `ErrorApp` and `ErrorGroup` print `"[redacted]"` for an
  API key or ingest key. If you logged one of these with 3.0.0 or earlier, the key is in
  that log.
- A job that caught a panic itself and then failed with another panic passed on by
  `std::panic::resume_unwind` (the panic of a joined thread or task) sent the second
  panic's message with the first panic's stack. The recorded stack is now used only for
  the panic it was recorded for, and is dropped when the job ends.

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
