#[test]
fn user_agent_carries_the_crate_version() {
    assert_eq!(
        monitorio::USER_AGENT,
        format!("monitorio-rust/{}", env!("CARGO_PKG_VERSION"))
    );
}
