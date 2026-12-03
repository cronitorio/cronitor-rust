# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
