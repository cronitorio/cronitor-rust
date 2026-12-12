use std::time::Duration;

use monitorio::{Client, Config, Error};

#[test]
fn config_new_has_spec_defaults() {
    let config = Config::new();
    assert_eq!(config.api_key(), None);
    assert_eq!(config.api_version(), None);
    assert_eq!(config.environment(), None);
    assert_eq!(config.timeout(), Duration::from_secs(10));
    assert_eq!(config.config_path(), None);
    assert_eq!(config.ingest_key(), None);
    assert_eq!(config.ingest_url(), "https://ingest.monitor.io");
    assert_eq!(config.ingest_timeout(), Duration::from_secs(5));
    assert_eq!(config.release(), None);
    assert!(config.capture_exceptions());
    assert!(!config.send_default_pii());
    assert!(config.panic_hook());
    assert!(config.in_app_include().is_empty());
    assert!(config.in_app_exclude().is_empty());
}

#[test]
fn config_builders_set_the_in_app_prefixes() {
    let config = Config::new()
        .with_in_app_include(["mylib", "other::jobs"])
        .with_in_app_exclude(vec![String::from("sqlx")]);
    assert_eq!(config.in_app_include(), ["mylib", "other::jobs"]);
    assert_eq!(config.in_app_exclude(), ["sqlx"]);
    let config = config.with_in_app_include(Vec::<String>::new());
    assert!(config.in_app_include().is_empty());
}

#[test]
fn config_builders_set_the_ingest_settings() {
    let config = Config::new()
        .with_ingest_key("0123456789abcdef0123456789abcdef")
        .with_ingest_url("https://eu.ingest.monitor.io/")
        .with_ingest_timeout(Duration::from_millis(1500))
        .with_release("2.4.1")
        .with_capture_exceptions(false)
        .with_send_default_pii(true)
        .with_panic_hook(false);
    assert_eq!(
        config.ingest_key(),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(config.ingest_url(), "https://eu.ingest.monitor.io");
    assert_eq!(config.ingest_timeout(), Duration::from_millis(1500));
    assert_eq!(config.release(), Some("2.4.1"));
    assert!(!config.capture_exceptions());
    assert!(config.send_default_pii());
    assert!(!config.panic_hook());
}

#[test]
fn ingest_url_gets_https_and_keeps_a_path_prefix() {
    let url = |raw: &str| Config::new().with_ingest_url(raw).ingest_url().to_string();
    assert_eq!(url("eu.ingest.monitor.io"), "https://eu.ingest.monitor.io");
    assert_eq!(
        url(" proxy.internal:8443/monitorio// "),
        "https://proxy.internal:8443/monitorio"
    );
    assert_eq!(url("http://127.0.0.1:9000"), "http://127.0.0.1:9000");
    assert_eq!(url("  "), "https://ingest.monitor.io");
}

#[test]
fn ingest_timeout_that_is_not_positive_gives_the_default() {
    let config = Config::new().with_ingest_timeout(Duration::ZERO);
    assert_eq!(config.ingest_timeout(), Duration::from_secs(5));
}

#[test]
fn config_builders_set_every_setting() {
    let config = Config::new()
        .with_api_key("key123")
        .with_api_version("2020-10-01")
        .with_environment("staging")
        .with_timeout(Duration::from_secs(30))
        .with_config_path("./monitorio.yaml");
    assert_eq!(config.api_key(), Some("key123"));
    assert_eq!(config.api_version(), Some("2020-10-01"));
    assert_eq!(config.environment(), Some("staging"));
    assert_eq!(config.timeout(), Duration::from_secs(30));
    assert_eq!(
        config
            .config_path()
            .map(|p| p.to_string_lossy().into_owned()),
        Some("./monitorio.yaml".to_string())
    );
}

#[test]
fn config_from_env_reads_monitorio_and_cronitor_variables() {
    // Environment variables are process-global, so this is the only test that
    // touches them; the assertions run under a single lock-free sequence.
    let cronitor_vars = [
        ("CRONITOR_API_KEY", "cronitor-key"),
        ("CRONITOR_API_VERSION", "2020-10-01"),
        ("CRONITOR_ENVIRONMENT", "staging"),
        ("CRONITOR_TIMEOUT", "25"),
        ("CRONITOR_CONFIG", "/etc/cronitor.yaml"),
        ("CRONITOR_INGEST_KEY", "0123456789abcdef0123456789abcdef"),
        ("CRONITOR_INGEST_URL", "eu.cronitor.link"),
        ("CRONITOR_INGEST_TIMEOUT", "2.5"),
        ("CRONITOR_RELEASE", "2.4.1"),
    ];
    let monitorio_vars = [
        ("MONITORIO_API_KEY", "monitorio-key"),
        ("MONITORIO_API_VERSION", "2025-01-01"),
        ("MONITORIO_ENVIRONMENT", "prod"),
        ("MONITORIO_TIMEOUT", "40"),
        ("MONITORIO_CONFIG", "/etc/monitorio.yaml"),
        ("MONITORIO_INGEST_KEY", "fedcba9876543210fedcba9876543210"),
        ("MONITORIO_INGEST_URL", "eu.ingest.monitor.io"),
        ("MONITORIO_INGEST_TIMEOUT", "7.5"),
        ("MONITORIO_RELEASE", "3.0.0"),
    ];
    let clear_all = || {
        for (k, _) in cronitor_vars.iter().chain(monitorio_vars.iter()) {
            std::env::remove_var(k);
        }
    };
    clear_all();

    // 1. Legacy CRONITOR_* variables work as fallback.
    for (k, v) in cronitor_vars {
        std::env::set_var(k, v);
    }
    let config = Config::from_env();
    clear_all();

    assert_eq!(config.api_key(), Some("cronitor-key"));
    assert_eq!(config.api_version(), Some("2020-10-01"));
    assert_eq!(config.environment(), Some("staging"));
    assert_eq!(config.timeout(), Duration::from_secs(25));
    assert_eq!(
        config
            .config_path()
            .map(|p| p.to_string_lossy().into_owned()),
        Some("/etc/cronitor.yaml".to_string())
    );
    assert_eq!(
        config.ingest_key(),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(config.ingest_url(), "https://eu.cronitor.link");
    assert_eq!(config.ingest_timeout(), Duration::from_millis(2500));
    assert_eq!(config.release(), Some("2.4.1"));
    assert!(config.panic_hook());

    // 2. MONITORIO_* variables work on their own.
    for (k, v) in monitorio_vars {
        std::env::set_var(k, v);
    }
    let config = Config::from_env();
    clear_all();

    assert_eq!(config.api_key(), Some("monitorio-key"));
    assert_eq!(config.api_version(), Some("2025-01-01"));
    assert_eq!(config.environment(), Some("prod"));
    assert_eq!(config.timeout(), Duration::from_secs(40));
    assert_eq!(
        config
            .config_path()
            .map(|p| p.to_string_lossy().into_owned()),
        Some("/etc/monitorio.yaml".to_string())
    );
    assert_eq!(
        config.ingest_key(),
        Some("fedcba9876543210fedcba9876543210")
    );
    assert_eq!(config.ingest_url(), "https://eu.ingest.monitor.io");
    assert_eq!(config.ingest_timeout(), Duration::from_millis(7500));
    assert_eq!(config.release(), Some("3.0.0"));

    // 3. MONITORIO_* wins over CRONITOR_* when both are set.
    for (k, v) in cronitor_vars.iter().chain(monitorio_vars.iter()) {
        std::env::set_var(k, v);
    }
    let config = Config::from_env();
    clear_all();

    assert_eq!(config.api_key(), Some("monitorio-key"));
    assert_eq!(config.api_version(), Some("2025-01-01"));
    assert_eq!(config.environment(), Some("prod"));
    assert_eq!(config.timeout(), Duration::from_secs(40));
    assert_eq!(
        config
            .config_path()
            .map(|p| p.to_string_lossy().into_owned()),
        Some("/etc/monitorio.yaml".to_string())
    );
    assert_eq!(
        config.ingest_key(),
        Some("fedcba9876543210fedcba9876543210")
    );
    assert_eq!(config.ingest_url(), "https://eu.ingest.monitor.io");
    assert_eq!(config.ingest_timeout(), Duration::from_millis(7500));
    assert_eq!(config.release(), Some("3.0.0"));

    // 4. Empty MONITORIO_* falls back to CRONITOR_*.
    std::env::set_var("MONITORIO_API_KEY", "   ");
    std::env::set_var("CRONITOR_API_KEY", "fallback-key");
    let config = Config::from_env();
    clear_all();
    assert_eq!(config.api_key(), Some("fallback-key"));

    for bad in ["abc", "0", "-3", "nan", "inf", "1e400", ""] {
        std::env::set_var("MONITORIO_INGEST_TIMEOUT", bad);
        let config = Config::from_env();
        std::env::remove_var("MONITORIO_INGEST_TIMEOUT");
        assert_eq!(config.ingest_timeout(), Duration::from_secs(5), "{bad:?}");

        std::env::set_var("CRONITOR_INGEST_TIMEOUT", bad);
        let config = Config::from_env();
        std::env::remove_var("CRONITOR_INGEST_TIMEOUT");
        assert_eq!(config.ingest_timeout(), Duration::from_secs(5), "{bad:?}");
    }

    // Empty / unparsable values fall back to the defaults.
    std::env::set_var("MONITORIO_API_KEY", "");
    std::env::set_var("MONITORIO_TIMEOUT", "not-a-number");
    let config = Config::from_env();
    clear_all();
    assert_eq!(config.api_key(), None);
    assert_eq!(config.timeout(), Duration::from_secs(10));
}

#[test]
fn error_variants_display_their_context() {
    let cases: Vec<(Error, &str)> = vec![
        (Error::MonitorNotFound("abc".into()), "abc"),
        (Error::ConfigValidation("no path".into()), "no path"),
        (Error::ApiValidation("bad schedule".into()), "bad schedule"),
        (Error::Authentication("no api key".into()), "no api key"),
        (Error::Api("boom".into()), "boom"),
    ];
    for (err, needle) in cases {
        let text = err.to_string();
        assert!(text.contains(needle), "{text:?} should contain {needle:?}");
    }
    let io: Error = std::io::Error::new(std::io::ErrorKind::NotFound, "gone").into();
    assert!(matches!(io, Error::Io(_)));
    let json: Error = serde_json::from_str::<serde_json::Value>("{")
        .unwrap_err()
        .into();
    assert!(matches!(json, Error::Json(_)));
    let yaml: Error = serde_yaml::from_str::<serde_yaml::Value>(": :")
        .unwrap_err()
        .into();
    assert!(matches!(yaml, Error::Yaml(_)));
}

#[test]
fn debug_output_does_not_print_the_keys() {
    let api_key = "secret-api-key-0123456789";
    let ingest_key = "0123456789abcdef0123456789abcdef";
    let config = Config::new()
        .with_api_key(api_key)
        .with_ingest_key(ingest_key)
        .with_environment("staging");
    let client = Client::new(config.clone());
    let monitor = client.monitor("nightly-import");
    let other = "another-secret-api-key";

    let printed = [
        format!("{config:?}"),
        format!("{config:#?}"),
        format!("{client:?}"),
        format!("{monitor:?}"),
        format!("{:?}", monitor.clone().with_api_key(other)),
        format!("{:?}", client.error_app("app").with_api_key(other)),
        format!("{:?}", client.error_group("group").with_api_key(other)),
    ];
    for text in &printed {
        for secret in [api_key, ingest_key, other] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    // a key that is set can be told from one that is not, and the rest is as before
    let text = &printed[0];
    assert!(text.contains(r#"api_key: Some("[redacted]")"#), "{text}");
    assert!(text.contains(r#"ingest_key: Some("[redacted]")"#), "{text}");
    assert!(text.contains(r#"environment: Some("staging")"#), "{text}");
    let unset = format!("{:?}", Config::new());
    assert!(unset.contains("api_key: None, "), "{unset}");
    assert_eq!(config.api_key(), Some(api_key));
    assert_eq!(config.ingest_key(), Some(ingest_key));
}
