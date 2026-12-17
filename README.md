<p>
  <a href="https://monitor.io">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://cdn.cronitor.io/static/img/monitorio-logo-dark.svg">
      <source media="(prefers-color-scheme: light)" srcset="https://cdn.cronitor.io/static/img/monitorio-logo-light.svg">
      <img alt="Monitor.io" src="https://cdn.cronitor.io/static/img/monitorio-logo-light.svg" width="222" height="28">
    </picture>
  </a>
</p>

# Monitor.io Rust Library
![Test](https://github.com/monitor-io/monitorio-rust/workflows/Test/badge.svg)

> Moved from `cronitorio/cronitor-rust` ([`cronitor-sdk`](https://crates.io/crates/cronitor-sdk) on crates.io).

[Monitor.io](https://monitor.io/) is production monitoring for developers and their agents — error tracking, cron and background job monitoring, uptime checks, heartbeats, web analytics, and status pages in one tool. Use the Rust SDK to capture errors, monitor background jobs and scheduled tasks, send custom telemetry, and configure monitors via the API. See the [Monitor.io docs](https://monitor.io/docs) for full reference guides.

In this guide:

- [Installation](#installation)
- [Monitoring Background Jobs](#monitoring-background-jobs)
- [Sending Telemetry Events](#sending-telemetry-events)
- [Error Tracking](#error-tracking)
- [Configuring Monitors](#configuring-monitors)
- [Package Configuration & Env Vars](#package-configuration)
- [Upgrading to 3.0](#upgrading-to-30)
- [Roadmap](#roadmap)
- [Contributing](#contributing)

## Installation

```
cargo add monitorio
```

or add it to your `Cargo.toml`:

```toml
[dependencies]
monitorio = "3"
```

Import it as `use monitorio::...`.

The crate requires Rust 1.75 or later. That is tested with the dependency versions in this repository's `Cargo.lock`. Cargo 1.75 does not look at the compiler version when it picks dependency versions, so a new project on an old compiler can get dependencies that need a newer one (on 1.75, `icu_collections` 2.x fails to build: it needs the 2024 edition). If a dependency fails for that reason, pin it to the version in this repository's `Cargo.lock` with `cargo update -p <crate> --precise <version>`.

The API is blocking; from an async runtime call it through `tokio::task::spawn_blocking` (or your runtime's equivalent):

```rust
let client = monitorio::Client::from_env();
let result = tokio::task::spawn_blocking(move || {
    client.job("send-invoices", || send_invoices())
}).await?;
```

### TLS

HTTPS uses `rustls` with the `aws-lc-rs` crypto provider by default and offers `X25519MLKEM768` hybrid post-quantum key exchange. Building requires a C compiler (and CMake on targets without `aws-lc-sys` prebuilt bindings).

If your application enables `rustls`'s `ring` feature and calls `rustls::ClientConfig::builder()`, either install a process default (`rustls::crypto::ring::default_provider().install_default()`) or depend on `monitorio` with `default-features = false, features = ["ring"]` (no post-quantum key exchange in that mode).

## Monitoring Background Jobs

#### Manual Integration

`Client::job` is a lightweight way to monitor any background task regardless of how it is executed. It sends telemetry events before calling your closure and after it returns. If your closure returns an `Err` (or panics) a `fail` event is sent, and the result (or panic) is passed back to you unchanged.

A process that ends without unwinding sends no `fail` event: a binary built with `panic = "abort"`, a panic during another panic, `std::process::abort`, `std::process::exit` inside the closure, or a signal that kills the process. Monitor.io then has a `run` event with no end for that job.

```rust
use monitorio::{Client, Config};

// your api keys can found here - https://monitor.io/settings/api
let client = Client::new(Config::from_env().with_api_key("apiKey123"));

// Wrap any closure to monitor it.
// If no monitor matches the provided key, one will be created automatically.
let sent: Result<usize, std::io::Error> = client.job("send-invoices", || {
    // ... send the invoices ...
    Ok(42)
});
```

The closure's `Ok` value is sent as the `complete` message (via its `Debug` form) and the `Err` value's `Display` form as the `fail` message. Use `JobOptions::log_output(false)` to keep the return value out of the message. Credentials in a ping message (the job's or one you set with `PingOptions::message`) are replaced with `[Filtered]` before the ping is sent, as in error events: `Bearer` and `Basic` tokens, URL user info, and `name=value` with the name of a credential. Other text, such as e-mail addresses, is sent as written.

#### You can provide monitor attributes that will be synced when your app starts

To sync attributes, provide an API key with monitor:write privileges. Attributes are queued when the job runs and sent with a single `put` request when you call `sync_monitors`; the library never spawns a background thread for this, so call it once at startup or from a deploy step.

```rust
use monitorio::{Client, Config, JobOptions};
use serde_json::json;

// Copy your SDK Integration key from https://monitor.io/app/settings/api
let client = Client::new(Config::new().with_api_key("apiKey123"));

let options = JobOptions::new("send-invoices")
    .attributes(json!({"schedule": "0 8 * * *", "notify": ["devops-alerts"]}));

let result: Result<(), String> = client.job_with(options, || {
    // ...
    Ok(())
});

// Send the queued attributes to Monitor.io.
client.sync_monitors()?;
```

## Sending Telemetry Events

If you want to send heartbeat events, or want finer control over when/how [telemetry events](https://monitor.io/docs/telemetry-api) are sent for your jobs, you can create a monitor instance and call the `ping` method.

```rust
use monitorio::{Client, Config, PingOptions, State};

// your api keys can found here - https://monitor.io/settings/api
let config = Config::new()
    .with_api_key("apiKey123")
    // optionally, set an environment
    .with_environment("staging");
let client = Client::new(config);

let monitor = client.monitor("heartbeat-monitor");
monitor.ping(PingOptions::new())?; // send a heartbeat event

// optional params are set with builder methods.
// for a complete list see https://monitor.io/docs/telemetry-api#parameters
monitor.ping(
    PingOptions::new()
        .state(State::Run) // Run|Complete|Fail used to measure lifecycle of a job, Ok used for manual reset only.
        .message("") // message that will be displayed in alerts as well as monitor activity panel on your dashboard.
        .metric("duration", 100) // how long the job ran (complete|fail only). Monitor.io will calculate this when not provided
        .metric("count", 4500) // if your job is processing a number of items you can report a count
        .metric("error_count", 10) // the number of errors that occurred while this job was running
        .metric("queue_depth", 12)
        .metric("quality_score", 0.97),
)?;
```

`.metric(name, value)` accepts any metric name and value.

A ping is sent with the API key, or without one with the ingest key (see [Error Tracking](#error-tracking)). If neither is configured, `ping` logs an error (through the [`log`](https://docs.rs/log) facade) and returns `Ok(())` without sending anything, so a missing key never breaks your job.

## Error Tracking

Monitor.io captures errors and messages natively, with no extra dependency. Events are sent from a background thread, so your application is never slowed down or interrupted by the network: each request times out after the ingest timeout (default 5 seconds), and no capture call ever panics or returns an error. A send that fails is logged as a warning once; later failures are not logged until a send succeeds.

Set the ingest key of an Error App created in the Monitor.io dashboard or with `Client::create_error_app`. The ingest URL is optional and defaults to `https://ingest.monitor.io`. It is the host for both telemetry pings and error events, so setting it once moves both. EU accounts set it to `https://eu.ingest.monitor.io` (`https://eu.cronitor.link` still works and is treated the same):

```rust
use monitorio::{Client, Config};

let config = Config::from_env()
    .with_ingest_key("<ingest_key>")                  // or MONITORIO_INGEST_KEY (fallback: CRONITOR_INGEST_KEY)
    // .with_ingest_url("https://eu.ingest.monitor.io") // EU accounts only, or MONITORIO_INGEST_URL
    .with_environment("production")                    // optional, or MONITORIO_ENVIRONMENT
    .with_release("2.4.1");                            // optional, or MONITORIO_RELEASE
let client = Client::new(config);
```

An ingest key alone sends both error events and job pings: `Client::job` and `Monitor::ping` use it when no API key is set. Syncing monitors (`sync_monitors`, `put`, the YAML configuration) and every other call to the REST API need an API key.

When a host does not answer (a DNS, connection or TLS failure, or a timeout), the request goes to the next host at once: `ingest.monitor.io`, then `cronitor.link`, then `monitor.io`; for EU accounts `eu.ingest.monitor.io`, then `eu.cronitor.link`. A response of any status ends that. A host that answered after an earlier one did not is tried first for the next 5 minutes. Any other ingest URL, such as a proxy, is the only host that is tried.

#### Capturing errors and messages

```rust
use monitorio::{CaptureOptions, Level};
use serde_json::json;

if let Err(err) = import_orders() {
    client.capture_error(
        &err,
        CaptureOptions::new()
            .monitor("import-orders")
            .level(Level::Error)
            .tag("region", "us-east-1")
            .extra("batch", 42)
            .fingerprint(["import-orders", "timeout"]),
    );
}

client.capture_message(
    "Disk 90% full",
    CaptureOptions::new()
        .level(Level::Warning)
        .tag("host", "worker-1")
        .extra("mount", json!({"path": "/var"}))
        .fingerprint(["disk-space-warning"]),
);

// bound to a monitor and its environment
let monitor = client.monitor("import-orders");
monitor.capture_message("Import finished with warnings", CaptureOptions::new().level(Level::Warning));
```

`capture_error` takes any `std::error::Error` (pass a boxed or `anyhow` error as `&*err`). Both methods return the event id, or `None` if nothing was queued (for example when no ingest key is configured). The level defaults to `Error` for errors and `Info` for messages. Events include the error's `source()` chain (at most 10, oldest cause first), stack frames with five lines of source context when the source file is readable, default `os`/`device`/`runtime` contexts, the hostname, release, and environment. Rust errors carry no stack trace, so the frames are those of the code that called `capture_error`. Local variables are not captured because Rust stack frames carry no runtime variable information (reading them is not possible without unsafe DWARF unwinding). `fingerprint` takes a list of strings for custom grouping (a one-element array for a single string); omit it to use Monitor.io's default grouping.

Monitor.io groups an error by the frames that belong to your application ("in-app" frames) and shows the newest of them as the place of the error. A frame is in-app unless its source file belongs to the Rust toolchain, the cargo registry or a git dependency, or its crate is the standard library or a common runtime or framework crate (`tokio`, `futures`, `hyper`, `tower`, `axum`, `actix`, `rayon`, `serde`, `tracing` and their families, among others). To change that for a crate or a module, list module path prefixes:

```rust
use monitorio::{Client, Config};

let config = Config::from_env()
    .with_in_app_include(["mylib"])                       // a dependency that is your own code
    .with_in_app_exclude(["sqlx", "myapp::generated"]);   // not yours, or not interesting
let client = Client::new(config);
```

A build with `debug = "line-tables-only"` names functions without their module path. There an entry for a whole crate (`"mylib"`) still includes the crate when it comes from the cargo registry or from git, because its files are in a directory of that name; an entry for a module (`"myapp::generated"`) matches nothing.

What a stack frame has depends on the build profile:

| build | frames have | in-app is decided by |
|-------|-------------|----------------------|
| `debug = true` (the `dev` profile) | function with its module, file, line, source lines | file, then crate |
| release with `debug = "line-tables-only"` | function without its module, file, line, source lines | file |
| release without debug information | function with its module; inlined functions are missing | crate |
| `strip = true` | nothing | no stack is sent: the error is grouped by its type and message |

For file names and line numbers in a release build, set `debug = "line-tables-only"` (or `debug = true`) in your release profile. The same error is in a different group for each of these builds, because the frames differ.

Before an event leaves the machine, three shapes of credentials in the text of errors, messages, panics and breadcrumb messages are replaced with `[Filtered]`: the token after `Bearer` or `Basic`, the user and password of a URL (`postgres://app:hunter2@db`), and the value of `name=value` or `name: value` when the name is that of a credential (`token`, `password`, `api_key`, `secret`, `authorization`, `otp`, `pin`, `ssn` and similar). E-mail addresses and other personal data in that text are sent as written. `extra`, tags and the user are sent as you set them.

To change or drop events yourself, set a `before_send` hook. It gets every error and message event of the client (captures, panics, failed jobs, log records) once, as the JSON object Monitor.io receives, with its stack frames and after the filters above. It returns the event, changed or not, or `None` to drop it. It is not called for telemetry pings. The hook runs on the client's background thread. If it panics, the event is dropped and a warning is logged; the panic never reaches your application.

```rust
use monitorio::{Client, Config};
use serde_json::Value;

let client = Client::new(Config::from_env().with_before_send(|mut event, _hint| {
    if let Some(Value::Object(extra)) = event.get_mut("extra") {
        extra.remove("customer_note");
    }
    Some(event)
}));
```

Queued events are sent by a background thread that does not outlive the process. Call `client.flush(Duration::from_secs(2))` before the process exits, for example at the end of `main` or of a serverless handler. It returns `true` when every event queued since the last `flush` was sent in time and accepted by Monitor.io, and `false` when the timeout passed first or an event was lost (rate limited, rejected, not delivered, or dropped because the queue was full).

#### Capturing `anyhow` errors

Enable the optional `anyhow` feature to capture `anyhow::Error` values directly with `Client::capture_anyhow` and `Monitor::capture_anyhow`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["anyhow"] }
```

```rust
use monitorio::CaptureOptions;

if let Err(err) = load_orders() {
    client.capture_anyhow(&err, CaptureOptions::new());
}
```

`capture_anyhow` records the full `error.chain()` (oldest cause first). When the error carries a captured backtrace (for example when running with `RUST_LIB_BACKTRACE=1`), the event uses that backtrace from where the error was created or given context, stripping `anyhow` and `?`/`From` frames on top. Otherwise it falls back to the stack at the `capture_anyhow` call site.

#### Scope, users, breadcrumbs and contexts

Attach ambient context to captured events with the process-wide scope or isolate temporary changes with `with_scope`. Scope fields (user, tags, extra data, contexts, breadcrumbs, transaction, fingerprint and level) are merged into every captured event—including job failures and panics—with per-call `CaptureOptions` taking precedence over scope values. Scope `level` applies only to handled events (unhandled panics and job failures keep their own severity), and reserved `cronitor.monitor`/`cronitor.series` tags on a scope are ignored.

Outside `with_scope` or `bind_scope`, `configure_scope` modifies the **process-wide** base scope shared by all threads. Use `configure_scope` at startup for process-wide defaults; for per-request or per-task data (such as users, transactions, or request IDs in a multi-threaded server), use `with_scope` (sync) or `bind_scope` (async).

```rust
use monitorio::{add_breadcrumb, configure_scope, with_scope, Breadcrumb, CaptureOptions, Level, User};
use serde_json::json;

// Process-wide defaults (shared across all threads)
configure_scope(|scope| {
    scope.set_tag("service", "billing");
    scope.set_context("deployment", json!({"region": "us-east-1"}));
});

// Per-request / per-task isolation on the current thread
with_scope(
    |scope| {
        scope.set_user(Some(User::new().id("42").email("ada@example.com")));
        scope.set_transaction(Some("POST /checkout".into()));
        scope.set_tag("order_id", "ord_123");
    },
    || {
        add_breadcrumb(
            Breadcrumb::new("Loaded cart")
                .category("checkout")
                .level(Level::Info)
                .data("items", 3),
        );
        client.capture_message("Payment retried", CaptureOptions::new());
    },
);
```

Every event includes default `contexts.os`, `contexts.device`, and `contexts.runtime` entries; setting a scope context with the same name overrides the default. Breadcrumbs keep the newest 50 entries (as many as Monitor.io stores) in oldest-first order.

For async tasks, bind a `Scope` to a future with `ScopeFutureExt::bind_scope`. The bound scope is active on the polling thread for each poll, restored afterwards (including on panic), and preserves mutations made by the task across polls:

```rust
use monitorio::{add_breadcrumb, Breadcrumb, Scope, ScopeFutureExt, User};

let mut scope = Scope::current();
scope.set_user(Some(User::new().id("42")));
scope.set_tag("request_id", "req_abc");

tokio::spawn(
    async move {
        add_breadcrumb(Breadcrumb::new("Processing request"));
        handle_request().await;
    }
    .bind_scope(scope),
);
```

A scope does not follow work that leaves the current thread or future by itself. Code in `tokio::spawn` without `bind_scope`, `tokio::task::spawn_blocking`, actix-web's `web::block`, or a `std::thread` sees the **process-wide** scope, and what it sets there (a user, tags, breadcrumbs) appears on every later event of the process, including those of other requests. Carry the scope over:

```rust
use monitorio::{with_scope, Scope};

let scope = Scope::current();
tokio::task::spawn_blocking(move || {
    with_scope(|current| *current = scope, || {
        // captures, breadcrumbs and `configure_scope` here use the copy
        do_blocking_work()
    })
});
```

#### Global panic capture

Since 3.1.0, creating a client with `Client::new` (including `Client::from_env()` and `Client::default()`) installs a process-wide panic hook by default. Turn it off with `Config::with_panic_hook(false)` (below).

```rust
let client = monitorio::Client::from_env();
```

When any thread panics (and the hook's client has an ingest key), the hook sends one `fatal` unhandled event (`mechanism.type = "panic"`) containing the panic message, stack frames starting at the panic site, and the active scope on the panicking thread (including scopes bound with `bind_scope`). The event is queued and sent by the background thread: the hook does not hold a thread that goes on after the panic, such as a worker of an async runtime or a thread whose panic is caught. It waits for the event, for up to 2 seconds, only where the process is about to end: on the main thread, and in a build with `panic = "abort"`. If your program ends for another reason soon after a panic on another thread, call `client.flush` first. An async runtime with the `current_thread` flavor runs its tasks on the main thread, so a panicking task there is waited for. The hook is chained before any previously installed panic hook, so the previous hook still runs for every panic, and creating multiple clients never adds extra hook layers.

To opt out of automatic panic hook installation for a client, pass `with_panic_hook(false)`:

```rust
use monitorio::{Client, Config};

let client = Client::new(Config::from_env().with_panic_hook(false));
```

When `with_panic_hook(false)` is set, `Client::new` neither installs the panic hook nor changes the client used by an already installed hook.

When multiple clients are created, the hook uses the most recently created client that has `panic_hook` enabled—unless a client was chosen explicitly with `client.install_panic_hook()`, in which case that explicit choice always wins and keeps winning over subsequent `Client::new` calls (until another explicit `install_panic_hook()` call replaces it). Call `client.install_panic_hook()` to pick a specific client or to re-arm the hook if another library replaced the process panic hook, without double-sending:

```rust
client.install_panic_hook();
```

By default (with the global panic hook enabled), a panic inside `Client::job` is reported by the hook even if an error with the same text was already captured in that run, and `Client::job` does not send a second event. When opted out with `Config::with_panic_hook(false)`, the job's own panic capture sends the event instead and skips panics whose message matches an error already captured in that run.

#### Integrations

Each framework and logging integration is behind an optional Cargo feature so unused dependencies are not pulled into your build. The default build (and `anyhow`, `tracing`, `log`, and `tower`) requires Rust 1.75; with Cargo's MSRV resolver, `axum 0.8.4` and `actix-web 4.12.1` also build on 1.75, while the latest `axum 0.8.x` (0.8.9+) requires Rust 1.80 and the latest `actix-web 4.x` (4.22.0+) requires Rust 1.89.

##### `tracing`

Enable the `tracing` feature to attach `monitorio::tracing::layer(client)` to a `tracing_subscriber::Registry`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["tracing"] }
```

```rust
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

let client = monitorio::Client::from_env();
tracing_subscriber::registry()
    // keep `ureq` at INFO or higher: see below
    .with(Targets::new().with_default(LevelFilter::DEBUG).with_target("ureq", LevelFilter::INFO))
    .with(tracing_subscriber::fmt::layer())
    .with(monitorio::tracing::layer(client))
    .init();
```

Keep the `ureq` target at `INFO` or higher in every logger: `ureq`, the SDK's HTTP client, logs each request at `DEBUG` with its URL, and a ping URL holds your API key or ingest key. The Monitor.io layer ignores those records, but your other layers (here `fmt`) would print them.

By default, `ERROR` events become Monitor.io events and `WARN`/`INFO` events become breadcrumbs on the active scope.

With `send_default_pii` off (the default), e-mail, IPv4 and IPv6 addresses in the text of log records are replaced with `[Filtered]`: in breadcrumb messages, in the text fields of breadcrumbs, and in the message of an event made from a record (the `log` integration does the same). A breadcrumb field named like a credential (`api_token`, `password`, ...) is `[Filtered]`, and credentials in breadcrumb text are filtered with or without PII. Exception values and `extra` are not masked. Adjust thresholds with `.event_level(tracing_core::Level::WARN)` and `.breadcrumb_level(tracing_core::Level::DEBUG)`.

- **Captured fields**: `logger` is set to the event target, the `message` field becomes `message.formatted`, other fields go into `extra` (preserving JSON numbers/booleans), and `extra["tracing.location"]` records `file:line`.
- **Error fields**: When a field named `error` is recorded as `&dyn std::error::Error`, the event includes the full `source()` chain (oldest cause first, `mechanism = { type: "tracing", handled: true }`) and the caller's stack trace with `tracing`/`tracing-subscriber`/`monitorio` frames trimmed off the top, while keeping `message.formatted`.
- **Duplicate suppression**: `ERROR` events from `tower_http::catch_panic`, `tower_http::trace::on_failure`, and `loco_rs::controller::middleware::catch_panic` are recorded as breadcrumbs instead of events, and so is Loco's `controller_error` line for `InternalServerError`, which Loco logs after it caught a panic (the panic hook already sends the panic; a handler that returns `Error::InternalServerError` itself is only a breadcrumb too). `tower_http::trace::on_failure` is a breadcrumb as well, and nothing else captures a 5xx response from `tower` or `axum`: capture the error in the handler with `capture_error` or log it with an `error` field. Events from the `monitorio` crate itself (`monitorio` / `monitorio::*` (and `cronitor` / `cronitor::*`)) and from its HTTP client (`ureq` / `ureq::*`), and logs emitted while the SDK sends a ping, an API request or an event, are ignored completely. Records that come through the `log` bridge (`tracing-log`, installed by `.init()`) are judged by their own target, which is also their `logger` and breadcrumb category.

##### `log`

Enable the `log` feature to wrap any `log::Log` implementation (such as `env_logger`) with `monitorio::log::Logger`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["log"] }
```

```rust
let client = monitorio::Client::from_env();
// keep `ureq` at INFO or higher: its DEBUG lines hold the ping URL with the API key or ingest key
let inner = env_logger::Builder::from_default_env()
    .filter_module("ureq", log::LevelFilter::Info)
    .build();
monitorio::log::Logger::new(client, inner).install()?;
```

If you use the `tracing` layer with `tracing_subscriber`'s `.init()`, `log` records already reach it through the `log` bridge: do not install `monitorio::log::Logger` as well, or each record is captured twice.

`install()` sets the global logger and raises `log::max_level` to at least `Info`. Every record is forwarded to the inner logger. `ERROR` records become message events (`logger` = target, `extra["log.location"]` = `file:line`), `WARN` and `INFO` records become breadcrumbs on the active scope, and records from `monitorio` / `monitorio::*` (and `cronitor` / `cronitor::*`) and `ureq` / `ureq::*` (or emitted while the SDK sends a ping, an API request or an event) are only forwarded.

##### `tower` and `axum`

Enable `tower` for any `http::Request<B>` Tower service, or `axum` (which implies `tower`; latest `axum 0.8.x` requires Rust 1.80) to also extract `MatchedPath`, `OriginalUri`, and `ConnectInfo<SocketAddr>`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["axum"] }
# for `CatchPanicLayer` in the example below
tower-http = { version = "0.6", features = ["catch-panic"] }
```

```rust
use axum::{routing::get, Router};
use tower_http::catch_panic::CatchPanicLayer;

let client = monitorio::Client::from_env();

let app = Router::new()
    .route("/orders/{id}", get(get_order))
    .layer(CatchPanicLayer::new())
    // added last, so it is the outermost layer
    .layer(monitorio::tower::MonitorioLayer::new(client.clone()));
```

Add `MonitorioLayer` last, after `CatchPanicLayer`, `TraceLayer` and the other layers: in `axum` the layer added last runs first. A layer outside it runs outside the request's scope, so what it logs (such as `CatchPanicLayer`'s "Service panicked" line) goes to the process-wide scope and then into the events of every later request.

For each request, `MonitorioLayer` clones the current `Scope`, attaches the HTTP `request` interface (and sets `transaction` to `METHOD /route/{param}` when `axum`'s `MatchedPath` is present), and runs the inner service future with `bind_scope`. Captures, `tracing` events, `log` records, and panics inside the request future itself (across any Tokio worker thread) see that request's isolated scope, user, and breadcrumbs without leaking to other requests or the process scope. Tasks spawned inside a handler with `tokio::spawn` do **not** inherit the bound scope, and calling `configure_scope` in an unbound spawned task writes to the **process-wide** base scope; propagate the request scope explicitly with `tokio::spawn(fut.bind_scope(Scope::current()))` (using `monitorio::{Scope, ScopeFutureExt}`). Response bodies and request bodies are never read, and 5xx responses are not automatically captured (capture errors via `tracing`, `capture_error`, or the panic hook).

**PII and scrubbing**: Sensitive headers (`Authorization`, `Proxy-Authorization`, headers ending in `-key` or `_key`, headers containing `authorization`, `authentication`, `token`, `secret`, `password`, `passwd`, `api-key`, `apikey`, `api_key`, `private_key`, `privatekey`, `access_key`, `accesskey`, `jwt`, `bearer`, `session`, `csrf`, `xsrf`, `signature`, `credential`, or the whole token `auth`) and sensitive query parameters (same substrings plus exact `pwd`, `key`, `sig`, `code`, and `otp`, matched after percent-decoding) are always replaced with `[Filtered]`, and so are headers, query parameters and cookies named `otp`, `pin` or `ssn` (as a word: `X-User-Pin`, not `X-Spinner`). With `send_default_pii` off, the value of every query parameter is `[Filtered]` and only the names are sent (`?email=[Filtered]&page=[Filtered]`). A header whose value is a URL (`Referer`, `Origin`, `Location`, ...) has its query filtered the same way and its user info replaced with `[Filtered]`. Header, cookie and query values are cut to 4000 characters. Request `url` never includes the query string. By default (`Config::send_default_pii() == false`), `Cookie`, `Set-Cookie`, `Forwarded`, `X-Envoy-External-Address`, and client-IP/forwarding headers (`X-Forwarded-For`, `X-Real-IP`, `CF-Connecting-IP`, `True-Client-IP`, `X-Client-IP`, `X-Cluster-Client-IP`, `Fastly-Client-IP`, `X-Original-Forwarded-For`, or any header containing `client-ip`/`forwarded-for` or ending in `-ip`) are dropped and client IPs are omitted. Opt in with `Config::from_env().with_send_default_pii(true)` to keep those headers, send parsed `request.cookies` (with sensitive cookie values `[Filtered]`), send `request.env.REMOTE_ADDR`, and populate `user.ip_address` on the event when a user is set on the scope without an explicit IP.

##### Loco (`loco-rs`)

Loco builds on `axum` and `tracing`, so enable `axum` and `tracing` together:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["axum", "tracing"] }
```

For loco-rs 0.16 to 1.4. The example uses `tracing-subscriber` with its `env-filter` and `fmt` features.

1. In the library crate (`src/app.rs`), declare a static for the `Client`, so that the hooks can read it:

```rust
use std::sync::OnceLock;
use monitorio::Client;

pub static MONITORIO: OnceLock<Client> = OnceLock::new();
```

2. In `src/bin/main.rs`, build the `Client` (this installs the panic hook) before calling `loco_rs::cli::main`. Replace `my_app` with the name of your crate:

```rust
use monitorio::Client;
use my_app::app::{App, MONITORIO};
use migration::Migrator;

#[tokio::main]
async fn main() -> loco_rs::Result<()> {
    let client = Client::from_env();
    let _ = MONITORIO.set(client.clone());

    // without a database: loco_rs::cli::main::<App>()
    let res = loco_rs::cli::main::<App, Migrator>().await;
    client.flush(std::time::Duration::from_secs(2));
    res
}
```

3. In your `Hooks` implementation in `src/app.rs`, attach `MonitorioLayer` in `after_routes` (so it sees `MatchedPath` and sits inside Loco's `catch_panic` middleware) and install the `tracing` layer in `init_logger` returning `Ok(true)`. Keep `ureq` at `INFO` or higher: its `DEBUG` lines hold the ping URL with your API key or ingest key.

```rust
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[async_trait]
impl Hooks for App {
    fn init_logger(_ctx: &AppContext) -> loco_rs::Result<bool> {
        let client = MONITORIO.get().cloned().unwrap_or_else(Client::from_env);
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
            .add_directive("ureq=info".parse().unwrap());
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(monitorio::tracing::layer(client))
            .init();
        Ok(true)
    }

    async fn after_routes(router: axum::Router, _ctx: &AppContext) -> loco_rs::Result<axum::Router> {
        let client = MONITORIO.get().cloned().unwrap_or_else(Client::from_env);
        Ok(router.layer(monitorio::tower::MonitorioLayer::new(client)))
    }
}
```

Loco logs unhandled controller errors with `tracing::error!(error.msg = %err, error.details = ?err, "controller_error")`. When a `tracing` event has no `error` error-field but carries a string `error.msg` field, `monitorio::tracing` automatically converts it into an exception with `type` = the event message (`"controller_error"`), `value` = `error.msg`, `module` = event target, and `error.details` in `extra`, so distinct controller errors group separately instead of collapsing into one `"controller_error"` message. As with `tower`/`axum`, tasks spawned with `tokio::spawn` inside a controller have no bound scope (calling `configure_scope` there mutates the process-wide scope); wrap spawned futures with `tokio::spawn(fut.bind_scope(Scope::current()))`.

##### Laravel (`laravel-rust`)

Laravel Rust (`laravel/rust`, framework crate `laravel-rust`) builds on `axum` and `tracing`, so enable `axum` and `tracing`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["axum", "tracing"] }
```

Use Laravel's error reporter (`errors.report_all`) rather than the `tracing` layer. Laravel logs each server failure at the `error` level on target `laravel::errors` with the message, `type`, `location` and `causes` as plain fields and no `error` field, so a `tracing` layer only produces a message event. The reporter receives the `laravel::Error` itself, with its cause chain:

```rust
// src/app.rs
use monitorio::Client;
use laravel::http::layer;
use laravel::prelude::*;

pub fn configure() -> laravel::foundation::ApplicationBuilder {
    let client = Client::from_env();

    let web_layer = layer(monitorio::tower::MonitorioLayer::new(client.clone()));
    let api_layer = web_layer.clone();
    let reporter = client.clone();
    Application::configure()
        // In the `web` and `api` groups (after routing), so the matched route is known.
        .with_middleware(move |middleware, _| {
            middleware.web(move |group| {
                group.append(web_layer);
            });
            middleware.api(move |group| {
                group.append(api_layer);
            });
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| {
                if let Some(root) = error.chain().next() {
                    reporter.capture_error(root, monitorio::CaptureOptions::new());
                }
            });
        })
        .with_services(move |app| {
            app.singleton(move |_| {
                let client = client.clone();
                async move { Ok(client) }
            });
        })
}
```

Laravel catches handler panics itself and turns them into a `laravel::errors::panic::Panic` error that it reports. While it catches them it silences the previously installed panic hooks, so the Monitor.io panic hook (on by default) does not see handler panics; the reporter above sends them once, as a handled `Panic` exception. Panics outside request handling still reach the panic hook.

##### `actix-web`

Enable the `actix` feature (latest `actix-web 4.x` requires Rust 1.89; `4.12.1` builds on Rust 1.75) and register `monitorio::actix::Monitorio` with `App::wrap`:

```toml
[dependencies]
monitorio = { version = "3.2", features = ["actix"] }
```

```rust
use actix_web::{web, App, HttpServer};

let client = monitorio::Client::from_env();
client.install_panic_hook();

HttpServer::new(move || {
    App::new()
        .wrap(
            monitorio::actix::Monitorio::new(client.clone())
                .with_error_type::<AppError>(), // optional: walk custom ResponseError::source() chains
        )
        .route("/orders/{id}", web::get().to(get_order))
})
.bind(("127.0.0.1", 8080))?
.run()
.await?;
```

For each request, the middleware binds an isolated `Scope` carrying the same scrubbed `request` interface and `with_send_default_pii` rules as `tower` (using `req.peer_addr()` and `req.connection_info()`), sets `transaction` to `METHOD {match_pattern}` when known, and automatically captures 5xx responses carrying an `actix_web::Error` (`mechanism = { type: "actix", handled: false }`, level `error`). Because `actix_web::Error::source()` always returns `None`, only `Box<dyn std::error::Error>` and `std::io::Error` causes are walked automatically; call `.with_error_type::<T>()` (for any `T: ResponseError + std::error::Error + 'static`) to downcast your custom error types via `err.as_error::<T>()` and include their `source()` chain. Tasks spawned inside a handler with `actix_web::rt::spawn` / `actix::rt::spawn` do **not** inherit the bound scope, and calling `configure_scope` there writes to the **process-wide** base scope; propagate the request scope explicitly with `actix::rt::spawn(fut.bind_scope(Scope::current()))`. 4xx client errors are ignored, request bodies are never read, and handler panics are captured by the panic hook with the request and transaction attached.

#### Errors inside `Client::job`

When a job returns an `Err`, the `fail` ping is sent first and an unhandled `error` event follows, bound to the same monitor and run series, with the error's type name, `Display` text and the stack of the code that called the job. When a job panics, one unhandled `fatal` event is sent with the panic message (or `"job panicked"` for non-string payloads) and the stack at the panic, bound to the same monitor and run series, and the job sends its `fail` ping and resumes the panic unchanged: by default the global panic hook installed by `Client::new` sends that event (and `Client::job` skips sending a duplicate); if you opt out with `Config::with_panic_hook(false)`, the job's own panic capture sends it after the `fail` ping instead. In both cases the job waits up to 2 seconds for the event after the `fail` ping, so it is not lost if the process exits right after. Without an ingest key the job does nothing new.

Job auto-capture is on by default. Turn it off for the client or for one job (combine with `Config::with_panic_hook(false)` if you also want to disable global panic capture):

```rust
use monitorio::{Client, Config, JobOptions};

let client = Client::new(Config::from_env().with_capture_exceptions(false));
client.job_with(JobOptions::new("import-orders").capture_exceptions(false), || import_orders());
```

The job wrapper knows the error only as `Display`, so its event has one exception and not the error's `source()` chain. An error that prints its causes in the alternate form, as `anyhow::Error` does with `{:#}`, has that text as the value of the event (`import failed: read orders.csv: No such file or directory`). To send the causes as exceptions of their own, pass the error to `capture_error` in the closure before you return it (`client.capture_error(&*err, CaptureOptions::new())` for an `anyhow` error).

An error is sent once: if the job already passed an error with the same `Display` text to `capture_error`, or an inner job sent it, the outer job does not send it again. Captures you make explicitly are always sent.

Errors and messages captured on the job's thread while it runs are bound to its monitor and run. Threads and async tasks started inside a job do not inherit this binding, so pass `.monitor(...)` and `.series(...)` explicitly to captures made there.

The process-wide panic hook is chained before any previously installed hook so the previous hook still runs for every panic. If another library replaces the panic hook later, call `client.install_panic_hook()` to re-arm it (otherwise global panic capture stops, and with `Config::with_panic_hook(false)` job panic events fall back to the stack of the code that called the job).

#### Managing Error Apps and Error Groups

Use the REST API key (`Config::with_api_key`):

```rust
use monitorio::{Client, Config, ErrorAppListOptions, ErrorEventsOptions, ErrorGroupListOptions};
use serde_json::json;

let client = Client::new(Config::from_env().with_api_key("apiKey123"));

// Create and manage Error Apps
let mut app = client.create_error_app("Billing API", json!({}))?;
println!("{} {}", app.key(), app.data().unwrap()["ingest_key"]);

let apps = client.list_error_apps(ErrorAppListOptions::new().page(1).page_size(50))?;
app.update(json!({"name": "Payments API"}))?;
app.rotate_key()?; // app.data() holds the new ingest key; the old key stops working immediately
app.delete()?;

// Query and triage Error Groups
let groups = client.list_error_groups(
    ErrorGroupListOptions::new().app("app_0123456789abcdef").status("open").env("production"),
)?;
let mut group = client.error_group("err_0123456789abcdef");
println!("{}", group.fetch()?["title"]);
group.update("resolved", Some("production"))?;

let events = group.events(ErrorEventsOptions::new().env("production").limit(25))?;
let event = group.event(events["data"][0]["event_id"].as_str().unwrap())?;
```

`list_error_apps` and `list_error_groups` return one page (default 50 rows). Call `.auto_paginate(true)` on the options to fetch every page. The API returns at most 200 rows in a page, so a larger page size is sent as 200.

## Configuring Monitors

### YAML Configuration File

You can configure all of your monitors using a single YAML file. This can be version controlled and synced to Monitor.io as part of
a deployment or build process. For details on all of the attributes that can be set, see the [Monitor API](https://monitor.io/docs/monitor-api) documentation.

```rust
use monitorio::{Client, Config};

// your api keys can found here - https://monitor.io/settings/api
let client = Client::new(Config::new().with_api_key("apiKey123"));

client.read_config("./monitorio.yaml")?; // parse the yaml file of monitors

client.validate_config()?; // send monitors to Monitor.io for configuration validation

client.apply_config()?; // sync the monitors from the config file to Monitor.io

client.generate_config()?; // generate a new config file from the Monitor.io API
```

The timeout value for validate_config, apply_config and generate_config is 10 seconds by default. The value can be rewritten by setting the environment variable `MONITORIO_TIMEOUT` (or `CRONITOR_TIMEOUT`). It can also be rewritten with `Config::with_timeout`.

```rust
use std::time::Duration;
use monitorio::{Client, Config};

let client = Client::new(Config::from_env().with_timeout(Duration::from_secs(30)));
client.apply_config()?;
```

The `monitorio.yaml` (or legacy `cronitor.yaml`) file includes four top level keys `jobs`, `checks`, `heartbeats` and `errors`. You can configure monitors under each key by defining [monitors](https://monitor.io/docs/monitor-api#attributes).

```yaml
jobs:
    nightly-database-backup:
        schedule: 0 0 * * *
        notify:
            - devops-alert-pagerduty
        assertions:
            - metric.duration < 5 minutes

    send-welcome-email:
        schedule: every 10 minutes
        assertions:
            - metric.count > 0
            - metric.duration < 30 seconds

checks:
    monitorio-homepage:
        request:
            url: https://monitor.io
            regions:
                - us-east-1
                - eu-central-1
                - ap-northeast-1
        assertions:
            - response.code = 200
            - response.time < 2s

    monitorio-ping-api:
        request:
            url: https://ingest.monitor.io/ping
        assertions:
            - response.body contains ok
            - response.time < .25s

heartbeats:
    production-deploy:
        notify:
            alerts: ['deploys-slack']
            events: true # send alert when the event occurs

errors:
    billing-errors:
        error: # which error events this monitor watches
            apps:
                - app_0123456789abcdef
            level: [error, fatal]
        assertions: # when it alerts
            - error.new = 0
            - error.group_count < 25 over 5 minutes
        notify:
            - devops-alert-pagerduty

```
#### Async Uploads
If you are working with large YAML files (300+ monitors), you may hit timeouts when trying to sync monitors in a single http request. This workload to be processed asynchronously by adding the key `async: true` to the config file. The request will immediately return a `batch_key`. If a `webhook_url` parameter is included, Monitor.io will POST to that URL with the results of the background processing and will include the `batch_key` matching the one returned in the initial response.

### Client::put

You can also create and update monitors by calling `Client::put`. Monitors can be `serde_json::Value`s built with `json!` or any of your own `serde::Serialize` types. For details on all of the attributes that can be set see the Monitor API [documentation](https://monitor.io/docs/monitor-api#attributes).

```rust
use monitorio::{Client, Config, PutOptions};
use serde_json::json;

let client = Client::new(Config::new().with_api_key("apiKey123"));

let monitors = client.put(&[
  json!({
    "type": "job",
    "key": "send-customer-invoices",
    "schedule": "0 0 * * *",
    "assertions": [
        "metric.duration < 5 min"
    ],
    "notify": ["devops-alerts-slack"]
  }),
  json!({
    "type": "check",
    "key": "Monitor.io Homepage",
    "schedule": "every 45 seconds",
    "request": {
        "url": "https://monitor.io"
    },
    "assertions": [
        "response.code = 200",
        "response.time < 600ms",
    ]
  })
], PutOptions::new())?;
```

Pass `PutOptions::new().rollback(true)` to validate the monitors without saving them. A `400` response is returned as `Error::ApiValidation` with the API's message.

### Listing and Inspecting Monitors

You can fetch multiple monitors using `Client::list` with optional filtering and pagination:

```rust
use monitorio::{Client, ListOptions};

let client = Client::from_env();

// Fetch specific monitors by key
let monitors = client.list(ListOptions::new().keys(["backup-job", "health-check", "send-invoices"]))?;

// Fetch all monitors (first page, 100 results by default)
let monitors = client.list(ListOptions::new())?;

// Fetch monitors with filters
let monitors = client.list(ListOptions::new().monitor_type("check").state("failing"))?;

// Fetch a specific page
let monitors = client.list(ListOptions::new().monitor_type("job").page(2).page_size(50))?;

// Fetch all pages automatically
let monitors = client.list(ListOptions::new().monitor_type("job").auto_paginate(true))?;

// Search monitors
let monitors = client.list(ListOptions::new().search("backup"))?;
```

Monitors returned by `list` and `put` carry their data; use `fetch` to load a single monitor. Typed accessors cover the common fields and `get` walks nested values by dotted path:

```rust
use monitorio::Client;

let client = Client::from_env();

// Fetch an existing monitor
let data = client.monitor("send-invoices").fetch()?;

// Access monitor attributes
println!("{:?}", data.name());
println!("{:?}", data.monitor_type());
println!("{:?}", data.schedule());

// Access nested data
println!("{:?}", data.get_str("attributes.code"));
if let Some(event) = data.get("latest_event") {
    println!("{:?}", event["stamp"]);
    println!("{:?}", event["event"]);
}

// Pretty print the entire monitor as JSON
println!("{data}");

// Or take the raw serde_json::Value
let raw = data.into_value();
```

### Pausing, Reseting, and Deleting

```rust
use monitorio::Client;

let client = Client::from_env();
let monitor = client.monitor("heartbeat-monitor");

monitor.pause(24)?; // pause alerting for 24 hours
monitor.unpause()?; // alias for .pause(0)
monitor.ok()?; // manually reset to a passing state alias for monitor.ping(PingOptions::new().state(State::Ok))
monitor.delete()?; // destroy the monitor
```

## Package Configuration

The client needs to be configured with your account's `API key`, which is available on the [account settings](https://monitor.io/settings) page. You can also optionally specify an `api_version` and an `environment`. If not provided, your account default is used. These can also be supplied using the environment variables `MONITORIO_API_KEY`, `MONITORIO_API_VERSION`, `MONITORIO_ENVIRONMENT` (each falling back to the corresponding `CRONITOR_*` variable).

```rust
use monitorio::{Client, Config};

// your api keys can found here - https://monitor.io/settings
let config = Config::from_env()
    .with_api_key("apiKey123")
    .with_api_version("2020-10-01")
    .with_environment("cluster_1_prod");
let client = Client::new(config);
```

| Setting        | Environment variable (`CRONITOR_*` fallback) | Default                     |
|----------------|----------------------------------------------|-----------------------------|
| `api_key`      | `MONITORIO_API_KEY` / `CRONITOR_API_KEY`     | none                        |
| `api_version`  | `MONITORIO_API_VERSION` / `CRONITOR_API_VERSION` | account default             |
| `environment`  | `MONITORIO_ENVIRONMENT` / `CRONITOR_ENVIRONMENT` | none                        |
| `timeout`      | `MONITORIO_TIMEOUT` / `CRONITOR_TIMEOUT`     | 10 seconds (Monitor API)    |
| `config_path`  | `MONITORIO_CONFIG` / `CRONITOR_CONFIG`       | `./monitorio.yaml` (fallback `./cronitor.yaml`) |
| `ingest_key`   | `MONITORIO_INGEST_KEY` / `CRONITOR_INGEST_KEY` | none (error capture is off) |
| `ingest_url`   | `MONITORIO_INGEST_URL` / `CRONITOR_INGEST_URL` | `https://ingest.monitor.io` |
| `ingest_timeout` | `MONITORIO_INGEST_TIMEOUT` / `CRONITOR_INGEST_TIMEOUT` | 5 seconds (each ping and error event) |
| `release`      | `MONITORIO_RELEASE` / `CRONITOR_RELEASE`     | none                        |
| `capture_exceptions` | none             | `true`                      |
| `panic_hook`   | none                   | `true`                      |
| `send_default_pii`   | none             | `false`                     |
| `in_app_include` | none                 | empty                       |
| `in_app_exclude` | none                 | empty                       |

The ingest key is the bare key of an Error App, not a URL or a DSN. Pings are sent with the API key when one is set, and with the ingest key otherwise. The ingest URL is the host for telemetry pings (sent to `{ingest_url}/p`) and error events (sent to `{ingest_url}/e`); when it is one of Monitor.io's hosts and does not answer, the request goes to [the next one](#error-tracking). A value without a scheme gets `https://`, and a path prefix is kept. An ingest timeout that is not a positive number of seconds gives the default.

`Client::from_env()` (or `Client::default()`) reads all of them; `Config::new()` starts empty and ignores the environment. Every setting can be read back with the getters on `Config` (`client.config().api_key()` etc.).

The Monitor API base URL defaults to `https://monitor.io/api/monitors`; calls to the REST API go to that one host and are not sent to another when it does not answer. It can be overridden, for example to point unit tests at a local HTTP server. Error App and error group calls go to the sibling paths `error-apps` and `errors`:

```rust
use monitorio::{Client, Config};

let client = Client::new(
    Config::new()
        .with_api_key("test")
        .with_ingest_url("http://127.0.0.1:8080"),
)
.with_monitor_api_url("http://127.0.0.1:8080/api/monitors");
```

Requests are retried up to three times with exponential backoff on connection errors and `5xx` responses. A ping to Monitor.io's own hosts is the exception for connection errors: each host gets it once, and it fails when none of them answers. Per-monitor overrides for the API key, API version and environment are available through `Monitor::with_api_key`, `Monitor::with_api_version` and `Monitor::with_env`.

The SDK prints no key: `{:?}` of `Config`, `Client` and `Monitor` shows `"[redacted]"`, and errors name the host only. Its HTTP client, `ureq`, logs every request at the `DEBUG` level of the `log` facade. For error events the ingest key goes in the `Authorization` header, which `ureq` hides in those lines, but the ping URL holds the API key (or, without one, the ingest key) and `ureq` prints it. Keep the `ureq` target at `INFO` or higher in your logger, for example `RUST_LOG=debug,ureq=info` with `env_logger`.

### Errors

All fallible calls return `monitorio::Result<T>` with the `monitorio::Error` enum:

- `MonitorNotFound` - the monitor does not exist (HTTP 404)
- `ErrorAppNotFound`, `ErrorGroupNotFound` - the Error App, error group or error event does not exist (HTTP 404)
- `ConfigValidation` - no config path set, or the config file cannot be read
- `ApiValidation` - the API rejected the request (HTTP 400, or 422 from the error tracking API)
- `Authentication` - an API key is required but not configured, or the error tracking API rejected it (HTTP 401 or 403)
- `Api` - any other unexpected API response
- `Http`, `Io`, `Json`, `Yaml` - wrapped transport, filesystem and (de)serialisation errors

## Upgrading to 3.0

Version 3.0 adds error tracking and changes these existing behaviors:

- **`Client::with_ping_base_url` is removed.** Telemetry pings go to `{ingest_url}/p`, and the ingest URL (`Config::with_ingest_url`, `MONITORIO_INGEST_URL`) defaults to `https://ingest.monitor.io`. It is the host for both pings and error events. If you set a custom ping URL, set the ingest URL to its host instead: `Config::from_env().with_ingest_url("https://monitorio.example.com")` for a ping URL of `https://monitorio.example.com/p`. EU accounts use `Config::from_env().with_ingest_url("https://eu.ingest.monitor.io")`.
- **`Client::ping_base_url` returns a `String`.** It returns `{ingest_url}/p`. Code that kept it as a `&str` borrows the `String` instead.
- **`ConfigSummary` has an `errors` field.** It counts the monitors under the `errors:` key of `monitorio.yaml` and is part of `total()` and of the `Display` text, so the `validate_config` and `apply_config` log line reads `6 monitors (3 jobs, 1 checks, 1 heartbeats, 1 errors) validated.` A `ConfigSummary` built with a struct literal needs `errors` or `..Default::default()`.
- **Log lines about failed pings leave out the request URL**, which holds the API key. They name the monitor, the ping state and the reason.
- **`Client::job` cuts its `fail` and `complete` messages to 2000 characters.** In 2.x a long error text was sent whole.
- **A failed job waits for its error event.** With an ingest key set, a job that returns an `Err` or panics sends an error event after its `fail` ping and waits up to 2 seconds for it to be sent before it returns. Turn this off with `Config::with_capture_exceptions(false)` or `JobOptions::capture_exceptions(false)`.

Pings time out after the ingest timeout (`Config::with_ingest_timeout`, `MONITORIO_INGEST_TIMEOUT`), which defaults to 5 seconds, the same as the fixed ping timeout of 2.x. `timeout` (`MONITORIO_TIMEOUT`) is unchanged and applies to calls to the Monitor.io REST API.

Nothing else changes until you set an ingest key (`Config::with_ingest_key`, `MONITORIO_INGEST_KEY`): without it no error events are sent.

## Roadmap

- Integration with [tokio-cron-scheduler](https://crates.io/crates/tokio-cron-scheduler) so scheduled jobs are monitored automatically.

## Contributing

Pull requests and features are happily considered! By participating in this project you agree to abide by the [Code of Conduct](http://contributor-covenant.org/version/2/0).

### To contribute

Fork, then clone the repo:

    git clone git@github.com:your-username/monitorio-rust.git

Set up your machine (Rust 1.75 or later, see [rustup](https://rustup.rs)):

    rustup component add rustfmt clippy

Make sure the tests pass:

    cargo test

**Optional:** Run integration tests against the real Monitor.io API:

    export MONITORIO_TEST_API_KEY=your_api_key_here
    cargo test --test integration -- --ignored --nocapture

Make your change. Add tests for your change. Make the tests, formatting and lints pass:

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

Push to your fork and [submit a pull request](https://github.com/monitor-io/monitorio-rust/compare/)
