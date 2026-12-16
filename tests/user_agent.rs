#[test]
fn user_agent_has_the_unified_format() {
    let expected = format!(
        "monitorio-rust/{} ({}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    assert_eq!(monitorio::user_agent(), expected);
    assert!(monitorio::user_agent().starts_with(monitorio::USER_AGENT));
}
