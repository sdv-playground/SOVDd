//! `AppState::deliver_verdict` — an embedder hands Commit or Rollback to the
//! update of a component that waits for a verdict after an orchestrated
//! execute, waits until the execute task has settled it, and learns the
//! outcome. The settled update then reads as if a per-update verdict had been
//! posted: COMMITTED or ROLLED_BACK, deletable, its id registrable again.
//!
//! Real router over a shared `AppState`, the banked mock from `common`:
//! `member` (`VerdictScope::Node`, its per-update verbs refused under `/v1`)
//! and `solo` (`VerdictScope::Update`).

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use common::BankedBackend;
use serde_json::Value;
use sovd_api::state::{UpdateState, Verdict, WaitingVerdict};
use sovd_api::{create_router, ApiError, AppState};
use sovd_client::testing::TestServer;
use sovd_core::{DiagnosticBackend, FlashState, VerdictScope};
use tokio::sync::Notify;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Fixture {
    server: TestServer,
    state: AppState,
    member: Arc<BankedBackend>,
    solo: Arc<BankedBackend>,
}

async fn spawn() -> Fixture {
    let member = Arc::new(BankedBackend::new("member", VerdictScope::Node));
    let solo = Arc::new(BankedBackend::new("solo", VerdictScope::Update));
    let mut backends = HashMap::new();
    backends.insert(
        "member".to_string(),
        member.clone() as Arc<dyn DiagnosticBackend>,
    );
    backends.insert(
        "solo".to_string(),
        solo.clone() as Arc<dyn DiagnosticBackend>,
    );
    let state = AppState::new(backends);
    let server = TestServer::start(create_router(state.clone()))
        .await
        .expect("test server");
    Fixture {
        server,
        state,
        member,
        solo,
    }
}

fn url(server: &TestServer, path: &str) -> String {
    format!("{}{}", server.base_url(), path)
}

async fn send(server: &TestServer, method: reqwest::Method, path: &str) -> reqwest::Response {
    reqwest::Client::new()
        .request(method, url(server, path))
        .send()
        .await
        .expect("request")
}

async fn register(server: &TestServer, component: &str, id: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(url(server, &format!("/v1/components/{component}/updates")))
        .json(&serde_json::json!({ "id": id }))
        .send()
        .await
        .expect("register")
        .status()
}

async fn status(server: &TestServer, base: &str, component: &str, id: &str) -> Value {
    let resp = send(
        server,
        reqwest::Method::GET,
        &format!("{base}/components/{component}/updates/{id}/status"),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json().await.unwrap()
}

async fn poll_until(
    server: &TestServer,
    component: &str,
    id: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..200 {
        let body = status(server, "/v1", component, id).await;
        if done(&body) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("update {id} on {component} never reached the expected state");
}

/// Register, upload, prepare and execute (orchestrated, as every `/v1`
/// execute is) an update on `component` under `/v1`, until it awaits a
/// verdict.
async fn drive_to_awaiting_verdict(server: &TestServer, component: &str, id: &str) {
    drive_to_prepared(server, component, id).await;
    execute(server, component, id).await;
    poll_until(server, component, id, |b| {
        b["x-ota-substate"] == "awaiting-verdict"
    })
    .await;
}

async fn execute(server: &TestServer, component: &str, id: &str) {
    let update = format!("/v1/components/{component}/updates/{id}");
    let resp = send(server, reqwest::Method::PUT, &format!("{update}/execute")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
}

/// Register, upload and prepare an update on `component` under `/v1`.
async fn drive_to_prepared(server: &TestServer, component: &str, id: &str) {
    assert_eq!(
        register(server, component, id).await,
        reqwest::StatusCode::CREATED
    );
    let update = format!("/v1/components/{component}/updates/{id}");
    let resp = reqwest::Client::new()
        .put(url(server, &format!("{update}/bulk-data/manifest")))
        .header("content-type", "application/octet-stream")
        .body(b"banked".to_vec())
        .send()
        .await
        .expect("upload");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let resp = send(server, reqwest::Method::PUT, &format!("{update}/prepare")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let prepared = poll_until(server, component, id, |b| {
        matches!(b["status"].as_str(), Some("completed") | Some("failed"))
    })
    .await;
    assert_eq!(prepared["status"], "completed");
}

/// The single settled update of `outcome`.
fn settled_one(outcome: WaitingVerdict) -> sovd_api::state::SettledUpdate {
    match outcome {
        WaitingVerdict::Settled(mut updates) => {
            assert_eq!(updates.len(), 1, "{updates:?}");
            updates.pop().unwrap()
        }
        other => panic!("expected Settled, got {other:?}"),
    }
}

fn counts(backend: &BankedBackend) -> (usize, usize) {
    (*backend.commits.lock(), *backend.rollbacks.lock())
}

/// After settling: `/v1` (and the legacy tree) read `x_state`, DELETE answers
/// 204 and the same id registers again.
async fn assert_settled_wire(f: &Fixture, component: &str, id: &str, x_state: &str) {
    let body = status(&f.server, "/v1", component, id).await;
    assert_eq!(body["x-update"]["state"], x_state, "{body}");
    assert!(body.get("x-ota-substate").is_none(), "{body}");
    #[cfg(feature = "legacy-tree")]
    {
        let body = status(&f.server, "/vehicle/v1", component, id).await;
        assert_eq!(body["x-update"]["state"], x_state, "{body}");
    }
    let resp = send(
        &f.server,
        reqwest::Method::DELETE,
        &format!("/v1/components/{component}/updates/{id}"),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(
        register(&f.server, component, id).await,
        reqwest::StatusCode::CREATED
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// (a) + (e): a node-transaction member, whose per-update verbs `/v1`
/// refuses, is rolled back by the delivery.
#[tokio::test]
async fn rollback_settles_a_node_member() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "member", "u-rb").await;
    let resp = send(
        &f.server,
        reqwest::Method::PUT,
        "/v1/components/member/updates/u-rb/x-update-rollback",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    let settled = settled_one(
        f.state
            .deliver_verdict("member", Verdict::Rollback)
            .await
            .unwrap(),
    );
    assert_eq!(settled.update_id, "u-rb");
    assert_eq!(settled.state, UpdateState::RolledBack);
    assert!(settled.succeeded);
    let error = settled.error.expect("rollback error");
    assert_eq!(error.error_code, "x-ota-verdict-rollback");
    assert_eq!(error.message, "rolled back by orchestrator verdict");
    assert_eq!(counts(&f.member), (0, 1));

    let body = status(&f.server, "/v1", "member", "u-rb").await;
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["error_code"], "x-ota-verdict-rollback");
    assert_settled_wire(&f, "member", "u-rb", "ROLLED_BACK").await;
    assert_eq!(counts(&f.member), (0, 1));
}

/// (b) + (e): commit on an activated trial.
#[tokio::test]
async fn commit_settles_a_node_member() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "member", "u-c").await;
    let settled = settled_one(
        f.state
            .deliver_verdict("member", Verdict::Commit)
            .await
            .unwrap(),
    );
    assert_eq!(settled.update_id, "u-c");
    assert_eq!(settled.state, UpdateState::Committed);
    assert!(settled.error.is_none());
    assert!(settled.succeeded);
    assert_eq!(counts(&f.member), (1, 0));
    assert_eq!(*f.member.flash_state.lock(), FlashState::Committed);

    let body = status(&f.server, "/v1", "member", "u-c").await;
    assert_eq!(body["status"], "completed");
    assert_settled_wire(&f, "member", "u-c", "COMMITTED").await;
}

/// (c): commit without a live trial is refused and claims nothing.
#[tokio::test]
async fn commit_requires_activated() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "solo", "u-na").await;
    *f.solo.flash_state.lock() = FlashState::Verifying;
    match f.state.deliver_verdict("solo", Verdict::Commit).await {
        Err(ApiError::Conflict(message)) => assert_eq!(
            message,
            "x-ota commit requires activation state Activated, got Verifying"
        ),
        other => panic!("expected Conflict, got {other:?}"),
    }
    let body = status(&f.server, "/v1", "solo", "u-na").await;
    assert_eq!(body["x-ota-substate"], "awaiting-verdict");
    assert_eq!(counts(&f.solo), (0, 0));

    let settled = settled_one(
        f.state
            .deliver_verdict("solo", Verdict::Rollback)
            .await
            .unwrap(),
    );
    assert_eq!(settled.state, UpdateState::RolledBack);
    assert_eq!(counts(&f.solo), (0, 1));
}

/// (d): nothing waiting → `NoneWaiting`, backend untouched.
#[tokio::test]
async fn nothing_waiting() {
    let f = spawn().await;
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        // No entry.
        assert!(matches!(
            f.state.deliver_verdict("solo", verdict).await.unwrap(),
            WaitingVerdict::NoneWaiting
        ));
    }
    // Only registered.
    assert_eq!(
        register(&f.server, "solo", "u-reg").await,
        reqwest::StatusCode::CREATED
    );
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        assert!(matches!(
            f.state.deliver_verdict("solo", verdict).await.unwrap(),
            WaitingVerdict::NoneWaiting
        ));
    }
    assert_eq!(counts(&f.solo), (0, 0));

    // Already settled.
    drive_to_awaiting_verdict(&f.server, "member", "u-done").await;
    f.state
        .deliver_verdict("member", Verdict::Rollback)
        .await
        .unwrap();
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        assert!(matches!(
            f.state.deliver_verdict("member", verdict).await.unwrap(),
            WaitingVerdict::NoneWaiting
        ));
    }
    assert_eq!(counts(&f.member), (0, 1));
}

/// (f): a failing `commit_flash` is a settled outcome, not an `Err`.
#[tokio::test]
async fn failed_commit_is_settled() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "member", "u-f").await;
    *f.member.fail_commit.lock() = true;
    let settled = settled_one(
        f.state
            .deliver_verdict("member", Verdict::Commit)
            .await
            .unwrap(),
    );
    assert!(!settled.succeeded);
    let error = settled.error.expect("commit error");
    assert_eq!(error.error_code, "update-execution-failed");
    assert_eq!(error.message, "commit: Internal error: commit refused");
    assert_eq!(counts(&f.member), (1, 0));
    let body = status(&f.server, "/v1", "member", "u-f").await;
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["error_code"], "update-execution-failed");
    assert_eq!(body["x-update"]["state"], "FAILED");
}

/// (g): of two concurrent deliveries exactly one settles; the other answers
/// `NoneWaiting`, whichever verdicts they carry.
#[tokio::test]
async fn concurrent_deliveries_settle_once() {
    let f = spawn().await;
    for (i, (first, second)) in [
        (Verdict::Rollback, Verdict::Rollback),
        (Verdict::Commit, Verdict::Rollback),
        (Verdict::Rollback, Verdict::Commit),
        (Verdict::Commit, Verdict::Commit),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("u-race-{i}");
        drive_to_awaiting_verdict(&f.server, "member", &id).await;
        let before = counts(&f.member);
        let a = tokio::spawn({
            let state = f.state.clone();
            async move { state.deliver_verdict("member", first).await }
        });
        let b = tokio::spawn({
            let state = f.state.clone();
            async move { state.deliver_verdict("member", second).await }
        });
        let outcomes = [a.await.unwrap().unwrap(), b.await.unwrap().unwrap()];
        let settled: Vec<_> = outcomes
            .iter()
            .filter(|o| matches!(o, WaitingVerdict::Settled(_)))
            .collect();
        assert_eq!(settled.len(), 1, "{outcomes:?}");
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, WaitingVerdict::NoneWaiting))
                .count(),
            1,
            "{outcomes:?}"
        );
        let after = counts(&f.member);
        assert_eq!(
            (after.0 - before.0) + (after.1 - before.1),
            1,
            "one backend verdict"
        );
    }
}

/// Every update of the component that waits takes the verdict.
#[tokio::test]
async fn settles_every_waiting_update_of_the_component() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "solo", "u-1").await;
    drive_to_awaiting_verdict(&f.server, "solo", "u-2").await;
    drive_to_awaiting_verdict(&f.server, "member", "u-other").await;
    let WaitingVerdict::Settled(mut updates) = f
        .state
        .deliver_verdict("solo", Verdict::Rollback)
        .await
        .unwrap()
    else {
        panic!("expected Settled");
    };
    updates.sort_by(|a, b| a.update_id.cmp(&b.update_id));
    let ids: Vec<_> = updates.iter().map(|u| u.update_id.as_str()).collect();
    assert_eq!(ids, ["u-1", "u-2"]);
    assert!(updates.iter().all(|u| u.state == UpdateState::RolledBack));
    assert_eq!(counts(&f.solo), (0, 2));
    // Another component's waiting update is left alone.
    let body = status(&f.server, "/v1", "member", "u-other").await;
    assert_eq!(body["x-ota-substate"], "awaiting-verdict");
    assert_eq!(counts(&f.member), (0, 0));
}

#[tokio::test]
async fn unknown_component_and_pending() {
    let f = spawn().await;
    match f.state.deliver_verdict("nope", Verdict::Rollback).await {
        Err(ApiError::NotFound(message)) => assert_eq!(message, "Component not found: nope"),
        other => panic!("expected NotFound, got {other:?}"),
    }
    drive_to_awaiting_verdict(&f.server, "solo", "u-p").await;
    assert!(matches!(
        f.state.deliver_verdict("solo", Verdict::Pending).await,
        Err(ApiError::BadRequest(_))
    ));
    let body = status(&f.server, "/v1", "solo", "u-p").await;
    assert_eq!(body["x-ota-substate"], "awaiting-verdict");
    assert_eq!(counts(&f.solo), (0, 0));
}

/// A failing `rollback_flash` is settled as `RolledBack` but not succeeded.
#[tokio::test]
async fn failed_rollback_is_settled() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "member", "u-rf").await;
    *f.member.fail_rollback.lock() = true;
    let settled = settled_one(
        f.state
            .deliver_verdict("member", Verdict::Rollback)
            .await
            .unwrap(),
    );
    assert_eq!(settled.state, UpdateState::RolledBack);
    assert!(!settled.succeeded);
    let error = settled.error.expect("rollback error");
    assert_eq!(error.error_code, "x-ota-verdict-rollback");
    assert_eq!(
        error.message,
        "rollback_flash failed: Internal error: rollback refused"
    );
    assert_eq!(counts(&f.member), (0, 1));
}

fn assert_executing(outcome: Result<WaitingVerdict, ApiError>, id: &str) {
    match outcome {
        Err(ApiError::Conflict(message)) => assert_eq!(
            message,
            format!(
                "update {id} is still executing; a verdict can be delivered once it waits for one"
            )
        ),
        other => panic!("expected Conflict, got {other:?}"),
    }
}

/// An update whose execute has not reached `awaiting-verdict` refuses the
/// delivery and nothing is claimed; once it waits, the same call settles. A
/// prepared update with no execute started does not refuse.
#[tokio::test]
async fn executing_update_refuses_until_it_waits() {
    let f = spawn().await;
    drive_to_prepared(&f.server, "solo", "u-x").await;
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        assert!(matches!(
            f.state.deliver_verdict("solo", verdict).await.unwrap(),
            WaitingVerdict::NoneWaiting
        ));
    }

    let gate = Arc::new(Notify::new());
    *f.solo.activate_gate.lock() = Some(gate.clone());
    execute(&f.server, "solo", "u-x").await;
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        assert_executing(f.state.deliver_verdict("solo", verdict).await, "u-x");
    }
    let body = status(&f.server, "/v1", "solo", "u-x").await;
    assert_eq!(body["status"], "inProgress");
    assert!(body.get("x-ota-substate").is_none(), "{body}");
    assert_eq!(counts(&f.solo), (0, 0));

    gate.notify_one();
    poll_until(&f.server, "solo", "u-x", |b| {
        b["x-ota-substate"] == "awaiting-verdict"
    })
    .await;
    let settled = settled_one(
        f.state
            .deliver_verdict("solo", Verdict::Rollback)
            .await
            .unwrap(),
    );
    assert_eq!(settled.update_id, "u-x");
    assert!(settled.succeeded);
    assert_eq!(counts(&f.solo), (0, 1));
}

/// One update waits, another of the component is still executing: refused,
/// all or nothing; the waiting one keeps waiting.
#[tokio::test]
async fn waiting_and_executing_refuses_all() {
    let f = spawn().await;
    drive_to_awaiting_verdict(&f.server, "solo", "u-w").await;
    drive_to_prepared(&f.server, "solo", "u-x").await;
    let gate = Arc::new(Notify::new());
    *f.solo.activate_gate.lock() = Some(gate.clone());
    execute(&f.server, "solo", "u-x").await;
    for verdict in [Verdict::Commit, Verdict::Rollback] {
        assert_executing(f.state.deliver_verdict("solo", verdict).await, "u-x");
    }
    let body = status(&f.server, "/v1", "solo", "u-w").await;
    assert_eq!(body["x-ota-substate"], "awaiting-verdict");
    assert_eq!(counts(&f.solo), (0, 0));

    gate.notify_one();
    poll_until(&f.server, "solo", "u-x", |b| {
        b["x-ota-substate"] == "awaiting-verdict"
    })
    .await;
    let WaitingVerdict::Settled(mut updates) = f
        .state
        .deliver_verdict("solo", Verdict::Rollback)
        .await
        .unwrap()
    else {
        panic!("expected Settled");
    };
    updates.sort_by(|a, b| a.update_id.cmp(&b.update_id));
    let ids: Vec<_> = updates.iter().map(|u| u.update_id.as_str()).collect();
    assert_eq!(ids, ["u-w", "u-x"]);
    assert!(updates.iter().all(|u| u.succeeded));
    assert_eq!(counts(&f.solo), (0, 2));
}
