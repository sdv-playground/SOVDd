//! An execute that arms a node transaction (docs/x-update.md, "Execute"):
//! under `/v1` the backend of the executed update names the other components
//! whose prepared updates its execute arms (`execute_members`); the server
//! refuses up front when the backend says the transaction is not ready, the
//! client's scope misses a member, or a member is not prepared, and otherwise
//! starts each member's execute
//! once the initiator's `finalize_flash` has held. A repeated execute is
//! accepted without effect. `AppState::execute_prepared` is the embedder's
//! way to the same execute.
//!
//! Real router over a shared `AppState`, the banked mock from `common`:
//! components `ecu_a` and `ecu_b` (names the scoped test authorizer knows).

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use common::{BankedBackend, ScopedAuthorizer};
use parking_lot::Mutex;
use serde_json::Value;
use sovd_api::{create_router, ApiError, AppState};
use sovd_client::testing::TestServer;
use sovd_core::{DiagnosticBackend, VerdictScope};

const A: &str = "ecu_a";
const B: &str = "ecu_b";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Fixture {
    server: TestServer,
    state: AppState,
    a: Arc<BankedBackend>,
    b: Arc<BankedBackend>,
    /// `finalize_flash` calls of both backends, in order.
    finalizes: Arc<Mutex<Vec<String>>>,
    /// The bearer every request carries (`None`: auth off).
    token: Option<&'static str>,
}

/// `ecu_a` and `ecu_b`, each adjusted by `setup`; `ecu_a` names `ecu_b` as
/// the member of its node transaction unless `setup` says otherwise. With a
/// `token`, behind the scoped test authorizer, every request carrying it.
async fn spawn(token: Option<&'static str>, setup: impl Fn(&str, &mut BankedBackend)) -> Fixture {
    let finalizes = Arc::new(Mutex::new(Vec::new()));
    let make = |id: &str| {
        let mut backend = BankedBackend::new(id, VerdictScope::Update);
        backend.capabilities.bulk_data = true;
        backend.finalizes = finalizes.clone();
        if id == A {
            *backend.members.lock() = vec![B.to_string()];
        }
        setup(id, &mut backend);
        Arc::new(backend)
    };
    let (a, b) = (make(A), make(B));
    let mut backends: HashMap<String, Arc<dyn DiagnosticBackend>> = HashMap::new();
    backends.insert(A.to_string(), a.clone());
    backends.insert(B.to_string(), b.clone());
    let mut state = AppState::new(backends);
    if token.is_some() {
        state = state.with_authorizer(Arc::new(ScopedAuthorizer));
    }
    let server = TestServer::start(create_router(state.clone()))
        .await
        .expect("test server");
    Fixture {
        server,
        state,
        a,
        b,
        finalizes,
        token,
    }
}

fn no_setup(_: &str, _: &mut BankedBackend) {}

impl Fixture {
    async fn send_as(
        &self,
        token: Option<&str>,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::Response {
        let mut req =
            reqwest::Client::new().request(method, format!("{}{path}", self.server.base_url()));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        req.send().await.expect("request")
    }

    async fn send(&self, method: reqwest::Method, path: &str) -> reqwest::Response {
        self.send_as(self.token, method, path).await
    }

    async fn status(&self, component: &str, id: &str) -> Value {
        let path = format!("/v1/components/{component}/updates/{id}/status");
        let resp = self.send(reqwest::Method::GET, &path).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{path}");
        resp.json().await.unwrap()
    }

    async fn poll_until(&self, component: &str, id: &str, done: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let body = self.status(component, id).await;
            if done(&body) {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("update {id} on {component} never reached the expected state");
    }

    async fn awaiting_verdict(&self, component: &str, id: &str) -> Value {
        let body = self
            .poll_until(component, id, |b| b["x-ota-substate"] == "awaiting-verdict")
            .await;
        assert_eq!(body["phase"], "execute", "{body}");
        assert_eq!(body["status"], "inProgress", "{body}");
        body
    }

    /// Register and upload update `id` on `component` under `/v1`, not
    /// prepared (prepare/pending).
    async fn upload(&self, component: &str, id: &str) {
        let mut req = reqwest::Client::new()
            .post(format!(
                "{}/v1/components/{component}/updates",
                self.server.base_url()
            ))
            .json(&serde_json::json!({ "id": id }));
        if let Some(token) = self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.expect("register");
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
        let update = format!("/v1/components/{component}/updates/{id}");
        let mut req = reqwest::Client::new()
            .put(format!(
                "{}{update}/bulk-data/manifest",
                self.server.base_url()
            ))
            .header("content-type", "application/octet-stream")
            .body(b"banked".to_vec());
        if let Some(token) = self.token {
            req = req.bearer_auth(token);
        }
        assert_eq!(
            req.send().await.expect("upload").status(),
            reqwest::StatusCode::CREATED
        );
    }

    /// Register, upload and prepare update `id` on `component` under `/v1`.
    async fn prepare(&self, component: &str, id: &str) {
        self.upload(component, id).await;
        let update = format!("/v1/components/{component}/updates/{id}");
        let resp = self
            .send(reqwest::Method::PUT, &format!("{update}/prepare"))
            .await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
        let prepared = self
            .poll_until(component, id, |b| {
                matches!(b["status"].as_str(), Some("completed") | Some("failed"))
            })
            .await;
        assert_eq!(prepared["phase"], "prepare", "{prepared}");
        assert_eq!(prepared["status"], "completed", "{prepared}");
    }

    fn finalizes(&self) -> Vec<String> {
        self.finalizes.lock().clone()
    }
}

/// The update's path through the component collection or the node-level one.
fn update_path(node: bool, component: &str, id: &str) -> String {
    if node {
        format!("/v1/updates/{id}")
    } else {
        format!("/v1/components/{component}/updates/{id}")
    }
}

fn location(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(reqwest::header::LOCATION)
        .expect("Location header")
        .to_str()
        .unwrap()
        .to_string()
}

/// PUT `{update}/execute` as `token`; asserts 202 + `Location` to the status
/// and returns the `Location`.
async fn execute_as(f: &Fixture, token: Option<&str>, update: &str) -> String {
    let resp = f
        .send_as(token, reqwest::Method::PUT, &format!("{update}/execute"))
        .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{update}");
    let location = location(&resp);
    assert_eq!(location, format!("{update}/status"));
    location
}

async fn execute(f: &Fixture, update: &str) -> String {
    execute_as(f, f.token, update).await
}

/// PUT `{update}/execute` as `token`, expecting `status`; returns the error.
async fn execute_refused(f: &Fixture, token: Option<&str>, update: &str, status: u16) -> Value {
    let resp = f
        .send_as(token, reqwest::Method::PUT, &format!("{update}/execute"))
        .await;
    assert_eq!(resp.status().as_u16(), status, "{update}");
    resp.json().await.expect("error body")
}

fn assert_prepared(body: &Value) {
    assert_eq!(body["phase"], "prepare", "{body}");
    assert_eq!(body["status"], "completed", "{body}");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A second execute on an update that waits for its verdict is accepted with
/// the first answer and changes nothing: no second task (one finalize), the
/// status unchanged. Over the component and the node-level route.
#[tokio::test]
async fn repeated_execute_is_accepted_without_effect() {
    for node in [false, true] {
        let f = spawn(None, |_, b| b.members.lock().clear()).await;
        f.prepare(A, "u1").await;
        let update = update_path(node, A, "u1");
        let first = execute(&f, &update).await;
        let before = f.awaiting_verdict(A, "u1").await;

        let second = execute(&f, &update).await;
        assert_eq!(second, first);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.status(A, "u1").await, before);
        assert_eq!(f.finalizes(), [A]);
        // A fresh execute asks for members; a repeated one does not.
        assert_eq!(*f.a.members_asked.lock(), 1);
    }
}

/// The legacy tree keeps its 409 on a repeated execute.
#[cfg(feature = "legacy-tree")]
#[tokio::test]
async fn repeated_execute_stays_409_on_legacy_tree() {
    let f = spawn(None, |_, b| b.members.lock().clear()).await;
    f.prepare(A, "u1").await;
    let update = "/vehicle/v1/components/ecu_a/updates/u1";
    let resp = f
        .send(
            reqwest::Method::PUT,
            &format!("{update}/execute?x-ota-control=orchestrated"),
        )
        .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    f.awaiting_verdict(A, "u1").await;
    let err = execute_refused(&f, None, update, 409).await;
    assert_eq!(err["error_code"], "update-execution-in-progress", "{err}");
    assert_eq!(f.finalizes(), [A]);
    assert_eq!(*f.a.members_asked.lock(), 0);
}

/// Execute on `ecu_a`, whose backend names `ecu_b`, arms both: each reaches
/// awaiting-verdict, `ecu_b` finalized once and after `ecu_a`. A later
/// execute on `ecu_b` is accepted and changes nothing.
#[tokio::test]
async fn execute_arms_the_members() {
    for node in [false, true] {
        let f = spawn(None, no_setup).await;
        f.prepare(A, "ua").await;
        f.prepare(B, "ub").await;
        execute(&f, &update_path(node, A, "ua")).await;
        f.awaiting_verdict(A, "ua").await;
        let b_before = f.awaiting_verdict(B, "ub").await;
        assert_eq!(f.finalizes(), [A, B]);
        // The member's own members are not asked.
        assert_eq!(*f.b.members_asked.lock(), 0);

        execute(&f, &update_path(node, B, "ub")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.status(B, "ub").await, b_before);
        assert_eq!(f.finalizes(), [A, B]);
    }
}

/// The backend says the transaction cannot be armed: 409
/// `precondition-not-fulfilled` with its message, nothing changed.
#[tokio::test]
async fn busy_transaction_is_refused() {
    for node in [false, true] {
        let f = spawn(None, |id, b| {
            if id == A {
                *b.members_busy.lock() = Some("b: not prepared".into());
            }
        })
        .await;
        f.prepare(A, "ua").await;
        let err = execute_refused(&f, None, &update_path(node, A, "ua"), 409).await;
        assert_eq!(err["error_code"], "precondition-not-fulfilled", "{err}");
        assert_eq!(err["message"], "b: not prepared", "{err}");
        assert_prepared(&f.status(A, "ua").await);
        assert!(f.finalizes().is_empty());
    }
}

/// The client's scope must cover every member: 403 naming the member,
/// nothing changed; with scope for both, or the wildcard, accepted.
#[tokio::test]
async fn member_scope_is_checked() {
    for node in [false, true] {
        let f = spawn(Some("token-all"), no_setup).await;
        f.prepare(A, "ua").await;
        f.prepare(B, "ub").await;
        let update = update_path(node, A, "ua");
        let err = execute_refused(&f, Some("token-a"), &update, 403).await;
        assert_eq!(err["error_code"], "insufficient-access-rights", "{err}");
        assert!(
            err["message"].as_str().unwrap().contains("'ecu_b'"),
            "{err}"
        );
        assert_prepared(&f.status(A, "ua").await);
        assert_prepared(&f.status(B, "ub").await);
        assert!(f.finalizes().is_empty());

        execute_as(&f, Some("token-ab"), &update).await;
        f.awaiting_verdict(A, "ua").await;
        f.awaiting_verdict(B, "ub").await;
    }
    for node in [false, true] {
        let f = spawn(Some("token-all"), no_setup).await;
        f.prepare(A, "ua").await;
        f.prepare(B, "ub").await;
        execute(&f, &update_path(node, A, "ua")).await;
        f.awaiting_verdict(A, "ua").await;
        f.awaiting_verdict(B, "ub").await;
    }
}

/// The initiator's finalize fails: it reads execute/failed and the member
/// stays prepared, never finalized.
#[tokio::test]
async fn failed_finalize_leaves_members_prepared() {
    let f = spawn(None, |id, b| {
        if id == A {
            *b.fail_finalize.lock() = true;
        }
    })
    .await;
    f.prepare(A, "ua").await;
    f.prepare(B, "ub").await;
    execute(&f, &update_path(false, A, "ua")).await;
    let body = f.poll_until(A, "ua", |b| b["status"] == "failed").await;
    assert_eq!(body["phase"], "execute", "{body}");
    assert_eq!(body["error"]["error_code"], "update-execution-failed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_prepared(&f.status(B, "ub").await);
    assert_eq!(f.finalizes(), [A]);
}

/// Refused with 409 `precondition-not-fulfilled` naming `ecu_b`, nothing
/// changed: `ecu_a` stays prepared and nothing is finalized.
async fn assert_member_refused(f: &Fixture, node: bool, why: &str) {
    let err = execute_refused(f, None, &update_path(node, A, "ua"), 409).await;
    assert_eq!(err["error_code"], "precondition-not-fulfilled", "{err}");
    assert_eq!(
        err["message"],
        format!("execute refused: ecu_b {why}"),
        "{err}"
    );
    assert_prepared(&f.status(A, "ua").await);
    assert!(f.finalizes().is_empty());
}

/// A member whose update is uploaded but not prepared (prepare/pending) is
/// not PREPARED: the execute is refused and arms nothing.
#[tokio::test]
async fn unprepared_member_is_refused() {
    for node in [false, true] {
        let f = spawn(None, no_setup).await;
        f.prepare(A, "ua").await;
        f.upload(B, "ub").await;
        assert_member_refused(&f, node, "has no prepared update").await;
        assert_eq!(f.status(B, "ub").await["phase"], "prepare");
        assert_eq!(f.status(B, "ub").await["status"], "pending");
    }
}

/// A member without any update is refused the same way.
#[tokio::test]
async fn member_without_update_is_refused() {
    let f = spawn(None, no_setup).await;
    f.prepare(A, "ua").await;
    assert_member_refused(&f, false, "has no prepared update").await;
}

/// A member with two updates to execute is refused: which one would arm is
/// not decided.
#[tokio::test]
async fn member_with_several_updates_is_refused() {
    let f = spawn(None, no_setup).await;
    f.prepare(A, "ua").await;
    f.prepare(B, "ub1").await;
    f.prepare(B, "ub2").await;
    assert_member_refused(&f, false, "has several updates to execute").await;
}

/// Scope is checked before the members' update state: a client without
/// scope over an unprepared member gets 403, not the member's state.
#[tokio::test]
async fn member_scope_comes_before_its_state() {
    let f = spawn(Some("token-all"), no_setup).await;
    f.prepare(A, "ua").await;
    let update = update_path(false, A, "ua");
    let err = execute_refused(&f, Some("token-a"), &update, 403).await;
    assert_eq!(err["error_code"], "insufficient-access-rights", "{err}");
    let err = execute_refused(&f, Some("token-ab"), &update, 409).await;
    assert_eq!(err["error_code"], "precondition-not-fulfilled", "{err}");
    assert_prepared(&f.status(A, "ua").await);
    assert!(f.finalizes().is_empty());
}

/// The legacy tree does not consult members: an unprepared member does not
/// refuse its execute.
#[cfg(feature = "legacy-tree")]
#[tokio::test]
async fn legacy_tree_ignores_unprepared_member() {
    let f = spawn(None, no_setup).await;
    f.prepare(A, "ua").await;
    f.upload(B, "ub").await;
    let resp = f
        .send(
            reqwest::Method::PUT,
            "/vehicle/v1/components/ecu_a/updates/ua/execute?x-ota-control=orchestrated",
        )
        .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    f.awaiting_verdict(A, "ua").await;
    assert_eq!(f.finalizes(), [A]);
    assert_eq!(*f.a.members_asked.lock(), 0);
}

/// Singleshot has no node transaction: a singleshot initiator does not ask
/// for members, a singleshot member is not armed.
#[tokio::test]
async fn singleshot_takes_no_part() {
    let f = spawn(None, |id, b| {
        if id == A {
            b.shape = "singleshot";
        }
    })
    .await;
    f.prepare(A, "ua").await;
    f.prepare(B, "ub").await;
    execute(&f, &update_path(false, A, "ua")).await;
    let body = f.poll_until(A, "ua", |b| b["status"] == "completed").await;
    assert_eq!(body["phase"], "execute", "{body}");
    assert_eq!(*f.a.members_asked.lock(), 0);
    assert_prepared(&f.status(B, "ub").await);
    assert_eq!(f.finalizes(), [A]);

    let f = spawn(None, |id, b| {
        if id == B {
            b.shape = "singleshot";
        }
    })
    .await;
    f.prepare(A, "ua").await;
    f.prepare(B, "ub").await;
    execute(&f, &update_path(false, A, "ua")).await;
    f.awaiting_verdict(A, "ua").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_prepared(&f.status(B, "ub").await);
    assert_eq!(f.finalizes(), [A]);
    assert_eq!(*f.b.members_asked.lock(), 0);
}

/// A singleshot member is exempt from the prepared check even without an
/// update: the execute proceeds and the member is not started.
#[tokio::test]
async fn singleshot_member_without_update_takes_no_part() {
    let f = spawn(None, |id, b| {
        if id == B {
            b.shape = "singleshot";
        }
    })
    .await;
    f.prepare(A, "ua").await;
    execute(&f, &update_path(false, A, "ua")).await;
    f.awaiting_verdict(A, "ua").await;
    assert_eq!(f.finalizes(), [A]);
}

/// `AppState::execute_prepared` starts the component's prepared update as a
/// `/v1` execute would, members included, and returns its id; again on the
/// same update it is accepted without effect; with none it is `NotFound`.
#[tokio::test]
async fn execute_prepared_starts_the_prepared_update() {
    let f = spawn(None, no_setup).await;
    match f.state.execute_prepared(A).await {
        Err(ApiError::NotFound(_)) => {}
        other => panic!("expected NotFound, got {other:?}"),
    }
    f.prepare(A, "ua").await;
    f.prepare(B, "ub").await;
    assert_eq!(f.state.execute_prepared(A).await.unwrap(), "ua");
    f.awaiting_verdict(A, "ua").await;
    f.awaiting_verdict(B, "ub").await;
    assert_eq!(f.state.execute_prepared(B).await.unwrap(), "ub");
    assert_eq!(f.finalizes(), [A, B]);
    assert!(matches!(
        f.state.execute_prepared("nope").await,
        Err(ApiError::NotFound(_))
    ));
}

/// `AppState::execute_prepared` gets the route's refusal of an unprepared
/// member: `Conflict`, nothing changed.
#[tokio::test]
async fn execute_prepared_refuses_unprepared_member() {
    let f = spawn(None, no_setup).await;
    f.prepare(A, "ua").await;
    f.upload(B, "ub").await;
    match f.state.execute_prepared(A).await {
        Err(ApiError::Conflict(msg)) => assert!(msg.contains("ecu_b"), "{msg}"),
        other => panic!("expected Conflict, got {other:?}"),
    }
    assert_prepared(&f.status(A, "ua").await);
    assert!(f.finalizes().is_empty());
}
