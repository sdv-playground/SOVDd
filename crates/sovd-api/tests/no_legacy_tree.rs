//! A build without the `legacy-tree` feature: the entity API is served under
//! `/v1` only, and `/vehicle/v1` is an unknown path like any other.
//!
//! Same in-process `TestServer` + mock backend pattern as `dual_base.rs`; the
//! mock and helpers live in `common`.

#![cfg(not(feature = "legacy-tree"))]

mod common;

use common::*;

#[tokio::test]
async fn the_legacy_base_is_an_unknown_path() {
    let server = open_server().await;
    let (unknown_status, unknown_body) = get(&server, "/nope", None).await;
    let unknown = json(&unknown_body);
    for path in ["/vehicle/v1/components", "/vehicle/v1/"] {
        let (status, body) = get(&server, path, None).await;
        assert_eq!(status, unknown_status, "{path}");
        let body = json(&body);
        assert_eq!(body["error_code"], unknown["error_code"], "{path}: {body}");
    }
    // A scoped docs request under it is one under no base.
    assert_eq!(
        get(&server, "/vehicle/v1/x/docs", None).await,
        get(&server, "/nope/x/docs", None).await
    );
}

#[tokio::test]
async fn version_info_lists_only_v1() {
    let server = open_server().await;
    let (status, body) = get(&server, "/version-info", None).await;
    assert_eq!(status, 200);
    let body = json(&body);
    let info = body["sovd_info"].as_array().expect("sovd_info array");
    assert_eq!(info.len(), 1, "{body}");
    assert_eq!(info[0]["base_uri"], "/v1");
}

#[tokio::test]
async fn v1_components_are_served() {
    let server = open_server().await;
    let (status, _) = get(&server, "/v1/components", None).await;
    assert_eq!(status, 200);
}
