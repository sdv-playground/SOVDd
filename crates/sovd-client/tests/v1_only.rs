//! A `dialect-v1`-only build (`--no-default-features --features dialect-v1`): the legacy dialect
//! is not in it, and a plain constructor speaks `/v1` flat without sending a request.

#![cfg(all(feature = "dialect-v1", not(feature = "dialect-legacy")))]

mod common;

use common::Server;
use sovd_client::{Dialect, FlashClient, FlashConfig, Paths, SovdClient};

#[test]
fn defaults_are_v1_flat() {
    assert_eq!(Dialect::default(), Dialect::V1);
    assert_eq!(Paths::default(), Paths::v1(None));
    assert!(Paths::default().is_v1());
    assert_eq!(Paths::default().base(), "/v1");
    // A `/v1` map always names its dialect when serialized.
    let yaml = FlashConfig::builder("http://localhost:8080")
        .component_id("vm1")
        .build()
        .to_yaml()
        .unwrap();
    assert!(yaml.contains("dialect: v1"), "{yaml}");
}

#[test]
fn legacy_is_not_in_the_build() {
    assert_eq!(
        "legacy".parse::<Dialect>().unwrap_err(),
        "this client is built without the 'legacy' dialect (expected 'v1')"
    );
    assert_eq!(
        "auto".parse::<Dialect>().unwrap_err(),
        "unknown SOVD dialect 'auto' (expected 'v1')"
    );
    assert!(serde_json::from_str::<Dialect>(r#""legacy""#).is_err());
    assert!(serde_json::from_str::<Paths>(r#"{"dialect":"legacy"}"#).is_err());
    assert_eq!(
        serde_json::from_str::<Paths>("{}").unwrap(),
        Paths::v1(None)
    );
}

#[tokio::test]
async fn plain_constructors_speak_v1_flat_without_a_request() {
    let s = Server::start(false).await;
    let client = SovdClient::new(&s.base()).unwrap();
    let flash = FlashClient::for_sovd(&s.base(), "vm1").unwrap();
    assert!(s.take().is_empty());
    let _ = client.read_status("vm1").await;
    let _ = flash.list_updates().await;
    assert_eq!(
        s.take(),
        [
            "GET /v1/components/vm1/status",
            "GET /v1/components/vm1/updates"
        ]
    );
}

#[tokio::test]
async fn with_dialect_resolves_the_node() {
    let s = Server::start(true).await;
    let client = SovdClient::new(&s.base())
        .unwrap()
        .with_dialect(Dialect::V1)
        .await
        .unwrap();
    assert_eq!(client.paths(), &Paths::v1(Some("hpc".into())));
    let flash = FlashClient::for_sovd(&s.base(), "vm1")
        .unwrap()
        .with_dialect(Dialect::V1)
        .await
        .unwrap();
    assert_eq!(flash.config().paths, Paths::v1(Some("hpc".into())));
    s.take();
    let _ = client.read_status("vm1").await;
    let _ = flash.list_updates().await;
    assert_eq!(
        s.take(),
        [
            "GET /v1/components/hpc/subcomponents/vm1/status",
            "GET /v1/components/hpc/subcomponents/vm1/updates"
        ]
    );
}
