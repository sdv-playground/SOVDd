//! Transfer capability — under `/v1` the transfer modes a component's executor
//! supports (`DiagnosticBackend::update_transfer`, preferred first) are served
//! as `transfer` in the component's `capabilities.x-update` and, per update
//! target, in the root capability document's `x-update`. `/vehicle/v1` bodies
//! carry no such member.
//!
//! Two mock components over one shared `AppState`: `vm1` (the default, push
//! only) and `vm2` (`[Pull, Push]`). The mock lives in `common`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{get, json, BankedBackend, ScopedAuthorizer};
use serde_json::{json, Value};
use sovd_api::{create_router, AppState};
use sovd_client::testing::TestServer;
use sovd_core::{DiagnosticBackend, TransferMode, VerdictScope};

fn state() -> AppState {
    let vm1 = BankedBackend::new("vm1", VerdictScope::Update);
    let mut vm2 = BankedBackend::new("vm2", VerdictScope::Update);
    vm2.transfer = vec![TransferMode::Pull, TransferMode::Push];
    let mut backends = HashMap::new();
    backends.insert(
        "vm1".to_string(),
        Arc::new(vm1) as Arc<dyn DiagnosticBackend>,
    );
    backends.insert(
        "vm2".to_string(),
        Arc::new(vm2) as Arc<dyn DiagnosticBackend>,
    );
    AppState::new(backends)
}

async fn spawn(state: AppState) -> TestServer {
    TestServer::start(create_router(state))
        .await
        .expect("test server")
}

/// `GET {path}` → 200; returns the body.
async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> Value {
    let (status, body) = get(server, path, token).await;
    assert_eq!(status, 200, "{path}");
    json(&body)
}

#[tokio::test]
async fn v1_component_serves_transfer() {
    let server = spawn(state()).await;
    for (component, transfer) in [("vm1", json!(["push"])), ("vm2", json!(["pull", "push"]))] {
        let body = get_json(&server, &format!("/v1/components/{component}"), None).await;
        assert_eq!(
            body["capabilities"]["x-update"],
            json!({ "verdict": true, "verdict_scope": "update", "transfer": transfer }),
            "{body}"
        );
    }
}

#[tokio::test]
async fn v1_root_maps_transfer_per_update_target() {
    let server = spawn(state()).await;
    for path in ["/v1", "/v1/"] {
        let body = get_json(&server, path, None).await;
        assert_eq!(
            body["x-update"],
            json!({
                "update-targets": ["vm1", "vm2"],
                "transfer": { "vm1": ["push"], "vm2": ["pull", "push"] },
            }),
            "{path}: {body}"
        );
    }
}

#[tokio::test]
async fn v1_root_transfer_names_only_visible_targets() {
    let server = spawn(state().with_authorizer(Arc::new(ScopedAuthorizer))).await;
    let body = get_json(&server, "/v1/", Some("token-vm1")).await;
    assert_eq!(body["x-update"]["update-targets"], json!(["vm1"]), "{body}");
    assert_eq!(
        body["x-update"]["transfer"],
        json!({ "vm1": ["push"] }),
        "{body}"
    );

    let body = get_json(&server, "/v1/", Some("token-all")).await;
    let targets: Vec<&str> = body["x-update"]["update-targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    let keys: Vec<&str> = body["x-update"]["transfer"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, targets, "{body}");
}

#[cfg(feature = "legacy-tree")]
#[tokio::test]
async fn legacy_bodies_carry_no_transfer() {
    let server = spawn(state()).await;
    for path in [
        "/vehicle/v1/",
        "/vehicle/v1/components/vm1",
        "/vehicle/v1/components/vm2",
    ] {
        let (status, body) = get(&server, path, None).await;
        assert_eq!(status, 200, "{path}");
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("transfer"), "{path}: {text}");
    }
    let body = get_json(&server, "/vehicle/v1/components/vm2", None).await;
    assert_eq!(body["capabilities"]["x-update"], json!({ "verdict": true }));
}
