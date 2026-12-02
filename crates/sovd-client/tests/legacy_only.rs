//! A `dialect-legacy`-only build (`--no-default-features --features dialect-legacy`): the `/v1`
//! dialect, its node form and discovery are not in it; a client speaks `/vehicle/v1` only.

#![cfg(all(feature = "dialect-legacy", not(feature = "dialect-v1")))]

mod common;

use common::Server;
use sovd_client::{Dialect, FlashClient, Paths, SovdClient};

#[test]
fn defaults_are_legacy() {
    assert_eq!(Dialect::default(), Dialect::Legacy);
    assert_eq!(Paths::default(), Paths::legacy());
    assert!(!Paths::default().is_v1());
    assert_eq!(Paths::default().base(), "/vehicle/v1");
}

#[test]
fn v1_is_not_in_the_build() {
    assert_eq!(
        "v1".parse::<Dialect>().unwrap_err(),
        "this client is built without the 'v1' dialect (expected 'legacy')"
    );
    assert_eq!(
        "auto".parse::<Dialect>().unwrap_err(),
        "unknown SOVD dialect 'auto' (expected 'legacy')"
    );
    assert!(serde_json::from_str::<Dialect>(r#""v1""#).is_err());
    assert!(serde_json::from_str::<Paths>(r#"{"dialect":"v1"}"#).is_err());
}

#[tokio::test]
async fn plain_constructors_speak_legacy_without_a_request() {
    // A node server: the legacy tree stays flat there.
    let s = Server::start(true).await;
    let client = SovdClient::new(&s.base())
        .unwrap()
        .with_dialect(Dialect::Legacy)
        .await
        .unwrap();
    let flash = FlashClient::for_sovd(&s.base(), "vm1").unwrap();
    assert!(s.take().is_empty());
    let _ = client.read_status("vm1").await;
    let _ = flash.list_updates().await;
    assert_eq!(
        s.take(),
        [
            "GET /vehicle/v1/components/vm1/status",
            "GET /vehicle/v1/components/vm1/updates"
        ]
    );
}
