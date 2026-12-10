# Cronitor Rust Library
![Test](https://github.com/cronitorio/cronitor-rust/workflows/Test/badge.svg)

[Cronitor](https://cronitor.io/) provides end-to-end monitoring for background jobs, websites, APIs, and anything else that can send or receive an HTTP request. This library provides convenient access to the Cronitor API from applications written in Rust. See our [API docs](https://cronitor.io/docs/api) for detailed references on configuring monitors and sending telemetry pings.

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
cargo add cronitor-sdk
```

or add it to your `Cargo.toml`:

```toml
[dependencies]
cronitor-sdk = "3"
```

The package is published as `cronitor-sdk` but the library is named `cronitor`, so import it as `use cronitor::...`.

The crate requires Rust 1.75 or later. That is tested with the dependency versions in this repository's `Cargo.lock`. Cargo 1.75 does not look at the compiler version when it picks dependency versions, so a new project on an old compiler can get dependencies that need a newer one (on 1.75, `icu_collections` 2.x fails to build: it needs the 2024 edition). If a dependency fails for that reason, pin it to the version in this repository's `Cargo.lock` with `cargo update -p <crate> --precise <version>`.

The API is blocking; from an async runtime call it through `tokio::task::spawn_blocking` (or your runtime's equivalent):

```rust
let client = cronitor::Client::from_env();
let result = tokio::task::spawn_blocking(move || {
    client.job("send-invoices", || send_invoices())
}).await?;
```

### TLS

HTTPS uses `rustls` with the `aws-lc-rs` crypto provider by default and offers `X25519MLKEM768` hybrid post-quantum key exchange. Building requires a C compiler (and CMake on targets without `aws-lc-sys` prebuilt bindings).

If your application enables `rustls`'s `ring` feature and calls `rustls::ClientConfig::builder()`, either install a process default (`rustls::crypto::ring::default_provider().install_default()`) or depend on `cronitor-sdk` with `default-features = false, features = ["ring"]` (no post-quantum key exchange in that mode).

## Monitoring Background Jobs

#### Manual Integration

`Client::job` is a lightweight way to monitor any background task regardless of how it is executed. It sends telemetry events before calling your closure and after it returns. If your closure returns an `Err` (or panics) a `fail` event is sent, and the result (or panic) is passed back to you unchanged.

A process that ends without unwinding sends no `fail` event: a binary built with `panic = "abort"`, a panic during another panic, `std::process::abort`, `std::process::exit` inside the closure, or a signal that kills the process. Cronitor then has a `run` event with no end for that job.

```rust
use cronitor::{Client, Config};

// your api keys can found here - https://cronitor.io/settings/api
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
use cronitor::{Client, Config, JobOptions};
use serde_json::json;

// Copy your SDK Integration key from https://cronitor.io/app/settings/api
let client = Client::new(Config::new().with_api_key("apiKey123"));

let options = JobOptions::new("send-invoices")
    .attributes(json!({"schedule": "0 8 * * *", "notify": ["devops-alerts"]}));

let result: Result<(), String> = client.job_with(options, || {
    // ...
    Ok(())
});

// Send the queued attributes to Cronitor.
client.sync_monitors()?;
```

## Sending Telemetry Events

If you want to send heartbeat events, or want finer control over when/how [telemetry events](https://cronitor.io/docs/telemetry-api) are sent for your jobs, you can create a monitor instance and call the `ping` method.

```rust
use cronitor::{Client, Config, PingOptions, State};

// your api keys can found here - https://cronitor.io/settings/api
let config = Config::new()
    .with_api_key("apiKey123")
    // optionally, set an environment
    .with_environment("staging");
let client = Client::new(config);

let monitor = client.monitor("heartbeat-monitor");
monitor.ping(PingOptions::new())?; // send a heartbeat event

// optional params are set with builder methods.
// for a complete list see https://cronitor.io/docs/telemetry-api#parameters
monitor.ping(
    PingOptions::new()
        .state(State::Run) // Run|Complete|Fail used to measure lifecycle of a job, Ok used for manual reset only.
        .message("") // message that will be displayed in alerts as well as monitor activity panel on your dashboard.
        .metric("duration", 100) // how long the job ran (complete|fail only). cronitor will calculate this when not provided
        .metric("count", 4500) // if your job is processing a number of items you can report a count
        .metric("error_count", 10) // the number of errors that occurred while this job was running
        .metric("queue_depth", 12)
        .metric("quality_score", 0.97),
)?;
```

`.metric(name, value)` accepts any metric name and value.

If no API key is configured, `ping` logs an error (through the [`log`](https://docs.rs/log) facade) and returns `Ok(())` without sending anything, so a missing key never breaks your job.

## Error Tracking

Cronitor captures errors and messages natively, with no extra dependency. Events are sent from a background thread, so your application is never slowed down or interrupted by the network: each request times out after the ingest timeout (default 5 seconds), and no capture call ever panics or returns an error. A send that fails is logged as a warning once; later failures are not logged until a send succeeds.

Set the ingest key of an Error App created in the Cronitor dashboard or with `Client::create_error_app`. The ingest URL is optional and defaults to `https://cronitor.link`. It is the host for both telemetry pings and error events, so setting it once moves both. EU accounts set it to `https://eu.cronitor.link`:

```rust
use cronitor::{Client, Config};

let config = Config::from_env()
    .with_ingest_key("<ingest_key>")                  // or CRONITOR_INGEST_KEY
    // .with_ingest_url("https://eu.cronitor.link")   // EU accounts only, or CRONITOR_INGEST_URL
    .with_environment("production")                    // optional, or CRONITOR_ENVIRONMENT
    .with_release("2.4.1");                            // optional, or CRONITOR_RELEASE
let client = Client::new(config);
```

#### Capturing errors and messages

```rust
use cronitor::{CaptureOptions, Level};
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

`capture_error` takes any `std::error::Error` (pass a boxed or `anyhow` error as `&*err`). Both methods return the event id, or `None` if nothing was queued (for example when no ingest key is configured). The level defaults to `Error` for errors and `Info` for messages. Events include the error's `source()` chain (at most 10, oldest cause first), stack frames with five lines of source context when the source file is readable, default `os`/`device`/`runtime` contexts, the hostname, release, and environment. Rust errors carry no stack trace, so the frames are those of the code that called `capture_error`. Local variables are not captured because Rust stack frames carry no runtime variable information (reading them is not possible without unsafe DWARF unwinding). `fingerprint` takes a list of strings for custom grouping (a one-element array for a single string); omit it to use Cronitor's default grouping.

Cronitor groups an error by the frames that belong to your application ("in-app" frames) and shows the newest of them as the place of the error. A frame is in-app unless its source file belongs to the Rust toolchain, the cargo registry or a git dependency, or its crate is the standard library or a common runtime or framework crate (`tokio`, `futures`, `hyper`, `tower`, `axum`, `actix`, `rayon`, `serde`, `tracing` and their families, among others). To change that for a crate or a module, list module path prefixes:

```rust
use cronitor::{Client, Config};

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

To change or drop events yourself, set a `before_send` hook. It gets every error and message event of the client (captures, panics, failed jobs, log records) once, as the JSON object Cronitor receives, with its stack frames and after the filters above. It returns the event, changed or not, or `None` to drop it. It is not called for telemetry pings. The hook runs on the client's background thread. If it panics, the event is dropped and a warning is logged; the panic never reaches your application.

```rust
use cronitor::{Client, Config};
use serde_json::Value;

let client = Client::new(Config::from_env().with_before_send(|mut event, _hint| {
    if let Some(Value::Object(extra)) = event.get_mut("extra") {
        extra.remove("customer_note");
    }
    Some(event)
}));
```

Queued events are sent by a background thread that does not outlive the process. Call `client.flush(Duration::from_secs(2))` before the process exits, for example at the end of `main` or of a serverless handler. It returns `true` when every event queued since the last `flush` was sent in time and accepted by Cronitor, and `false` when the timeout passed first or an event was lost (rate limited, rejected, not delivered, or dropped because the queue was full).

#### Capturing `anyhow` errors

Enable the optional `anyhow` feature to capture `anyhow::Error` values directly with `Client::capture_anyhow` and `Monitor::capture_anyhow`:

```toml
[dependencies]
cronitor-sdk = { version = "3.1", features = ["anyhow"] }
```

```rust
use cronitor::CaptureOptions;

if let Err(err) = load_orders() {
    client.capture_anyhow(&err, CaptureOptions::new());
}
```

`capture_anyhow` records the full `error.chain()` (oldest cause first). When the error carries a captured backtrace (for example when running with `RUST_LIB_BACKTRACE=1`), the event uses that backtrace from where the error was created or given context, stripping `anyhow` and `?`/`From` frames on top. Otherwise it falls back to the stack at the `capture_anyhow` call site.

#### Scope, users, breadcrumbs and contexts

Attach ambient context to captured events with the process-wide scope or isolate temporary changes with `with_scope`. Scope fields (user, tags, extra data, contexts, breadcrumbs, transaction, fingerprint and level) are merged into every captured event—including job failures and panics—with per-call `CaptureOptions` taking precedence over scope values. Scope `level` applies only to handled events (unhandled panics and job failures keep their own severity), and reserved `cronitor.monitor`/`cronitor.series` tags on a scope are ignored.

Outside `with_scope` or `bind_scope`, `configure_scope` modifies the **process-wide** base scope shared by all threads. Use `configure_scope` at startup for process-wide defaults; for per-request or per-task data (such as users, transactions, or request IDs in a multi-threaded server), use `with_scope` (sync) or `bind_scope` (async).

```rust
use cronitor::{add_breadcrumb, configure_scope, with_scope, Breadcrumb, CaptureOptions, Level, User};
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

Every event includes default `contexts.os`, `contexts.device`, and `contexts.runtime` entries; setting a scope context with the same name overrides the default. Breadcrumbs keep the newest 50 entries (as many as Cronitor stores) in oldest-first order.

For async tasks, bind a `Scope` to a future with `ScopeFutureExt::bind_scope`. The bound scope is active on the polling thread for each poll, restored afterwards (including on panic), and preserves mutations made by the task across polls:

```rust
use cronitor::{add_breadcrumb, Breadcrumb, Scope, ScopeFutureExt, User};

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
use cronitor::{with_scope, Scope};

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
let client = cronitor::Client::from_env();
```

When any thread panics (and the hook's client has an ingest key), the hook sends one `fatal` unhandled event (`mechanism.type = "panic"`) containing the panic message, stack frames starting at the panic site, and the active scope on the panicking thread (including scopes bound with `bind_scope`). The event is queued and sent by the background thread: the hook does not hold a thread that goes on after the panic, such as a worker of an async runtime or a thread whose panic is caught. It waits for the event, for up to 2 seconds, only where the process is about to end: on the main thread, and in a build with `panic = "abort"`. If your program ends for another reason soon after a panic on another thread, call `client.flush` first. An async runtime with the `current_thread` flavor runs its tasks on the main thread, so a panicking task there is waited for. The hook is chained before any previously installed panic hook, so the previous hook still runs for every panic, and creating multiple clients never adds extra hook layers.

To opt out of automatic panic hook installation for a client, pass `with_panic_hook(false)`:

```rust
use cronitor::{Client, Config};

let client = Client::new(Config::from_env().with_panic_hook(false));
```

When `with_panic_hook(false)` is set, `Client::new` neither installs the panic hook nor changes the client used by an already installed hook.

When multiple clients are created, the hook uses the most recently created client that has `panic_hook` enabled—unless a client was chosen explicitly with `client.install_panic_hook()`, in which case that explicit choice always wins and keeps winning over subsequent `Client::new` calls (until another explicit `install_panic_hook()` call replaces it). Call `client.install_panic_hook()` to pick a specific client or to re-arm the hook if another library replaced the process panic hook, without double-sending:

```rust
client.install_panic_hook();
```

By default (with the global panic hook enabled), a panic inside `Client::job` is reported by the hook even if an error with the same text was already captured in that run, and `Client::job` does not send a second event. When opted out with `Config::with_panic_hook(false)`, the job's own panic capture sends the event instead and skips panics whose message matches an error already captured in that run.

#### Errors inside `Client::job`

When a job returns an `Err`, the `fail` ping is sent first and an unhandled `error` event follows, bound to the same monitor and run series, with the error's type name, `Display` text and the stack of the code that called the job. When a job panics, one unhandled `fatal` event is sent with the panic message (or `"job panicked"` for non-string payloads) and the stack at the panic, bound to the same monitor and run series, and the job sends its `fail` ping and resumes the panic unchanged: by default the global panic hook installed by `Client::new` sends that event (and `Client::job` skips sending a duplicate); if you opt out with `Config::with_panic_hook(false)`, the job's own panic capture sends it after the `fail` ping instead. In both cases the job waits up to 2 seconds for the event after the `fail` ping, so it is not lost if the process exits right after. Without an ingest key the job does nothing new.

Job auto-capture is on by default. Turn it off for the client or for one job (combine with `Config::with_panic_hook(false)` if you also want to disable global panic capture):

```rust
use cronitor::{Client, Config, JobOptions};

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
use cronitor::{Client, Config, ErrorAppListOptions, ErrorEventsOptions, ErrorGroupListOptions};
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

You can configure all of your monitors using a single YAML file. This can be version controlled and synced to Cronitor as part of
a deployment or build process. For details on all of the attributes that can be set, see the [Monitor API](https://cronitor.io/docs/monitor-api) documentation.

```rust
use cronitor::{Client, Config};

// your api keys can found here - https://cronitor.io/settings/api
let client = Client::new(Config::new().with_api_key("apiKey123"));

client.read_config("./cronitor.yaml")?; // parse the yaml file of monitors

client.validate_config()?; // send monitors to Cronitor for configuration validation

client.apply_config()?; // sync the monitors from the config file to Cronitor

client.generate_config()?; // generate a new config file from the Cronitor API
```

The timeout value for validate_config, apply_config and generate_config is 10 seconds by default. The value can be rewritten by setting the environment variable `CRONITOR_TIMEOUT`. It can also be rewritten with `Config::with_timeout`.

```rust
use std::time::Duration;
use cronitor::{Client, Config};

let client = Client::new(Config::from_env().with_timeout(Duration::from_secs(30)));
client.apply_config()?;
```

The `cronitor.yaml` file includes four top level keys `jobs`, `checks`, `heartbeats` and `errors`. You can configure monitors under each key by defining [monitors](https://cronitor.io/docs/monitor-api#attributes).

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
    cronitor-homepage:
        request:
            url: https://cronitor.io
            regions:
                - us-east-1
                - eu-central-1
                - ap-northeast-1
        assertions:
            - response.code = 200
            - response.time < 2s

    cronitor-ping-api:
        request:
            url: https://cronitor.link/ping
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
If you are working with large YAML files (300+ monitors), you may hit timeouts when trying to sync monitors in a single http request. This workload to be processed asynchronously by adding the key `async: true` to the config file. The request will immediately return a `batch_key`. If a `webhook_url` parameter is included, Cronitor will POST to that URL with the results of the background processing and will include the `batch_key` matching the one returned in the initial response.

### Client::put

You can also create and update monitors by calling `Client::put`. Monitors can be `serde_json::Value`s built with `json!` or any of your own `serde::Serialize` types. For details on all of the attributes that can be set see the Monitor API [documentation](https://cronitor.io/docs/monitor-api#attributes).

```rust
use cronitor::{Client, Config, PutOptions};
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
    "key": "Cronitor Homepage",
    "schedule": "every 45 seconds",
    "request": {
        "url": "https://cronitor.io"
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
use cronitor::{Client, ListOptions};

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
use cronitor::Client;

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
use cronitor::Client;

let client = Client::from_env();
let monitor = client.monitor("heartbeat-monitor");

monitor.pause(24)?; // pause alerting for 24 hours
monitor.unpause()?; // alias for .pause(0)
monitor.ok()?; // manually reset to a passing state alias for monitor.ping(PingOptions::new().state(State::Ok))
monitor.delete()?; // destroy the monitor
```

## Package Configuration

The client needs to be configured with your account's `API key`, which is available on the [account settings](https://cronitor.io/settings) page. You can also optionally specify an `api_version` and an `environment`. If not provided, your account default is used. These can also be supplied using the environment variables `CRONITOR_API_KEY`, `CRONITOR_API_VERSION`, `CRONITOR_ENVIRONMENT`.

```rust
use cronitor::{Client, Config};

// your api keys can found here - https://cronitor.io/settings
let config = Config::from_env()
    .with_api_key("apiKey123")
    .with_api_version("2020-10-01")
    .with_environment("cluster_1_prod");
let client = Client::new(config);
```

| Setting        | Environment variable   | Default                     |
|----------------|------------------------|-----------------------------|
| `api_key`      | `CRONITOR_API_KEY`     | none                        |
| `api_version`  | `CRONITOR_API_VERSION` | account default             |
| `environment`  | `CRONITOR_ENVIRONMENT` | none                        |
| `timeout`      | `CRONITOR_TIMEOUT`     | 10 seconds (Monitor API)    |
| `config_path`  | `CRONITOR_CONFIG`      | `./cronitor.yaml`           |
| `ingest_key`   | `CRONITOR_INGEST_KEY`  | none (error capture is off) |
| `ingest_url`   | `CRONITOR_INGEST_URL`  | `https://cronitor.link`     |
| `ingest_timeout` | `CRONITOR_INGEST_TIMEOUT` | 5 seconds (each ping and error event) |
| `release`      | `CRONITOR_RELEASE`     | none                        |
| `capture_exceptions` | none             | `true`                      |
| `panic_hook`   | none                   | `true`                      |
| `in_app_include` | none                 | empty                       |
| `in_app_exclude` | none                 | empty                       |

The ingest key is the bare key of an Error App, not a URL or a DSN. The ingest URL is the host for telemetry pings (sent to `{ingest_url}/p`) and error events (sent to `{ingest_url}/e`). A value without a scheme gets `https://`, and a path prefix is kept. An ingest timeout that is not a positive number of seconds gives the default.

`Client::from_env()` (or `Client::default()`) reads all of them; `Config::new()` starts empty and ignores the environment. Every setting can be read back with the getters on `Config` (`client.config().api_key()` etc.).

The Monitor API base URL can be overridden, for example to point unit tests at a local HTTP server. Error App and error group calls go to the sibling paths `error-apps` and `errors`:

```rust
use cronitor::{Client, Config};

let client = Client::new(
    Config::new()
        .with_api_key("test")
        .with_ingest_url("http://127.0.0.1:8080"),
)
.with_monitor_api_url("http://127.0.0.1:8080/api/monitors");
```

Requests are retried up to three times with exponential backoff on connection errors and `5xx` responses. Per-monitor overrides for the API key, API version and environment are available through `Monitor::with_api_key`, `Monitor::with_api_version` and `Monitor::with_env`.

The SDK prints no key: `{:?}` of `Config`, `Client` and `Monitor` shows `"[redacted]"`, and errors name the host only. Its HTTP client, `ureq`, logs every request at the `DEBUG` level of the `log` facade. The ingest key goes in the `Authorization` header, which `ureq` hides in those lines, but the ping URL holds the API key and `ureq` prints it. Keep the `ureq` target at `INFO` or higher in your logger, for example `RUST_LOG=debug,ureq=info` with `env_logger`.

### Errors

All fallible calls return `cronitor::Result<T>` with the `cronitor::Error` enum:

- `MonitorNotFound` - the monitor does not exist (HTTP 404)
- `ErrorAppNotFound`, `ErrorGroupNotFound` - the Error App, error group or error event does not exist (HTTP 404)
- `ConfigValidation` - no config path set, or the config file cannot be read
- `ApiValidation` - the API rejected the request (HTTP 400, or 422 from the error tracking API)
- `Authentication` - an API key is required but not configured, or the error tracking API rejected it (HTTP 401 or 403)
- `Api` - any other unexpected API response
- `Http`, `Io`, `Json`, `Yaml` - wrapped transport, filesystem and (de)serialisation errors

## Upgrading to 3.0

Version 3.0 adds error tracking and changes these existing behaviors:

- **`Client::with_ping_base_url` is removed.** Telemetry pings go to `{ingest_url}/p`, and the ingest URL (`Config::with_ingest_url`, `CRONITOR_INGEST_URL`) defaults to `https://cronitor.link`. It is the host for both pings and error events. If you set a custom ping URL, set the ingest URL to its host instead: `Config::from_env().with_ingest_url("https://cronitor.example.com")` for a ping URL of `https://cronitor.example.com/p`. EU accounts use `Config::from_env().with_ingest_url("https://eu.cronitor.link")`.
- **`Client::ping_base_url` returns a `String`.** It returns `{ingest_url}/p`. Code that kept it as a `&str` borrows the `String` instead.
- **`ConfigSummary` has an `errors` field.** It counts the monitors under the `errors:` key of `cronitor.yaml` and is part of `total()` and of the `Display` text, so the `validate_config` and `apply_config` log line reads `6 monitors (3 jobs, 1 checks, 1 heartbeats, 1 errors) validated.` A `ConfigSummary` built with a struct literal needs `errors` or `..Default::default()`.
- **Log lines about failed pings leave out the request URL**, which holds the API key. They name the monitor, the ping state and the reason.
- **`Client::job` cuts its `fail` and `complete` messages to 2000 characters.** In 2.x a long error text was sent whole.
- **A failed job waits for its error event.** With an ingest key set, a job that returns an `Err` or panics sends an error event after its `fail` ping and waits up to 2 seconds for it to be sent before it returns. Turn this off with `Config::with_capture_exceptions(false)` or `JobOptions::capture_exceptions(false)`.

Pings time out after the ingest timeout (`Config::with_ingest_timeout`, `CRONITOR_INGEST_TIMEOUT`), which defaults to 5 seconds, the same as the fixed ping timeout of 2.x. `timeout` (`CRONITOR_TIMEOUT`) is unchanged and applies to calls to the Cronitor REST API.

Nothing else changes until you set an ingest key (`Config::with_ingest_key`, `CRONITOR_INGEST_KEY`): without it no error events are sent.

## Roadmap

- Integration with [tokio-cron-scheduler](https://crates.io/crates/tokio-cron-scheduler) so scheduled jobs are monitored automatically.

## Contributing

Pull requests and features are happily considered! By participating in this project you agree to abide by the [Code of Conduct](http://contributor-covenant.org/version/2/0).

### To contribute

Fork, then clone the repo:

    git clone git@github.com:your-username/cronitor-rust.git

Set up your machine (Rust 1.75 or later, see [rustup](https://rustup.rs)):

    rustup component add rustfmt clippy

Make sure the tests pass:

    cargo test

**Optional:** Run integration tests against the real Cronitor API:

    export CRONITOR_TEST_API_KEY=your_api_key_here
    cargo test --test integration -- --ignored --nocapture

Make your change. Add tests for your change. Make the tests, formatting and lints pass:

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

Push to your fork and [submit a pull request](https://github.com/cronitorio/cronitor-rust/compare/)
