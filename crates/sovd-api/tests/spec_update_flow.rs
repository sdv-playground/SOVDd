//! Phase A tests for the ISO 17978-3 §7.18 spec verbs on /updates.
//!
//! Covers PUT /prepare → /execute → GET /status round-trip for both
//! singleshot and banked backends, the auto-complete behaviour without
//! orchestrated mode (Phase A scope), and the deprecation header on
//! the retired /executions wire.
//!
//! tasks/spec-aligned-updates-wire.md UPDATE-WIRE-001 — Phase A.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use sovd_api::state::{Status as UpdateStatus, UpdateKey, UpdateState};
use sovd_api::{
    create_router, AccessRequest, AppState, AuthError, Authorizer, ClientContext, Tree,
};
use sovd_client::testing::TestServer;
use sovd_core::{
    BackendError, BackendResult, Capabilities, DataValue, DiagnosticBackend, EntityInfo,
    FaultFilter, FaultsResult, FlashProgress, FlashState as CoreFlashState, FlashStatus, HeldPart,
    HeldState, HeldUpdate, OperationExecution, OperationInfo, PackageStream, ParameterInfo,
    VerdictScope,
};

// ---------------------------------------------------------------------------
// Mock backend with enough surface area to drive the /updates wire
// ---------------------------------------------------------------------------

struct MockShape {
    shape: &'static str,
}

#[derive(Default)]
struct AsyncGate {
    enabled: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl AsyncGate {
    async fn wait_if_enabled(&self) {
        if self.enabled.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }

    /// Wait until a request has reached the gate; a bounded wait that fails
    /// with a message rather than hanging the run.
    async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
            .await
            .expect("no request reached the gate within 10 s");
    }
}

struct MockBackend {
    info: EntityInfo,
    capabilities: Capabilities,
    shape: MockShape,
    /// monotonic counter for file_id allocation
    next_id: Mutex<u64>,
    /// transfer_id allocated by start_flash
    transfer_id: Mutex<Option<String>>,
    /// VmBackend-style flash transfer state
    flash_state: Mutex<CoreFlashState>,
    /// Toggle to make verify_part fail (for the failure-path test)
    fail_verify: Mutex<bool>,
    activation_query_error: AtomicBool,
    start_flash_calls: AtomicU64,
    fail_start_flash_call: AtomicU64,
    start_flash_gate: AsyncGate,
    receive_package_gate: AsyncGate,
    verify_part_gate: AsyncGate,
    flash_status_gate: AsyncGate,
    activation_query_gate: AsyncGate,
    abort_flash_gate: AsyncGate,
    /// Hook calls in arrival order: `note:<id>`, `start_flash`, `part:<id>`,
    /// and the execute-phase calls (`finalize_flash`, `validate`, `activate`,
    /// `commit_flash`).
    hook_log: Mutex<Vec<String>>,
    /// What `note_update_id` answers: 0 = Ok, 1 = Busy, 2 = NotSupported.
    note_update_id_mode: AtomicU64,
    /// What `held_updates` answers.
    held: Mutex<Vec<HeldUpdate>>,
    /// Make `held_updates` fail with a transport error.
    held_error: AtomicBool,
    /// The bytes received per file_id, for `read_part`.
    received: Mutex<HashMap<String, Vec<u8>>>,
    /// Make `read_part` answer as a backend that cannot read parts back.
    read_part_unsupported: AtomicBool,
    /// Report this backend's updates as members of a node transaction
    /// (`VerdictScope::Node`).
    node_scope: AtomicBool,
    /// When set, `get_activation_state` reports `RequiresEcuReset` until
    /// `activate` has run, and this kind with state `Activated` after it.
    reset_kind_after_activate: Mutex<Option<sovd_core::ResetKind>>,
    /// Make `get_activation_state` fail once `activate` has run.
    activation_query_error_after_activate: AtomicBool,
    /// Optional gateway-style child sub-entity (drives the C-073
    /// gateway-child subscription-resource path).
    child: Option<Arc<MockBackend>>,
    /// Kept-alive broadcast sender so `subscribe_data` can hand out a live
    /// (idle) receiver — the C-070 SSE-header test never needs an event,
    /// only the response headers.
    data_tx: tokio::sync::broadcast::Sender<sovd_core::DataPoint>,
}

impl MockBackend {
    fn new(id: &str, shape: &'static str) -> Self {
        Self::with_child(id, shape, None)
    }

    fn with_child(id: &str, shape: &'static str, child: Option<Arc<MockBackend>>) -> Self {
        Self {
            info: EntityInfo {
                id: id.into(),
                name: format!("{id} mock"),
                entity_type: "ecu".into(),
                description: Some(format!("{shape} mock for spec-update tests")),
                href: format!("/vehicle/v1/components/{id}"),
                status: Some("online".into()),
            },
            capabilities: Capabilities {
                software_update: true,
                ..Default::default()
            },
            shape: MockShape { shape },
            next_id: Mutex::new(0),
            transfer_id: Mutex::new(None),
            flash_state: Mutex::new(CoreFlashState::Transferring),
            fail_verify: Mutex::new(false),
            activation_query_error: AtomicBool::new(false),
            start_flash_calls: AtomicU64::new(0),
            fail_start_flash_call: AtomicU64::new(0),
            start_flash_gate: AsyncGate::default(),
            receive_package_gate: AsyncGate::default(),
            verify_part_gate: AsyncGate::default(),
            flash_status_gate: AsyncGate::default(),
            activation_query_gate: AsyncGate::default(),
            abort_flash_gate: AsyncGate::default(),
            hook_log: Mutex::new(Vec::new()),
            note_update_id_mode: AtomicU64::new(0),
            held: Mutex::new(Vec::new()),
            held_error: AtomicBool::new(false),
            received: Mutex::new(HashMap::new()),
            read_part_unsupported: AtomicBool::new(false),
            node_scope: AtomicBool::new(false),
            reset_kind_after_activate: Mutex::new(None),
            activation_query_error_after_activate: AtomicBool::new(false),
            child,
            data_tx: tokio::sync::broadcast::channel(16).0,
        }
    }
}

#[async_trait::async_trait]
impl DiagnosticBackend for MockBackend {
    fn entity_info(&self) -> &EntityInfo {
        &self.info
    }
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    fn update_shape(&self) -> &'static str {
        self.shape.shape
    }
    fn verdict_scope(&self) -> VerdictScope {
        if self.node_scope.load(Ordering::SeqCst) {
            VerdictScope::Node
        } else {
            VerdictScope::Update
        }
    }

    async fn list_parameters(&self) -> BackendResult<Vec<ParameterInfo>> {
        // One GET-able parameter so the C-073 subscription-resource
        // validation has something to resolve against (mirrors a real
        // backend exposing at least one data parameter).
        Ok(vec![ParameterInfo {
            id: "coolant_temp".into(),
            name: "Coolant temperature".into(),
            description: None,
            unit: Some("degC".into()),
            data_type: Some("uint8".into()),
            read_only: true,
            href: format!("/vehicle/v1/components/{}/data/coolant_temp", self.info.id),
            did: None,
            category: Some(sovd_core::DataCategory::CurrentData),
        }])
    }
    async fn read_data(&self, ids: &[String]) -> BackendResult<Vec<DataValue>> {
        // Echo back any id we "know" so the C-073 read-probe fallback can
        // confirm GET-ability; unknown ids resolve to an empty vec.
        Ok(ids
            .iter()
            .filter(|id| id.as_str() == "coolant_temp")
            .map(|id| DataValue::new(id.clone(), "Coolant temperature", serde_json::json!(42)))
            .collect())
    }

    async fn list_sub_entities(&self) -> BackendResult<Vec<EntityInfo>> {
        // Expose a single gateway-style child so the C-073 gateway-child
        // path (`child/param`) can resolve via get_sub_entity.
        Ok(self.child.iter().map(|c| c.entity_info().clone()).collect())
    }

    async fn get_sub_entity(&self, id: &str) -> BackendResult<Arc<dyn DiagnosticBackend>> {
        match &self.child {
            Some(child) if child.info.id == id => Ok(child.clone() as Arc<dyn DiagnosticBackend>),
            _ => Err(BackendError::EntityNotFound(id.into())),
        }
    }

    async fn subscribe_data(
        &self,
        _param_ids: &[String],
        _rate_hz: u32,
    ) -> BackendResult<tokio::sync::broadcast::Receiver<sovd_core::DataPoint>> {
        // Live but idle receiver — enough for the C-070 SSE-header assertion.
        Ok(self.data_tx.subscribe())
    }
    async fn get_faults(&self, _: Option<&FaultFilter>) -> BackendResult<FaultsResult> {
        Ok(FaultsResult {
            faults: Vec::new(),
            status_availability_mask: None,
        })
    }
    async fn list_operations(&self) -> BackendResult<Vec<OperationInfo>> {
        Ok(Vec::new())
    }
    async fn start_operation(&self, op_id: &str, _: &[u8]) -> BackendResult<OperationExecution> {
        Err(BackendError::OperationNotFound(op_id.into()))
    }

    async fn note_update_id(&self, update_id: &str) -> BackendResult<()> {
        self.hook_log.lock().push(format!("note:{update_id}"));
        match self.note_update_id_mode.load(Ordering::SeqCst) {
            1 => Err(BackendError::Busy("id refused".into())),
            2 => Err(BackendError::NotSupported("note_update_id".into())),
            _ => Ok(()),
        }
    }

    async fn receive_package_part(
        &self,
        part_id: &str,
        stream: PackageStream,
        content_length: Option<u64>,
    ) -> BackendResult<String> {
        self.hook_log.lock().push(format!("part:{part_id}"));
        self.receive_package_stream(stream, content_length).await
    }

    async fn receive_package_stream(
        &self,
        mut stream: PackageStream,
        _content_length: Option<u64>,
    ) -> BackendResult<String> {
        use futures::StreamExt;
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| BackendError::Internal(format!("stream: {e}")))?;
            buf.extend_from_slice(&bytes);
        }
        self.receive_package_gate.wait_if_enabled().await;
        let mut counter = self.next_id.lock();
        *counter += 1;
        let id = format!("pkg-{}", *counter);
        self.received.lock().insert(id.clone(), buf);
        // Pretend the manifest is at AwaitingActivation after streaming.
        *self.flash_state.lock() = CoreFlashState::AwaitingActivation;
        Ok(id)
    }

    async fn read_part(&self, file_id: &str) -> BackendResult<PackageStream> {
        if self.read_part_unsupported.load(Ordering::SeqCst) {
            return Err(BackendError::NotSupported("read_part".into()));
        }
        let bytes = self
            .received
            .lock()
            .get(file_id)
            .cloned()
            .ok_or_else(|| BackendError::EntityNotFound(file_id.into()))?;
        // Two chunks, so the response is streamed rather than one buffer.
        let (a, b) = bytes.split_at(bytes.len() / 2);
        let chunks = [a.to_vec(), b.to_vec()].map(|c| Ok(axum::body::Bytes::from(c)));
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn verify_part(&self, file_id: &str, expected_sha256: &str) -> BackendResult<()> {
        self.verify_part_gate.wait_if_enabled().await;
        if *self.fail_verify.lock() {
            return Err(BackendError::InvalidRequest(format!(
                "verify_part forced failure for file_id {file_id} expected {expected_sha256}"
            )));
        }
        Ok(())
    }

    async fn start_flash(&self) -> BackendResult<String> {
        let call = self.start_flash_calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.hook_log.lock().push("start_flash".into());
        self.start_flash_gate.wait_if_enabled().await;
        if self.fail_start_flash_call.load(Ordering::SeqCst) == call {
            return Err(BackendError::Internal(format!(
                "forced start_flash failure on call {call}"
            )));
        }
        let mut counter = self.next_id.lock();
        *counter += 1;
        let tid = format!("xfer-{}", *counter);
        *self.transfer_id.lock() = Some(tid.clone());
        *self.flash_state.lock() = CoreFlashState::Transferring;
        Ok(tid)
    }

    async fn get_flash_status(&self, transfer_id: &str) -> BackendResult<FlashStatus> {
        self.flash_status_gate.wait_if_enabled().await;
        Ok(FlashStatus {
            transfer_id: transfer_id.to_string(),
            package_id: "pkg".into(),
            state: *self.flash_state.lock(),
            progress: Some(FlashProgress {
                bytes_transferred: 100,
                bytes_total: 100,
                blocks_transferred: 1,
                blocks_total: 1,
                percent: 100.0,
            }),
            error: None,
        })
    }

    async fn get_activation_state(&self) -> BackendResult<sovd_core::ActivationState> {
        self.activation_query_gate.wait_if_enabled().await;
        if self.activation_query_error.load(Ordering::SeqCst) {
            return Err(BackendError::Internal(
                "forced activation-state query failure".into(),
            ));
        }
        let activated = self.hook_log.lock().iter().any(|h| h == "activate");
        if activated
            && self
                .activation_query_error_after_activate
                .load(Ordering::SeqCst)
        {
            return Err(BackendError::Internal(
                "forced activation-state query failure after activate".into(),
            ));
        }
        if let Some(after) = *self.reset_kind_after_activate.lock() {
            let (state, reset_kind) = if activated {
                (CoreFlashState::Activated, after)
            } else {
                (
                    *self.flash_state.lock(),
                    sovd_core::ResetKind::RequiresEcuReset,
                )
            };
            return Ok(sovd_core::ActivationState {
                supports_rollback: self.shape.shape == "banked",
                state,
                active_version: None,
                previous_version: None,
                reset_kind,
            });
        }
        Ok(sovd_core::ActivationState {
            supports_rollback: self.shape.shape == "banked",
            state: *self.flash_state.lock(),
            active_version: None,
            previous_version: None,
            reset_kind: sovd_core::ResetKind::Local,
        })
    }

    async fn finalize_flash(&self) -> BackendResult<()> {
        self.hook_log.lock().push("finalize_flash".into());
        let mut state = self.flash_state.lock();
        *state = if self.shape.shape == "singleshot" {
            CoreFlashState::Activated
        } else {
            CoreFlashState::AwaitingReboot
        };
        Ok(())
    }

    async fn validate(&self) -> BackendResult<()> {
        self.hook_log.lock().push("validate".into());
        let mut state = self.flash_state.lock();
        if matches!(
            *state,
            CoreFlashState::AwaitingActivation
                | CoreFlashState::Validated
                | CoreFlashState::AwaitingReboot
        ) {
            *state = CoreFlashState::Validated;
            Ok(())
        } else {
            Err(BackendError::InvalidRequest(format!(
                "validate from {:?}",
                *state
            )))
        }
    }

    async fn activate(&self) -> BackendResult<()> {
        self.hook_log.lock().push("activate".into());
        let mut state = self.flash_state.lock();
        if *state == CoreFlashState::Validated {
            *state = if self.shape.shape == "singleshot" {
                CoreFlashState::Activated
            } else {
                CoreFlashState::AwaitingReboot
            };
            Ok(())
        } else {
            Err(BackendError::InvalidRequest(format!(
                "activate from {:?}",
                *state
            )))
        }
    }

    async fn commit_flash(&self) -> BackendResult<()> {
        self.hook_log.lock().push("commit_flash".into());
        *self.flash_state.lock() = CoreFlashState::Committed;
        Ok(())
    }

    async fn rollback_flash(&self) -> BackendResult<()> {
        *self.flash_state.lock() = CoreFlashState::RolledBack;
        Ok(())
    }

    async fn abort_flash(&self, _transfer_id: &str) -> BackendResult<()> {
        self.abort_flash_gate.wait_if_enabled().await;
        Ok(())
    }

    async fn held_updates(&self) -> BackendResult<Vec<HeldUpdate>> {
        if self.held_error.load(Ordering::SeqCst) {
            return Err(BackendError::Transport("executor unreachable".into()));
        }
        Ok(self.held.lock().clone())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn spawn_with(shape: &'static str) -> (TestServer, Arc<MockBackend>) {
    let (server, backend, _) = spawn_with_state(shape).await;
    (server, backend)
}

async fn spawn_with_state(shape: &'static str) -> (TestServer, Arc<MockBackend>, AppState) {
    let backend = Arc::new(MockBackend::new("dev1", shape));
    let mut backends = HashMap::new();
    backends.insert(
        "dev1".to_string(),
        backend.clone() as Arc<dyn DiagnosticBackend>,
    );
    let state = AppState::new(backends);
    let server = TestServer::start(create_router(state.clone()))
        .await
        .expect("test server");
    (server, backend, state)
}

async fn spawn_two_components() -> (TestServer, Arc<MockBackend>) {
    let mut backends = HashMap::new();
    let dev1 = Arc::new(MockBackend::new("dev1", "banked"));
    let dev2 = Arc::new(MockBackend::new("dev2", "banked"));
    backends.insert(
        "dev1".to_string(),
        dev1.clone() as Arc<dyn DiagnosticBackend>,
    );
    backends.insert("dev2".to_string(), dev2 as Arc<dyn DiagnosticBackend>);
    let server = TestServer::start(create_router(AppState::new(backends)))
        .await
        .expect("test server");
    (server, dev1)
}

/// Spawn a server whose `dev1` backend has a gateway-style child
/// sub-entity `childecu` — used by the C-073 gateway-child test.
async fn spawn_with_child() -> TestServer {
    let child = Arc::new(MockBackend::new("childecu", "singleshot"));
    let backend = Arc::new(MockBackend::with_child("dev1", "singleshot", Some(child)));
    let mut backends = HashMap::new();
    backends.insert("dev1".to_string(), backend as Arc<dyn DiagnosticBackend>);
    let state = AppState::new(backends);
    let router = create_router(state);
    TestServer::start(router).await.expect("test server")
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

/// `dev1`'s URL under `tree`.
fn comp(tree: Tree) -> String {
    tree.component("dev1")
}

/// The URL of update `id` on `dev1` under `tree` (`id` as it appears in a path).
fn update_at(tree: Tree, id: &str) -> String {
    format!("{}/updates/{id}", comp(tree))
}

/// The same update in the node-level collection under `tree`.
fn node_update_at(tree: Tree, id: &str) -> String {
    format!("{}/updates/{id}", tree.server())
}

async fn open_update(server: &TestServer, tree: Tree) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = format!("update-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let url = format!("{}{}/updates", server.base_url(), comp(tree));
    let resp = http()
        .post(url)
        .json(&serde_json::json!({ "id": id }))
        .send()
        .await
        .expect("open_update");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
    let body: Value = resp.json().await.unwrap();
    body["update_id"].as_str().unwrap().to_string()
}

/// Upload a part the way the tree's documented upload goes: `POST
/// {update}/bulk-data` with `Content-Disposition` on `/v1`; the legacy tree's
/// `PUT {update}/bulk-data/{part}`.
async fn upload_part(server: &TestServer, tree: Tree, update_id: &str, part_id: &str, data: &[u8]) {
    let collection = format!(
        "{}{}/bulk-data",
        server.base_url(),
        update_at(tree, update_id)
    );
    let req = match tree {
        Tree::V1 => http().post(collection).header(
            "content-disposition",
            format!(r#"form-data; name="{part_id}"; filename="{part_id}""#),
        ),
        #[cfg(feature = "legacy-tree")]
        // Percent-encode part_id since SUIT URIs contain '#' which is the
        // URL fragment delimiter; matches the sovd-client behaviour.
        Tree::Legacy => http().put(format!("{collection}/{}", part_id.replace('#', "%23"))),
    };
    let resp = req
        .header("content-type", "application/octet-stream")
        .body(data.to_vec())
        .send()
        .await
        .expect("upload");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::CREATED,
        "{tree:?}: upload {part_id}"
    );
}

async fn put(server: &TestServer, path: &str) -> reqwest::Response {
    let url = format!("{}{}", server.base_url(), path);
    http().put(url).send().await.expect("put")
}

async fn get_status(server: &TestServer, tree: Tree, update_id: &str) -> Value {
    let url = format!("{}{}/status", server.base_url(), update_at(tree, update_id));
    let resp = http().get(url).send().await.expect("status");
    assert_eq!(resp.status(), reqwest::StatusCode::OK, "{tree:?}");
    resp.json().await.unwrap()
}

async fn poll_terminal(server: &TestServer, tree: Tree, update_id: &str) -> Value {
    for _ in 0..200 {
        let body = get_status(server, tree, update_id).await;
        match body["status"].as_str() {
            Some("completed") | Some("failed") => return body,
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    panic!("{tree:?}: status of {update_id} never reached terminal");
}

/// Poll until `done` holds for the status body; a bounded wait that fails
/// with the last body.
async fn poll_until(
    server: &TestServer,
    tree: Tree,
    update_id: &str,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let mut body = Value::Null;
    for _ in 0..200 {
        body = get_status(server, tree, update_id).await;
        if done(&body) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{tree:?}: {update_id} never reached {what}; last status {body}");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

async fn prepare(server: &TestServer, tree: Tree, id: &str) -> Value {
    let resp = put(server, &format!("{}/prepare", update_at(tree, id))).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
    poll_terminal(server, tree, id).await
}

#[tokio::test]
async fn singleshot_prepare_execute_round_trip() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"hsm-manifest-bytes").await;

        let resp = put(&server, &format!("{}/prepare", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.ends_with("/status"), "{tree:?}: {location}");
        assert_eq!(
            location,
            format!("{}/status", update_at(tree, &id)),
            "{tree:?}: Location carries the tree's base"
        );

        let prepared = poll_terminal(&server, tree, &id).await;
        assert_eq!(prepared["phase"], "prepare", "{tree:?}");
        assert_eq!(prepared["status"], "completed", "{tree:?}");

        let resp = put(&server, &format!("{}/execute", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");

        let executed = poll_terminal(&server, tree, &id).await;
        assert_eq!(executed["phase"], "execute", "{tree:?}");
        assert_eq!(executed["status"], "completed", "{tree:?}");
        assert!(executed.get("error").is_none(), "{tree:?}");
    }
}

#[tokio::test]
async fn banked_prepare_execute_round_trip() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked-manifest").await;
        upload_part(&server, tree, &id, "#kernel", b"\xCAfake-kernel").await;

        let prepared = prepare(&server, tree, &id).await;
        assert_eq!(prepared["phase"], "prepare", "{tree:?}");
        assert_eq!(prepared["status"], "completed", "{tree:?}");

        let resp = put(&server, &format!("{}/execute", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        match tree {
            // Every `/v1` execute is orchestrated: the update waits for the
            // tester's verdict.
            Tree::V1 => {
                let body = wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
                assert_eq!(body["phase"], "execute", "{tree:?}");
                assert_eq!(body["status"], "inProgress", "{tree:?}");
                *backend.flash_state.lock() = CoreFlashState::Activated;
                let resp = put(
                    &server,
                    &format!("{}/x-update-commit", update_at(tree, &id)),
                )
                .await;
                assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
                let executed = poll_terminal(&server, tree, &id).await;
                assert_eq!(executed["status"], "completed", "{tree:?}");
            }
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => {
                let executed = poll_terminal(&server, tree, &id).await;
                assert_eq!(executed["phase"], "execute", "{tree:?}");
                assert_eq!(executed["status"], "completed", "{tree:?}");
            }
        }
    }
}

#[tokio::test]
async fn prepare_failure_surfaces_in_status() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        *backend.fail_verify.lock() = true;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"will-fail").await;

        let failed = prepare(&server, tree, &id).await;
        assert_eq!(failed["phase"], "prepare", "{tree:?}");
        assert_eq!(failed["status"], "failed", "{tree:?}");
        assert_eq!(failed["x-update"]["state"], "FAILED", "{tree:?}");
        let err = &failed["error"];
        assert_eq!(err["error_code"], "update-preparation-failed", "{tree:?}");
        assert!(
            err["message"].as_str().unwrap().contains("forced failure"),
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn execute_requires_prepare_completed() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"x").await;
        let resp = put(&server, &format!("{}/execute", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
    }
}

#[tokio::test]
async fn status_body_shape_matches_table_270() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        let body = get_status(&server, tree, &id).await;
        assert!(
            body.get("phase").is_some(),
            "{tree:?}: Table 270 phase field"
        );
        assert!(
            body.get("status").is_some(),
            "{tree:?}: Table 270 status field"
        );
        // Default state: prepare phase, pending status.
        assert_eq!(body["phase"], "prepare", "{tree:?}");
        assert_eq!(body["status"], "pending", "{tree:?}");
        // error only when status=failed
        assert!(body.get("error").is_none(), "{tree:?}");
    }
}

// ---------------------------------------------------------------------------
// Phase B — orchestrated extension
// ---------------------------------------------------------------------------

async fn prepare_and_orchestrated_execute(server: &TestServer, tree: Tree, id: &str) {
    let prepared = prepare(server, tree, id).await;
    assert_eq!(prepared["status"], "completed", "{tree:?}");
    let resp = put(
        server,
        &format!("{}/execute?x-ota-control=orchestrated", update_at(tree, id)),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
}

async fn wait_for_substate(server: &TestServer, tree: Tree, id: &str, want: &str) -> Value {
    poll_until(server, tree, id, &format!("substate {want}"), |body| {
        body.get("x-ota-substate")
            .and_then(Value::as_str)
            .map(|s| s == want)
            .unwrap_or(false)
    })
    .await
}

#[tokio::test]
async fn orchestrated_banked_commit_requires_post_reboot_activation() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;

        let body = wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
        assert_eq!(body["phase"], "execute", "{tree:?}");
        assert_eq!(body["status"], "inProgress", "{tree:?}");

        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::AwaitingReboot,
            "{tree:?}"
        );
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["status"], "inProgress", "{tree:?}");
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");

        *backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");

        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["phase"], "execute", "{tree:?}");
        assert_eq!(final_body["status"], "completed", "{tree:?}");
        assert!(final_body.get("error").is_none(), "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::Committed,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn orchestrated_banked_rollback_round_trip() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::AwaitingReboot,
            "{tree:?}"
        );

        let resp = put(&server, &format!("{}/x-ota-rollback", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");

        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["status"], "failed", "{tree:?}");
        assert_eq!(
            final_body["error"]["error_code"], "x-ota-verdict-rollback",
            "{tree:?}: rollback should attribute the failure to the orchestrator's verdict"
        );
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::RolledBack,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn orchestrated_banked_commit_rejects_verifying_without_consuming_verdict() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;

        *backend.flash_state.lock() = CoreFlashState::Verifying;
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::Verifying,
            "{tree:?}"
        );
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");

        let resp = put(&server, &format!("{}/x-ota-rollback", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        assert_eq!(
            poll_terminal(&server, tree, &id).await["status"],
            "failed",
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn orchestrated_banked_commit_propagates_activation_query_error() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;

        backend.activation_query_error.store(true, Ordering::SeqCst);
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "{tree:?}"
        );
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["status"], "inProgress", "{tree:?}");
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");

        backend
            .activation_query_error
            .store(false, Ordering::SeqCst);
        *backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        assert_eq!(
            poll_terminal(&server, tree, &id).await["status"],
            "completed",
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn unknown_commit_id_returns_404_before_activation_query_error() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        backend.activation_query_error.store(true, Ordering::SeqCst);

        let resp = put(
            &server,
            &format!("{}/x-ota-commit", update_at(tree, "unknown")),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{tree:?}");
    }
}

#[tokio::test]
async fn opposing_verdicts_cannot_both_be_accepted() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
        *backend.flash_state.lock() = CoreFlashState::Activated;
        backend
            .activation_query_gate
            .enabled
            .store(true, Ordering::SeqCst);

        let commit = tokio::spawn({
            let url = format!("{}{}/x-ota-commit", server.base_url(), update_at(tree, &id));
            async move { http().put(url).send().await.expect("commit verdict") }
        });
        backend.activation_query_gate.wait_entered().await;

        let rollback = put(&server, &format!("{}/x-ota-rollback", update_at(tree, &id))).await;
        assert_eq!(rollback.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");

        backend
            .activation_query_gate
            .enabled
            .store(false, Ordering::SeqCst);
        backend.activation_query_gate.release.notify_one();
        assert_eq!(
            commit.await.expect("commit task").status(),
            reqwest::StatusCode::CONFLICT,
            "{tree:?}"
        );
        assert_eq!(
            poll_terminal(&server, tree, &id).await["status"],
            "failed",
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn orchestrated_banked_waits_for_verdict_without_time_limit() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;

        // No verdict posted: the update keeps waiting and nothing rolls back.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["status"], "inProgress", "{tree:?}");
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::AwaitingReboot,
            "{tree:?}"
        );

        *backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["status"], "completed", "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::Committed,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn x_ota_commit_rejected_when_not_awaiting_verdict() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"x").await;
        // No prepare/execute yet → entry is at prepare/pending.
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
    }
}

#[tokio::test]
async fn orchestrated_on_singleshot_falls_through_to_standard() {
    // Singleshot has no trial phase; the query parameter is silently
    // ignored and execute auto-completes.
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"hsm").await;
        prepare(&server, tree, &id).await;
        let resp = put(
            &server,
            &format!(
                "{}/execute?x-ota-control=orchestrated",
                update_at(tree, &id)
            ),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["status"], "completed", "{tree:?}");
        assert!(final_body.get("x-ota-substate").is_none(), "{tree:?}");
    }
}

#[tokio::test]
async fn discovery_endpoint_lists_vendor_extensions() {
    let (server, _backend) = spawn_with("singleshot").await;
    let url = format!("{}/.well-known/sovd-extensions", server.base_url());
    let resp = http().get(url).send().await.expect("discovery");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let exts = &body["extensions"];
    assert!(exts.get("x-ota-control").is_some());
    assert!(exts.get("x-ota-bulk-data").is_some());
    assert!(exts.get("x-update").is_some());
    let verbs = &exts["x-ota-control"]["verbs"];
    assert!(
        verbs
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("x-ota-commit")),
        "x-ota-commit verb should be advertised"
    );
}

// ---------------------------------------------------------------------------
// Phase C — FlashClient driving the spec wire end-to-end
// ---------------------------------------------------------------------------

/// A flash client on `dev1`, speaking `tree`'s dialect (`/v1` is discovered
/// from the server, as a client does).
async fn flash_client_for(server: &TestServer, tree: Tree) -> sovd_client::FlashClient {
    let cfg = sovd_client::flash::FlashConfig::builder(server.base_url())
        .component_id("dev1")
        // Tight polling so the test isn't dominated by sleeps.
        .flash_poll_ms(25)
        .build();
    let client = sovd_client::FlashClient::new(cfg).expect("flash client");
    match tree {
        Tree::V1 => client
            .with_dialect(sovd_client::Dialect::V1)
            .await
            .expect("v1 dialect"),
        #[cfg(feature = "legacy-tree")]
        Tree::Legacy => client,
    }
}

#[tokio::test]
async fn flash_client_drives_singleshot_via_prepare_execute() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let client = flash_client_for(&server, tree).await;
        client.open_update().await.expect("open_update");
        client
            .upload_part("manifest", b"hsm-bytes")
            .await
            .expect("upload_part");
        let prepared = client.prepare().await.expect("prepare");
        assert_eq!(prepared.status, "completed", "{tree:?}");
        let executed = client.execute(false).await.expect("execute");
        assert_eq!(executed.phase, "execute", "{tree:?}");
        assert_eq!(executed.status, "completed", "{tree:?}");
    }
}

#[tokio::test]
async fn flash_client_drives_banked_orchestrated_then_spec_commit() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let client = flash_client_for(&server, tree).await;
        client.open_update().await.expect("open_update");
        client
            .upload_part("manifest", b"banked")
            .await
            .expect("manifest");
        client
            .upload_part("#kernel", b"\xCAkern")
            .await
            .expect("payload");

        let prepared = client.prepare().await.expect("prepare");
        assert_eq!(prepared.status, "completed", "{tree:?}");

        let paused = client.execute(true).await.expect("execute(orchestrated)");
        assert_eq!(paused.phase, "execute", "{tree:?}");
        assert_eq!(paused.status, "inProgress", "{tree:?}");
        assert_eq!(
            paused.substate.as_deref(),
            Some("awaiting-verdict"),
            "{tree:?}"
        );

        *backend.flash_state.lock() = CoreFlashState::Activated;
        let committed = client.spec_commit().await.expect("spec_commit");
        assert_eq!(committed.status, "completed", "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::Committed,
            "{tree:?}"
        );
        assert!(
            client.current_update_id().await.is_none(),
            "{tree:?}: spec_commit should clear the local update_id"
        );
    }
}

#[tokio::test]
async fn flash_client_drives_banked_orchestrated_then_spec_rollback() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let client = flash_client_for(&server, tree).await;
        client.open_update().await.expect("open_update");
        client
            .upload_part("manifest", b"banked")
            .await
            .expect("manifest");
        client
            .upload_part("#kernel", b"\xCAkern")
            .await
            .expect("payload");
        client.prepare().await.expect("prepare");
        client.execute(true).await.expect("execute(orchestrated)");

        let rolled_back = client.spec_rollback().await.expect("spec_rollback");
        assert_eq!(rolled_back.status, "failed", "{tree:?}");
        assert_eq!(
            rolled_back.error.as_ref().unwrap().error_code,
            "x-ota-verdict-rollback",
            "{tree:?}"
        );
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::RolledBack,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn flash_client_drives_banked_x_update_verdicts() {
    for tree in Tree::ALL {
        for commit in [true, false] {
            let (server, backend) = spawn_with("banked").await;
            let client = flash_client_for(&server, tree).await;
            client.open_update().await.expect("open_update");
            client
                .upload_part("manifest", b"banked")
                .await
                .expect("manifest");
            client.prepare().await.expect("prepare");
            client.execute(true).await.expect("execute(orchestrated)");
            *backend.flash_state.lock() = CoreFlashState::Activated;
            if commit {
                let body = client.spec_x_update_commit().await.expect("commit");
                assert_eq!(body.status, "completed", "{tree:?}");
                assert_eq!(
                    *backend.flash_state.lock(),
                    CoreFlashState::Committed,
                    "{tree:?}"
                );
            } else {
                let body = client.spec_x_update_rollback().await.expect("rollback");
                assert_eq!(body.status, "failed", "{tree:?}");
                assert_eq!(
                    *backend.flash_state.lock(),
                    CoreFlashState::RolledBack,
                    "{tree:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn flash_client_automated_runs_prepare_then_execute() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let client = flash_client_for(&server, tree).await;
        client.open_update().await.expect("open_update");
        client.upload_part("manifest", b"x").await.expect("upload");

        let result = client.automated().await;
        match tree {
            // `/v1` has no automated chain: it gives no verdict.
            Tree::V1 => match result {
                Err(sovd_client::FlashError::Server { status, message }) => {
                    assert_eq!(status, 409, "{tree:?}");
                    assert!(
                        message.contains("update-automated-not-supported"),
                        "{tree:?}: {message}"
                    );
                }
                other => panic!("{tree:?}: expected a 409, got {other:?}"),
            },
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => {
                let final_status = result.expect("automated");
                assert_eq!(final_status.phase, "execute", "{tree:?}");
                assert_eq!(final_status.status, "completed", "{tree:?}");
            }
        }
    }
}

#[tokio::test]
async fn flash_client_propagates_prepare_failure() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        let client = flash_client_for(&server, tree).await;
        *backend.fail_verify.lock() = true;
        client.open_update().await.expect("open_update");
        client
            .upload_part("manifest", b"will-fail")
            .await
            .expect("upload");
        let prepared = client.prepare().await.expect("prepare polls to terminal");
        assert_eq!(prepared.status, "failed", "{tree:?}");
        assert_eq!(
            prepared.error.as_ref().unwrap().error_code,
            "update-preparation-failed",
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn flash_client_spec_status_carries_table_270_shape() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let client = flash_client_for(&server, tree).await;
        client.open_update().await.expect("open_update");
        let body = client.spec_status().await.expect("spec_status");
        assert_eq!(body.phase, "prepare", "{tree:?}");
        assert_eq!(body.status, "pending", "{tree:?}");
        assert!(body.error.is_none(), "{tree:?}");
        assert!(body.substate.is_none(), "{tree:?}");
    }
}

#[tokio::test]
async fn executions_wire_is_gone() {
    // The F.D8b vendor /executions{action} wire was retired in
    // Phase E along with all FlashClient deprecated methods.  POST
    // to that path now 404s; callers must use the spec verbs
    // (PUT /prepare, /execute, /x-ota-commit, /x-ota-rollback,
    // /x-ota-force-rollback).
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"m").await;
        let url = format!("{}{}/executions", server.base_url(), update_at(tree, &id));
        let resp = http()
            .post(url)
            .json(&serde_json::json!({"action": "verify"}))
            .send()
            .await
            .expect("post executions");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{tree:?}: POST /executions should 404 after Phase E retirement (axum strips the route)"
        );
    }
}

// ---------------------------------------------------------------------------
// C-063 — scoped online capability description ({path}/docs)
// ISO 17978-3 §6.3.3/7.5
// ---------------------------------------------------------------------------

/// HTTP GET helper for the docs tests.
async fn get_json(server: &TestServer, path: &str) -> (reqwest::StatusCode, Value) {
    let url = format!("{}{}", server.base_url(), path);
    let resp = http().get(url).send().await.expect("get");
    let status = resp.status();
    let body = resp.json().await.expect("json body");
    (status, body)
}

/// C-063: `GET {entity}/docs` returns 200 with an OpenAPI 3.1.0 doc whose
/// `paths` are scoped to that entity path, and is a strict subset of the
/// global `{base}/docs`.
#[tokio::test]
async fn scoped_docs_are_path_scoped_subset_of_global() {
    for tree in Tree::ALL {
        let base = tree.base();
        let (server, _backend) = spawn_with("singleshot").await;

        // Global doc — still 200 with every path (unchanged behaviour).
        let (g_status, global) = get_json(&server, &format!("{base}/docs")).await;
        assert_eq!(g_status, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(global["openapi"], "3.1.0", "{tree:?}");
        let global_paths = global["paths"].as_object().expect("global paths object");
        assert!(
            !global_paths.is_empty(),
            "{tree:?}: global doc must list paths"
        );

        // Scoped doc — note vtx_ecm is NOT a registered backend; scoping is
        // purely by path-template match, existence is not validated (C-063).
        let scope = format!("{base}/components/vtx_ecm");
        let (s_status, scoped) = get_json(&server, &format!("{scope}/docs")).await;
        assert_eq!(s_status, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(scoped["openapi"], "3.1.0", "{tree:?}");
        assert!(
            scoped["info"].get("x-sovd-version").is_some(),
            "{tree:?}: info.x-sovd-version must be present"
        );

        let scoped_paths = scoped["paths"].as_object().expect("scoped paths object");
        assert!(
            !scoped_paths.is_empty(),
            "{tree:?}: scoped doc must have a non-empty paths object"
        );

        // Every emitted path is under the entity prefix …
        for key in scoped_paths.keys() {
            assert!(
                key.starts_with(&scope),
                "{tree:?}: scoped path {key:?} must start with {scope:?}"
            );
        }
        // … and it's a strict subset of the global path set (fewer entries,
        // and the global doc carries server-level paths like /health that a
        // component-scoped doc must not).
        assert!(
            scoped_paths.len() < global_paths.len(),
            "{tree:?}: scoped paths ({}) should be fewer than global ({})",
            scoped_paths.len(),
            global_paths.len()
        );
        assert!(
            !scoped_paths.contains_key("/health"),
            "{tree:?}: scoped component doc must not include server-level /health"
        );
        // A representative concrete substitution: the data sub-resource
        // template keeps its tail placeholder but pins the component id.
        assert!(
            scoped_paths.contains_key(&format!("{scope}/data/{{param_id}}")),
            "{tree:?}: expected concrete-id + tail-placeholder path; got keys: {:?}",
            scoped_paths.keys().collect::<Vec<_>>()
        );
    }
}

/// Unit-level check of the scoping builder independent of HTTP, asserting
/// the prefix invariant and that scoping strictly narrows the path set.
#[test]
fn build_capability_doc_scopes_to_component_prefix() {
    use sovd_api::handlers::meta::build_capability_doc_for;
    use sovd_api::CapabilityExtensions;

    for tree in Tree::ALL {
        let global = build_capability_doc_for(tree, None, &CapabilityExtensions::default());
        let global_paths = global["paths"].as_object().unwrap();

        let scope = format!("{}/components/vtx_ecm", tree.base());
        let scoped = build_capability_doc_for(tree, Some(&scope), &CapabilityExtensions::default());
        assert_eq!(scoped["openapi"], "3.1.0", "{tree:?}");
        let scoped_paths = scoped["paths"].as_object().unwrap();

        assert!(!scoped_paths.is_empty(), "{tree:?}");
        assert!(scoped_paths.len() < global_paths.len(), "{tree:?}");
        for key in scoped_paths.keys() {
            assert!(
                key.starts_with(&scope),
                "{tree:?}: {key:?} not under {scope:?}"
            );
        }
        // Templated tail is preserved; matched prefix is concrete.
        assert!(
            scoped_paths.contains_key(&format!("{scope}/faults/{{fault_id}}")),
            "{tree:?}"
        );

        // An entity path no template matches yields a valid-but-empty paths
        // object, never a panic / missing envelope.
        let empty = build_capability_doc_for(
            tree,
            Some("/no/such/entity/at/all"),
            &CapabilityExtensions::default(),
        );
        assert_eq!(empty["openapi"], "3.1.0", "{tree:?}");
        assert!(empty["paths"].as_object().unwrap().is_empty(), "{tree:?}");
    }
}

/// The embedder hook: injected capability-extension paths appear in the §7.5
/// document and are scoped by the SAME path-template matching as native paths.
/// Neutral — the `x-vendor-*` names are the embedder's; SOVDd attaches no
/// meaning to them.
#[test]
fn injected_capability_extension_appears_and_scopes() {
    use sovd_api::handlers::meta::build_capability_doc_for;
    use sovd_api::CapabilityExtensions;

    for tree in Tree::ALL {
        let base = tree.base();
        let component_op = format!("{base}/components/{{component_id}}/x-vendor-thing");
        let root_op = format!("{base}/operations/x-vendor-op/executions");
        let ext = CapabilityExtensions::from_openapi(&serde_json::json!({
            "paths": {
                component_op.as_str(): {
                    "get": { "summary": "component-scoped vendor op" }
                },
                root_op.as_str(): {
                    "post": { "summary": "entity-root vendor op" }
                }
            },
            "components": { "schemas": { "VendorThing": { "type": "object" } } }
        }));
        assert!(!ext.is_empty(), "{tree:?}");

        // Global doc: both contributed paths + the contributed schema appear.
        let global = build_capability_doc_for(tree, None, &ext);
        assert!(
            global["paths"][&component_op]["get"].is_object(),
            "{tree:?}"
        );
        assert!(global["paths"][&root_op]["post"].is_object(), "{tree:?}");
        assert!(
            global["components"]["schemas"]["VendorThing"].is_object(),
            "{tree:?}"
        );

        // Scoped to a component: the component-scoped op is rewritten with the
        // concrete id; the entity-root op is out of scope and omitted.
        let scoped = build_capability_doc_for(tree, Some(&format!("{base}/components/vm1")), &ext);
        let scoped_paths = scoped["paths"].as_object().unwrap();
        assert!(
            scoped_paths.contains_key(&format!("{base}/components/vm1/x-vendor-thing")),
            "{tree:?}"
        );
        assert!(!scoped_paths.contains_key(&root_op), "{tree:?}");

        // No extensions ⇒ document identical to the plain builder: a server that
        // registers nothing sees no drift.
        #[cfg(feature = "legacy-tree")]
        if tree == Tree::Legacy {
            assert_eq!(
                build_capability_doc_for(tree, None, &CapabilityExtensions::default()),
                sovd_api::handlers::meta::build_capability_doc(None),
                "{tree:?}"
            );
        }
    }
}

/// C-060 (ISO 17978-3 §6.2.1 / Table 21): the capability description
/// declares `security` plus a bearer `securityScheme` — for both the
/// global and scoped docs. Token enforcement is the deferred auth slice;
/// the doc declares the intended mechanism per §5.4.4.
#[test]
fn build_capability_doc_declares_security() {
    use sovd_api::handlers::meta::build_capability_doc_for;
    use sovd_api::CapabilityExtensions;

    for tree in Tree::ALL {
        for doc in [
            build_capability_doc_for(tree, None, &CapabilityExtensions::default()),
            build_capability_doc_for(
                tree,
                Some(&format!("{}/components/vtx_ecm", tree.base())),
                &CapabilityExtensions::default(),
            ),
        ] {
            let security = doc["security"]
                .as_array()
                .expect("capability description must carry a `security` array");
            assert!(
                !security.is_empty(),
                "{tree:?}: security must declare a requirement"
            );
            assert!(
                security[0].get("bearerAuth").is_some(),
                "{tree:?}: security references the bearerAuth scheme"
            );
            let scheme = &doc["components"]["securitySchemes"]["bearerAuth"];
            assert_eq!(
                scheme["type"], "http",
                "{tree:?}: bearerAuth is an http scheme"
            );
            assert_eq!(scheme["scheme"], "bearer", "{tree:?}");
            assert!(scheme["bearerFormat"].is_string(), "{tree:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// C-070 — SSE Content-Type: text/event-stream  (ISO 17978-3 §5.2.2)
// ---------------------------------------------------------------------------

/// Create a cyclic subscription on `dev1` for `resource`, returning the
/// raw response so the caller can assert the status / read the body.
async fn create_subscription(server: &TestServer, tree: Tree, resource: &str) -> reqwest::Response {
    let url = format!("{}{}/cyclic-subscriptions", server.base_url(), comp(tree));
    http()
        .post(url)
        .json(&serde_json::json!({ "resource": resource, "interval": "slow" }))
        .send()
        .await
        .expect("create subscription")
}

/// C-070 + C-025: the cyclic-subscription resource IS the SSE stream.
/// `GET …/cyclic-subscriptions/{id}` with `Accept: text/event-stream`
/// returns SSE with `Content-Type: text/event-stream` — there is no
/// separate non-standard `streams` resource.
#[tokio::test]
async fn sse_subscription_stream_carries_event_stream_ct() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;

        // Create a subscription on a GET-able direct resource, then attach to
        // the SAME resource with the SSE Accept header.
        let created = create_subscription(&server, tree, "coolant_temp").await;
        assert_eq!(created.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        // C-072: Location points at the cyclic-subscription resource itself.
        let location = created
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // C-071/C-025: no separate `streams` Link header is advertised.
        let has_link = created.headers().get(reqwest::header::LINK).is_some();
        let body: Value = created.json().await.unwrap();
        let sub_id = body["subscription_id"].as_str().unwrap();
        assert!(
            location.ends_with(&format!("/cyclic-subscriptions/{sub_id}")),
            "{tree:?}: Location must point at the cyclic-subscription resource, got {location:?}"
        );
        assert!(
            location.starts_with(tree.base()),
            "{tree:?}: Location carries the tree's base, got {location:?}"
        );
        assert!(
            !has_link,
            "{tree:?}: no `streams` Link header — the resource itself is the stream"
        );

        let url = format!(
            "{}{}/cyclic-subscriptions/{}",
            server.base_url(),
            comp(tree),
            sub_id
        );
        let resp = http()
            .get(url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .expect("open subscription SSE");
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{tree:?}");
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            ct.starts_with("text/event-stream"),
            "{tree:?}: subscription SSE content-type must start with text/event-stream, got {ct:?}"
        );
    }
}

/// C-025 content negotiation: `GET …/cyclic-subscriptions/{id}` WITHOUT
/// the SSE `Accept` returns the subscription *details* (JSON), not the
/// event stream.
#[tokio::test]
async fn cyclic_subscription_get_without_sse_accept_returns_details() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;

        let created = create_subscription(&server, tree, "coolant_temp").await;
        assert_eq!(created.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        let body: Value = created.json().await.unwrap();
        let sub_id = body["subscription_id"].as_str().unwrap();

        let url = format!(
            "{}{}/cyclic-subscriptions/{}",
            server.base_url(),
            comp(tree),
            sub_id
        );
        let resp = http().get(url).send().await.expect("get subscription");
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{tree:?}");
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            ct.starts_with("application/json"),
            "{tree:?}: without SSE Accept the resource must serve JSON details, got {ct:?}"
        );
        let details: Value = resp.json().await.unwrap();
        assert_eq!(details["subscription_id"], sub_id, "{tree:?}");
        assert_eq!(details["resource"], "coolant_temp", "{tree:?}");
        assert_eq!(details["component_id"], "dev1", "{tree:?}");
    }
}

/// C-025: the retired non-standard names no longer exist —
/// `GET/.../streams` + `GET/.../streams/{id}` 404, `POST /discovery`
/// 404, and `…/modes/link` 404/405. Only standardized collection /
/// resource names appear on the entity (Tables 8 & 10).
#[tokio::test]
async fn retired_nonstandard_names_are_gone() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let base = server.base_url();
        let component = format!("{base}{}", comp(tree));

        // Inline `streams` reader — gone.
        let resp = http()
            .get(format!(
                "{component}/streams?parameters=coolant_temp&rate_hz=2"
            ))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .expect("GET inline streams");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{tree:?}: inline /streams must be 404 after C-025 retirement"
        );

        // Cyclic `streams/{id}` delivery URL — gone (SSE is on the resource).
        let resp = http()
            .get(format!("{component}/streams/some-id"))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .expect("GET streams/{id}");
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{tree:?}");

        // `POST {base}/discovery` — gone (clients use GET /components).
        let resp = http()
            .post(format!("{base}{}/discovery", tree.base()))
            .send()
            .await
            .expect("POST discovery");
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{tree:?}");

        // `modes/link` — UDS 0x87 has no standardized mode name. The route is
        // gone: GET is 404 (no such resource) and PUT is 404 too.
        let resp = http()
            .get(format!("{component}/modes/link"))
            .send()
            .await
            .expect("GET modes/link");
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{tree:?}");
        let resp = http()
            .put(format!("{component}/modes/link"))
            .json(&serde_json::json!({ "action": "transition" }))
            .send()
            .await
            .expect("PUT modes/link");
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{tree:?}");
    }
}

// ---------------------------------------------------------------------------
// C-073 — subscription resource must be same-entity + GET-able  (§7.10.3)
// ---------------------------------------------------------------------------

/// C-073: a valid direct resource (a GET-able parameter on the addressed
/// entity) is accepted → 201.
#[tokio::test]
async fn cyclic_subscription_valid_direct_resource_201() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let resp = create_subscription(&server, tree, "coolant_temp").await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        // The spec uri-reference form `data/<param>` is tolerated too.
        let resp = create_subscription(&server, tree, "data/coolant_temp").await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
    }
}

/// C-073: a resource that resolves to nothing on the entity is rejected
/// with 4xx (400 incomplete-request) — not silently accepted.
#[tokio::test]
async fn cyclic_subscription_bogus_resource_4xx() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let resp = create_subscription(&server, tree, "no_such_parameter").await;
        assert!(
            resp.status().is_client_error(),
            "{tree:?}: bogus subscription resource must be a 4xx, got {}",
            resp.status()
        );
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error_code"], "incomplete-request", "{tree:?}");
    }
}

/// C-073 + regression for `aad70a4`: a gateway-child resource
/// (`child/param`) still resolves via the sub-entity and is accepted → 201.
#[tokio::test]
async fn cyclic_subscription_gateway_child_resource_201() {
    for tree in Tree::ALL {
        let server = spawn_with_child().await;
        let resp = create_subscription(&server, tree, "childecu/coolant_temp").await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}: gateway-child subscription resource must still succeed (aad70a4)"
        );

        // A child that doesn't exist is rejected.
        let resp = create_subscription(&server, tree, "ghostchild/coolant_temp").await;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");

        // A real child but a bogus param on it is rejected.
        let resp = create_subscription(&server, tree, "childecu/no_such_parameter").await;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");
    }
}

// ---------------------------------------------------------------------------
// C-005 — version-info lists ALL supported versions  (§7.4.2)
// ---------------------------------------------------------------------------

/// C-005: `/version-info` derives its `sovd_info` array (§7.4.2 Table 36)
/// from the shared `API_VERSIONS` source of truth: every mounted base, `/v1`
/// first, then `/vehicle/v1` with the `legacy-tree` feature, both @ SemVer 1.1.0.
#[tokio::test]
async fn version_info_lists_all_supported_versions() {
    let (server, _backend) = spawn_with("singleshot").await;
    let url = format!("{}/version-info", server.base_url());
    let resp = http().get(url).send().await.expect("version-info");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();

    // Top-level element is `sovd_info` (SOVDInfo[]), per §7.4.2 Table 36.
    let sovd_info = body["sovd_info"].as_array().expect("sovd_info array");
    assert_eq!(
        sovd_info.len(),
        Tree::ALL.len(),
        "both mounted bases, /v1 first"
    );
    assert_eq!(sovd_info[0]["base_uri"], "/v1");
    assert_eq!(sovd_info[0]["version"], "1.1.0");
    #[cfg(feature = "legacy-tree")]
    {
        let v1 = &sovd_info[1];
        // Table 37: `version` is a SemVer 2.0.0 string, `base_uri` a uri-reference.
        assert_eq!(v1["version"], "1.1.0");
        assert_eq!(v1["base_uri"], "/vehicle/v1");
        // Table 38 VendorInfo (optional) — name + version both mandatory when present.
        assert_eq!(v1["vendor_info"]["name"], "SOVDd");
        assert!(
            v1["vendor_info"]["version"].is_string(),
            "vendor_info.version must be a string"
        );
    }
}

/// C-005: the HTTP body is exactly what the shared `API_VERSIONS` builder
/// produces — proving it's derived, not an independent literal.
#[tokio::test]
async fn version_info_is_sourced_from_shared_definition() {
    use sovd_api::handlers::meta::{build_version_info, API_VERSIONS};

    // The builder reflects the const slice 1:1 (SOVDInfo maps base_uri +
    // sovd_version; the tuple's version_identifier is internal-only).
    let built = build_version_info();
    assert_eq!(built.sovd_info.len(), API_VERSIONS.len());
    for (entry, (_id, base_uri, sovd_version)) in built.sovd_info.iter().zip(API_VERSIONS) {
        assert_eq!(entry.base_uri, *base_uri);
        assert_eq!(entry.version, *sovd_version);
    }

    // …and the served body equals the builder output.
    let (server, _backend) = spawn_with("singleshot").await;
    let url = format!("{}/version-info", server.base_url());
    let served: Value = http().get(url).send().await.unwrap().json().await.unwrap();
    let expected = serde_json::to_value(&built).unwrap();
    assert_eq!(served, expected);
}

// ---------------------------------------------------------------------------
// §7.18 catalog reshape — package-id catalog (Table 257), Table 261 detail,
// origin filter (C-110), reserved `autonomous` (§7.18.1.5), collision, and
// reserved-char ids.
// ---------------------------------------------------------------------------

async fn register(server: &TestServer, tree: Tree, body: Value) -> reqwest::Response {
    let url = format!("{}{}/updates", server.base_url(), comp(tree));
    http().post(url).json(&body).send().await.expect("register")
}

/// A registration without an id: `/v1` creates one (ISO 17978-3 §7.18.9) and
/// returns it in `Location`, `id` and `update_id`; the legacy tree refuses it
/// with 400. An empty id is refused with 400 on both trees.
#[tokio::test]
async fn registration_without_an_id_is_refused() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");
        match tree {
            Tree::V1 => {
                let resp = register(&server, tree, serde_json::json!({})).await;
                assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
                let location = resp.headers()["location"].to_str().unwrap().to_string();
                let body: Value = resp.json().await.unwrap();
                let id = body["id"].as_str().expect("server-created id");
                assert!(uuid::Uuid::parse_str(id).is_ok(), "{tree:?}: {id}");
                assert_eq!(body["update_id"], id, "{tree:?}");
                assert_eq!(location, update_at(tree, id), "{tree:?}");
                assert_eq!(body["href"], update_at(tree, id).as_str(), "{tree:?}");
                // The created id is the update's key.
                let (st, detail) = get_json(&server, &update_at(tree, id)).await;
                assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
                assert_eq!(detail["id"], id, "{tree:?}");
                let (_, list) =
                    get_json(&server, &format!("{}/updates?origin=proximity", comp(tree))).await;
                assert_eq!(list["items"], serde_json::json!([id]), "{tree:?}");
            }
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => {
                let resp = register(&server, tree, serde_json::json!({})).await;
                assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");
                let (_, list) =
                    get_json(&server, &format!("{}/updates?origin=proximity", comp(tree))).await;
                assert_eq!(list["items"], serde_json::json!([]), "{tree:?}");
            }
        }
    }
}

/// §7.18.2 Table 257: `GET /updates` is a `string[]` catalog of package ids,
/// filtered by `origin` (Table 254/255). `remote` (the default) lists nothing
/// on SOVDd; `proximity` / custom `x-<ext>-` list the staged ids; `x-sovd-`
/// → 400.
#[tokio::test]
async fn list_updates_is_string_catalog_filtered_by_origin() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let updates = format!("{}/updates", comp(tree));
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-cat-1" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");

        let (st, body) = get_json(&server, &format!("{updates}?origin=proximity")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        let items = body["items"].as_array().unwrap();
        assert!(
            items.iter().all(|i| i.is_string()),
            "{tree:?}: Table 257 items must be id strings, not objects"
        );
        assert!(items.iter().any(|i| i == "pkg-cat-1"), "{tree:?}");

        // remote (and omitted → default remote) → empty (no SOVDd-pulled catalog).
        let (_st, body) = get_json(&server, &format!("{updates}?origin=remote")).await;
        assert!(body["items"].as_array().unwrap().is_empty(), "{tree:?}");
        let (_st, body) = get_json(&server, &updates).await;
        assert!(body["items"].as_array().unwrap().is_empty(), "{tree:?}");

        // reserved x-sovd- → 400; custom x-<ext>- → lists.
        let (st, _b) = get_json(&server, &format!("{updates}?origin=x-sovd-foo")).await;
        assert_eq!(st, reqwest::StatusCode::BAD_REQUEST, "{tree:?}");
        let (st, body) = get_json(&server, &format!("{updates}?origin=x-acme-bench")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert!(
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i == "pkg-cat-1"),
            "{tree:?}"
        );
    }
}

/// §7.18.3 Table 261: `GET /updates/{id}` returns the package detail (mandatory
/// id/update_name/size), not the old session body. `size` is derived from the
/// uploaded parts.
#[tokio::test]
async fn get_update_returns_table_261_detail() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"hsm-manifest-bytes").await;

        let (st, body) = get_json(&server, &update_at(tree, &id)).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], id, "{tree:?}");
        assert_eq!(
            body["update_name"], id,
            "{tree:?}: update_name defaults to the id"
        );
        assert!(
            body["size"].is_number(),
            "{tree:?}: size is mandatory (Table 261)"
        );
        // The legacy session fields are gone (reshape; lifecycle lives at /status).
        assert!(
            body.get("state").is_none() && body.get("parts").is_none(),
            "{tree:?}: Table 261 body must not carry the legacy session fields"
        );
    }
}

/// Declared Table 261 fields in the register `manifest` are reflected by the
/// default describer.
#[tokio::test]
async fn get_update_detail_reflects_declared_fields() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let resp = register(
            &server,
            tree,
            serde_json::json!({
                "id": "ADAS-v2-03-2154",
                "manifest": { "update_name": "ADAS feature update", "automated": true, "duration": 900 }
            }),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");

        let (st, body) = get_json(&server, &update_at(tree, "ADAS-v2-03-2154")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], "ADAS-v2-03-2154", "{tree:?}");
        assert_eq!(body["update_name"], "ADAS feature update", "{tree:?}");
        assert_eq!(body["automated"], true, "{tree:?}");
        assert_eq!(body["duration"], 900, "{tree:?}");
    }
}

/// A client-declared id is the stable catalog key (URL id + Table 261 `id`).
#[tokio::test]
async fn register_with_declared_id_is_stable_key() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-stable" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        assert_eq!(
            resp.headers()["location"],
            update_at(tree, "pkg-stable").as_str(),
            "{tree:?}: Location carries the tree's base"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["update_id"], "pkg-stable", "{tree:?}");
        assert_eq!(body["id"], "pkg-stable", "{tree:?}");
        assert_eq!(
            body["href"],
            update_at(tree, "pkg-stable").as_str(),
            "{tree:?}"
        );
        assert_eq!(
            body["bulk_data_href"],
            format!("{}/bulk-data", update_at(tree, "pkg-stable")).as_str(),
            "{tree:?}"
        );
        let (st, body) = get_json(&server, &update_at(tree, "pkg-stable")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], "pkg-stable", "{tree:?}");
    }
}

/// `autonomous` is reserved (§7.18.1.5): not registrable (400) and reported as
/// not-applicable on read (404) since SOVDd does not self-select.
#[tokio::test]
async fn autonomous_is_reserved() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "autonomous" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{tree:?}");

        let (st, body) = get_json(&server, &update_at(tree, "autonomous")).await;
        assert_eq!(st, reqwest::StatusCode::NOT_FOUND, "{tree:?}");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("autonomous"),
            "{tree:?}"
        );
    }
}

/// Re-registering an in-progress package id conflicts (409
/// update-process-in-progress, C-111).
#[tokio::test]
async fn repost_active_id_conflicts() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": "pkg-reflash" }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );
        // Upload a part → Uploading (active).
        upload_part(&server, tree, "pkg-reflash", "manifest", b"banked-manifest").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-reflash" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error_code"],
            "update-process-in-progress",
            "{tree:?}"
        );
    }
}

/// Re-registering an untouched/terminal id replaces it (idempotent re-open) —
/// the replaceable branch of the collision check.
#[tokio::test]
async fn repost_untouched_id_replaces() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": "pkg-x" }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );
        // Freshly-registered (no parts) → untouched → re-POST replaces (201).
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": "pkg-x" }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn concurrent_same_key_registration_has_one_winner() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        backend
            .start_flash_gate
            .enabled
            .store(true, Ordering::SeqCst);
        let url = format!("{}{}/updates", server.base_url(), comp(tree));

        let first = tokio::spawn({
            let url = url.clone();
            async move {
                http()
                    .post(url)
                    .json(&serde_json::json!({ "id": "concurrent-id" }))
                    .send()
                    .await
                    .expect("first registration")
            }
        });
        backend.start_flash_gate.wait_entered().await;

        let second = http()
            .post(url)
            .json(&serde_json::json!({ "id": "concurrent-id" }))
            .send()
            .await
            .expect("second registration");
        assert_eq!(second.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");

        backend
            .start_flash_gate
            .enabled
            .store(false, Ordering::SeqCst);
        backend.start_flash_gate.release.notify_one();
        assert_eq!(
            first.await.expect("first task").status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn failed_registration_cleans_only_its_own_reservation() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        let id = "reservation-owner";
        backend
            .start_flash_gate
            .enabled
            .store(true, Ordering::SeqCst);
        backend.fail_start_flash_call.store(1, Ordering::SeqCst);

        let first = tokio::spawn({
            let url = format!("{}{}/updates", server.base_url(), comp(tree));
            async move {
                http()
                    .post(url)
                    .json(&serde_json::json!({ "id": id }))
                    .send()
                    .await
                    .expect("first registration")
            }
        });
        backend.start_flash_gate.wait_entered().await;

        let resp = http()
            .delete(format!("{}{}", server.base_url(), update_at(tree, id)))
            .send()
            .await
            .expect("delete first reservation");
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");

        backend
            .start_flash_gate
            .enabled
            .store(false, Ordering::SeqCst);
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": id }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );

        backend.start_flash_gate.release.notify_one();
        assert_eq!(
            first.await.expect("first task").status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "{tree:?}"
        );
        let (status, body) = get_json(&server, &update_at(tree, id)).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], id, "{tree:?}");
    }
}

#[tokio::test]
async fn stale_upload_does_not_mutate_reregistered_entry() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        let id = "reused-during-upload";
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": id }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );

        backend
            .receive_package_gate
            .enabled
            .store(true, Ordering::SeqCst);
        let upload = tokio::spawn({
            let url = format!(
                "{}{}/bulk-data/manifest",
                server.base_url(),
                update_at(tree, id)
            );
            async move {
                http()
                    .put(url)
                    .header("content-type", "application/octet-stream")
                    .body("stale manifest")
                    .send()
                    .await
                    .expect("stale upload")
            }
        });
        backend.receive_package_gate.wait_entered().await;

        let resp = http()
            .delete(format!("{}{}", server.base_url(), update_at(tree, id)))
            .send()
            .await
            .expect("delete old entry");
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": id }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );

        backend
            .receive_package_gate
            .enabled
            .store(false, Ordering::SeqCst);
        backend.receive_package_gate.release.notify_one();
        assert_eq!(
            upload.await.expect("upload task").status(),
            reqwest::StatusCode::CONFLICT,
            "{tree:?}"
        );

        let (status, body) = get_json(&server, &format!("{}/bulk-data", update_at(tree, id))).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{tree:?}");
        assert!(body["items"].as_array().unwrap().is_empty(), "{tree:?}");
    }
}

#[tokio::test]
async fn prepare_cannot_race_an_in_flight_upload() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        backend
            .receive_package_gate
            .enabled
            .store(true, Ordering::SeqCst);

        let upload = tokio::spawn({
            let url = format!(
                "{}{}/bulk-data/manifest",
                server.base_url(),
                update_at(tree, &id)
            );
            async move {
                http()
                    .put(url)
                    .header("content-type", "application/octet-stream")
                    .body("manifest")
                    .send()
                    .await
                    .expect("upload")
            }
        });
        backend.receive_package_gate.wait_entered().await;

        let prepare_resp = put(&server, &format!("{}/prepare", update_at(tree, &id))).await;
        assert_eq!(
            prepare_resp.status(),
            reqwest::StatusCode::CONFLICT,
            "{tree:?}"
        );

        backend
            .receive_package_gate
            .enabled
            .store(false, Ordering::SeqCst);
        backend.receive_package_gate.release.notify_one();
        assert_eq!(
            upload.await.expect("upload task").status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );

        let prepare_resp = put(&server, &format!("{}/prepare", update_at(tree, &id))).await;
        assert_eq!(
            prepare_resp.status(),
            reqwest::StatusCode::ACCEPTED,
            "{tree:?}"
        );
        assert_eq!(
            poll_terminal(&server, tree, &id).await["status"],
            "completed",
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn delete_does_not_remove_a_reregistered_incarnation() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("singleshot").await;
        let id = "delete-reregister";
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": id }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );
        backend
            .abort_flash_gate
            .enabled
            .store(true, Ordering::SeqCst);

        let delete = tokio::spawn({
            let url = format!("{}{}", server.base_url(), update_at(tree, id));
            async move { http().delete(url).send().await.expect("delete") }
        });
        backend.abort_flash_gate.wait_entered().await;

        backend
            .abort_flash_gate
            .enabled
            .store(false, Ordering::SeqCst);
        assert_eq!(
            register(&server, tree, serde_json::json!({ "id": id }))
                .await
                .status(),
            reqwest::StatusCode::CREATED,
            "{tree:?}"
        );

        backend.abort_flash_gate.release.notify_one();
        assert_eq!(
            delete.await.expect("delete task").status(),
            reqwest::StatusCode::NO_CONTENT,
            "{tree:?}"
        );
        let (status, body) = get_json(&server, &update_at(tree, id)).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], id, "{tree:?}");
    }
}

#[tokio::test]
async fn old_prepare_task_cannot_mutate_a_replacement() {
    for tree in Tree::ALL {
        let (server, backend, state) = spawn_with_state("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"manifest").await;
        backend
            .verify_part_gate
            .enabled
            .store(true, Ordering::SeqCst);

        let prepare_resp = put(&server, &format!("{}/prepare", update_at(tree, &id))).await;
        assert_eq!(
            prepare_resp.status(),
            reqwest::StatusCode::ACCEPTED,
            "{tree:?}"
        );
        backend.verify_part_gate.wait_entered().await;

        let replacement_token = uuid::Uuid::new_v4();
        {
            let mut store = state.updates.0.lock();
            let entry = store
                .get_mut(&UpdateKey::new("dev1", &id))
                .expect("update entry");
            entry.registration_token = replacement_token;
            entry.state = UpdateState::Registered;
            entry.phase = sovd_api::state::Phase::Prepare;
            entry.status = UpdateStatus::Pending;
            entry.progress = None;
            entry.step = Some("replacement".into());
            entry.task_handle = None;
        }
        backend
            .flash_status_gate
            .enabled
            .store(true, Ordering::SeqCst);
        backend
            .verify_part_gate
            .enabled
            .store(false, Ordering::SeqCst);
        backend.verify_part_gate.release.notify_one();
        backend.flash_status_gate.wait_entered().await;

        let store = state.updates.0.lock();
        let entry = store
            .get(&UpdateKey::new("dev1", &id))
            .expect("replacement entry");
        assert_eq!(entry.registration_token, replacement_token, "{tree:?}");
        assert_eq!(entry.status, UpdateStatus::Pending, "{tree:?}");
        assert_eq!(entry.step.as_deref(), Some("replacement"), "{tree:?}");
    }
}

#[tokio::test]
async fn equal_update_ids_are_independent_across_components() {
    for tree in Tree::ALL {
        let (server, dev1_backend) = spawn_two_components().await;
        let id = "shared-package-id";

        for component in ["dev1", "dev2"] {
            let resp = http()
                .post(format!(
                    "{}{}/updates",
                    server.base_url(),
                    tree.component(component)
                ))
                .json(&serde_json::json!({ "id": id }))
                .send()
                .await
                .expect("register");
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");

            let resp = http()
                .put(format!(
                    "{}{}/updates/{id}/bulk-data/manifest",
                    server.base_url(),
                    tree.component(component)
                ))
                .header("content-type", "application/octet-stream")
                .body(format!("manifest-for-{component}"))
                .send()
                .await
                .expect("upload");
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        }
        let dev2_status = format!("{}/updates/{id}/status", tree.component("dev2"));

        let dev1 = prepare(&server, tree, id).await;
        assert_eq!(dev1["status"], "completed", "{tree:?}");

        let (_, dev2) = get_json(&server, &dev2_status).await;
        assert_eq!(dev2["phase"], "prepare", "{tree:?}");
        assert_eq!(dev2["status"], "pending", "{tree:?}");

        let resp = put(
            &server,
            &format!("{}/execute?x-ota-control=orchestrated", update_at(tree, id)),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let dev1 = wait_for_substate(&server, tree, id, "awaiting-verdict").await;
        assert_eq!(dev1["status"], "inProgress", "{tree:?}");

        *dev1_backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &format!("{}/x-ota-commit", update_at(tree, id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let dev1 = poll_terminal(&server, tree, id).await;
        assert_eq!(dev1["status"], "completed", "{tree:?}");

        let (_, dev2) = get_json(&server, &dev2_status).await;
        assert_eq!(dev2["phase"], "prepare", "{tree:?}");
        assert_eq!(dev2["status"], "pending", "{tree:?}");

        let resp = put(
            &server,
            &format!("{}/updates/{id}/prepare", tree.component("dev2")),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        for _ in 0..200 {
            let (_, body) = get_json(&server, &dev2_status).await;
            if body["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (_, dev2) = get_json(&server, &dev2_status).await;
        assert_eq!(dev2["status"], "completed", "{tree:?}");

        let resp = http()
            .delete(format!("{}{}", server.base_url(), update_at(tree, id)))
            .send()
            .await
            .expect("delete dev1 update");
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");

        let (status, dev2) = get_json(&server, &dev2_status).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(dev2["status"], "completed", "{tree:?}");
    }
}

/// A package id carrying reserved chars (`#`) round-trips: the Location/href is
/// percent-encoded, and the encoded path resolves to the raw stored id.
#[tokio::test]
async fn reserved_char_id_round_trips_encoded() {
    for tree in Tree::ALL {
        let (server, _b) = spawn_with("singleshot").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "#kernel-v1" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        let loc = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            loc.contains("%23kernel-v1"),
            "{tree:?}: Location must encode '#': {loc}"
        );
        assert!(loc.starts_with(tree.base()), "{tree:?}: {loc}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["update_id"], "#kernel-v1",
            "{tree:?}: raw id echoed in body"
        );
        assert!(
            body["href"].as_str().unwrap().contains("%23kernel-v1"),
            "{tree:?}"
        );

        // GET via the encoded path resolves (axum decodes → matches stored key).
        let (st, body) = get_json(&server, &update_at(tree, "%23kernel-v1")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], "#kernel-v1", "{tree:?}");

        // The catalog lists the raw id.
        let (_st, body) =
            get_json(&server, &format!("{}/updates?origin=proximity", comp(tree))).await;
        assert!(
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i == "#kernel-v1"),
            "{tree:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// x-update aliases (verdict verb, state projection, capability)
// ---------------------------------------------------------------------------

fn x_update_path(tree: Tree, id: &str, verb: &str) -> String {
    format!("{}/{verb}", update_at(tree, id))
}

/// Banked server with an update driven to the awaiting-verdict point.
async fn banked_awaiting_verdict(tree: Tree) -> (TestServer, Arc<MockBackend>, String) {
    let (server, backend) = spawn_with("banked").await;
    let id = open_update(&server, tree).await;
    upload_part(&server, tree, &id, "manifest", b"banked").await;
    upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;
    prepare_and_orchestrated_execute(&server, tree, &id).await;
    wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
    (server, backend, id)
}

/// Banked server whose restart need drops to `none` once `activate` has
/// run, driven to the awaiting-verdict point; `fail_after` makes the
/// post-activation activation-state read fail instead.
async fn reset_kind_changing_awaiting_verdict(
    tree: Tree,
    fail_after: bool,
) -> (TestServer, String) {
    let (server, backend) = spawn_with("banked").await;
    *backend.reset_kind_after_activate.lock() = Some(sovd_core::ResetKind::None);
    backend
        .activation_query_error_after_activate
        .store(fail_after, Ordering::SeqCst);
    let id = open_update(&server, tree).await;
    upload_part(&server, tree, &id, "manifest", b"banked").await;
    upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;

    // Before execute: the value read at registration.
    let body = get_status(&server, tree, &id).await;
    assert_eq!(body["x-ota-reset-kind"], "requires_ecu_reset", "{tree:?}");
    assert_eq!(body["x-update"]["reset_kind"], "node", "{tree:?}");

    prepare_and_orchestrated_execute(&server, tree, &id).await;
    wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
    (server, id)
}

#[tokio::test]
async fn status_reports_reset_kind_after_activation() {
    for tree in Tree::ALL {
        let (server, id) = reset_kind_changing_awaiting_verdict(tree, false).await;
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");
        assert_eq!(body["x-ota-reset-kind"], "none", "{tree:?}");
        assert_eq!(body["x-update"]["reset_kind"], "none", "{tree:?}");
    }
}

#[tokio::test]
async fn failed_post_activation_read_keeps_registration_reset_kind() {
    for tree in Tree::ALL {
        let (server, id) = reset_kind_changing_awaiting_verdict(tree, true).await;
        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");
        assert_eq!(body["status"], "inProgress", "{tree:?}");
        assert_eq!(body["x-ota-reset-kind"], "requires_ecu_reset", "{tree:?}");
        assert_eq!(body["x-update"]["reset_kind"], "node", "{tree:?}");
    }
}

#[tokio::test]
async fn x_update_commit_mirrors_x_ota_commit() {
    for tree in Tree::ALL {
        let (server, backend, id) = banked_awaiting_verdict(tree).await;

        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["x-update"]["state"], "EXECUTING", "{tree:?}");
        // A backend whose restart need does not change keeps its value
        // across the post-activation re-read.
        assert_eq!(body["x-ota-reset-kind"], "local", "{tree:?}");
        assert_eq!(body["x-update"]["reset_kind"], "component", "{tree:?}");

        let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::AwaitingReboot,
            "{tree:?}"
        );

        *backend.flash_state.lock() = CoreFlashState::Activated;
        assert_eq!(
            get_status(&server, tree, &id).await["x-update"]["state"],
            "EXECUTED",
            "{tree:?}"
        );

        let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let loc = resp.headers()["location"].to_str().unwrap().to_string();
        assert!(loc.ends_with("/status"), "{tree:?}: location was {loc}");
        assert_eq!(
            loc,
            format!("{}/status", update_at(tree, &id)),
            "{tree:?}: Location carries the tree's base"
        );

        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["status"], "completed", "{tree:?}");
        assert_eq!(final_body["x-update"]["state"], "COMMITTED", "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::Committed,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn x_update_rollback_accepted_while_executing_awaits_the_restart() {
    // The execute itself is done and paused for its verdict, but the
    // component has not restarted onto the new software: still EXECUTING.
    for tree in Tree::ALL {
        let (server, backend, id) = banked_awaiting_verdict(tree).await;
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::AwaitingReboot,
            "{tree:?}"
        );
        assert_eq!(
            get_status(&server, tree, &id).await["x-update"]["state"],
            "EXECUTING",
            "{tree:?}"
        );

        let resp = put(&server, &x_update_path(tree, &id, "x-update-rollback")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");

        let final_body = poll_terminal(&server, tree, &id).await;
        assert_eq!(final_body["status"], "failed", "{tree:?}");
        assert_eq!(final_body["x-update"]["state"], "ROLLED_BACK", "{tree:?}");
        assert_eq!(
            *backend.flash_state.lock(),
            CoreFlashState::RolledBack,
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn x_update_rollback_from_executed() {
    for tree in Tree::ALL {
        let (server, backend, id) = banked_awaiting_verdict(tree).await;
        *backend.flash_state.lock() = CoreFlashState::Activated;
        assert_eq!(
            get_status(&server, tree, &id).await["x-update"]["state"],
            "EXECUTED",
            "{tree:?}"
        );
        let resp = put(&server, &x_update_path(tree, &id, "x-update-rollback")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        assert_eq!(
            poll_terminal(&server, tree, &id).await["x-update"]["state"],
            "ROLLED_BACK",
            "{tree:?}"
        );
        // Repeated: accepted, changes nothing; a commit is refused.
        let resp = put(&server, &x_update_path(tree, &id, "x-update-rollback")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
    }
}

#[tokio::test]
async fn x_update_repeated_verdict_is_accepted_and_rollback_after_commit_is_refused() {
    for tree in Tree::ALL {
        let (server, backend, id) = banked_awaiting_verdict(tree).await;

        *backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        assert_eq!(
            poll_terminal(&server, tree, &id).await["x-update"]["state"],
            "COMMITTED",
            "{tree:?}"
        );
        // A repeated commit is accepted and changes nothing; a rollback is
        // refused.
        let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let resp = put(&server, &x_update_path(tree, &id, "x-update-rollback")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        assert_eq!(
            get_status(&server, tree, &id).await["x-update"]["state"],
            "COMMITTED",
            "{tree:?}"
        );

        let url = format!("{}{}", server.base_url(), update_at(tree, &id));
        let resp = http().delete(url).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");
    }
}

#[tokio::test]
async fn x_update_verdicts_rejected_before_execute() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"x").await;
        for verb in ["x-update-commit", "x-update-rollback"] {
            let resp = put(&server, &x_update_path(tree, &id, verb)).await;
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::CONFLICT,
                "{tree:?}: {verb}"
            );
        }
    }
}

#[tokio::test]
async fn x_update_state_through_prepare_on_banked() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        upload_part(&server, tree, &id, "#kernel", b"\xCAfake").await;

        let body = get_status(&server, tree, &id).await;
        assert_eq!(body["phase"], "prepare", "{tree:?}");
        // The first state is named REGISTERED on `/v1`, READY on the legacy tree.
        let first = match tree {
            Tree::V1 => "REGISTERED",
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => "READY",
        };
        assert_eq!(body["x-update"]["state"], first, "{tree:?}");
        assert_eq!(body["x-update"]["reset_kind"], "component", "{tree:?}");

        let body = prepare(&server, tree, &id).await;
        assert_eq!(body["status"], "completed", "{tree:?}");
        assert_eq!(body["x-update"]["state"], "PREPARED", "{tree:?}");

        let resp = put(
            &server,
            &format!(
                "{}/execute?x-ota-control=orchestrated",
                update_at(tree, &id)
            ),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let body = wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
        assert_eq!(body["x-update"]["state"], "EXECUTING", "{tree:?}");
    }
}

#[tokio::test]
async fn x_update_state_singleshot_ends_committed() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("singleshot").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"hsm").await;
        prepare(&server, tree, &id).await;
        let resp = put(&server, &format!("{}/execute", update_at(tree, &id))).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        let body = poll_terminal(&server, tree, &id).await;
        assert_eq!(body["status"], "completed", "{tree:?}");
        assert_eq!(body["x-update"]["state"], "COMMITTED", "{tree:?}");
    }
}

#[tokio::test]
async fn component_advertises_x_update_verdict_capability() {
    for tree in Tree::ALL {
        for (shape, want) in [("banked", true), ("singleshot", false)] {
            let (server, _backend) = spawn_with(shape).await;
            let (st, body) = get_json(&server, &comp(tree)).await;
            assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
            assert_eq!(
                body["capabilities"]["x-update"]["verdict"],
                Value::Bool(want),
                "{tree:?}: {shape}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Backend hooks: the update id and the part id reach the backend
// ---------------------------------------------------------------------------

#[tokio::test]
async fn register_sends_the_update_id_to_the_backend() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-1" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        // The id is noted before the flash session is opened.
        assert_eq!(
            *backend.hook_log.lock(),
            vec!["note:pkg-1".to_string(), "start_flash".to_string()],
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn register_fails_when_the_backend_refuses_the_update_id() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        backend.note_update_id_mode.store(1, Ordering::SeqCst);
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-refused" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
        // No flash session is opened for a refused id.
        assert_eq!(
            *backend.hook_log.lock(),
            vec!["note:pkg-refused".to_string()],
            "{tree:?}"
        );
        let (st, body) = get_json(&server, &format!("{}/updates", comp(tree))).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert!(
            !body.to_string().contains("pkg-refused"),
            "{tree:?}: registration must be removed: {body}"
        );
        // The id can be registered again once the backend accepts it.
        backend.note_update_id_mode.store(0, Ordering::SeqCst);
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-refused" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
    }
}

#[tokio::test]
async fn register_succeeds_when_the_backend_does_not_support_update_ids() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        backend.note_update_id_mode.store(2, Ordering::SeqCst);
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-ns" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        let (st, _) = get_json(&server, &update_at(tree, "pkg-ns")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
    }
}

#[tokio::test]
async fn a_part_upload_names_the_part_to_the_backend() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        backend.hook_log.lock().clear();
        upload_part(&server, tree, &id, "manifest", b"m").await;
        upload_part(&server, tree, &id, "#firmware", b"fw").await;
        assert_eq!(
            *backend.hook_log.lock(),
            vec!["part:manifest".to_string(), "part:#firmware".to_string()],
            "{tree:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Updates the executor holds
// ---------------------------------------------------------------------------

fn held(id: &str, state: HeldState, parts: &[(&str, u64)]) -> HeldUpdate {
    HeldUpdate {
        id: id.into(),
        bank: "b".into(),
        state,
        parts: parts
            .iter()
            .map(|(name, size)| HeldPart {
                name: (*name).into(),
                size: *size,
                sha256: format!("inner-{name}"),
            })
            .collect(),
    }
}

#[tokio::test]
async fn listing_merges_held_updates_once() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let resp = register(&server, tree, serde_json::json!({ "id": "pkg-both" })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        *backend.held.lock() = vec![
            held("pkg-held", HeldState::Prepared, &[]),
            held("pkg-both", HeldState::Executing, &[]),
        ];
        let (st, body) =
            get_json(&server, &format!("{}/updates?origin=proximity", comp(tree))).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(
            body["items"],
            serde_json::json!(["pkg-both", "pkg-held"]),
            "{tree:?}"
        );
    }
}

#[tokio::test]
async fn listing_fails_when_the_executor_cannot_report_held_updates() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        backend.held_error.store(true, Ordering::SeqCst);
        let (st, _) = get_json(&server, &format!("{}/updates?origin=proximity", comp(tree))).await;
        assert_eq!(st, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{tree:?}");
    }
}

#[tokio::test]
async fn a_held_only_update_is_described_reported_and_its_parts_listed() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        *backend.held.lock() = vec![held(
            "pkg-held",
            HeldState::Executed,
            &[("kernel", 2048), ("#rootfs", 1)],
        )];

        let (st, body) = get_json(&server, &update_at(tree, "pkg-held")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(body["id"], "pkg-held", "{tree:?}");
        assert_eq!(body["update_name"], "pkg-held", "{tree:?}");
        assert_eq!(body["size"], 3, "{tree:?}");
        assert_eq!(
            body["affected_components"],
            serde_json::json!([comp(tree)]),
            "{tree:?}"
        );

        let body = get_status(&server, tree, "pkg-held").await;
        assert_eq!(body["phase"], "execute", "{tree:?}");
        assert_eq!(body["status"], "inProgress", "{tree:?}");
        match tree {
            // `/v1` carries the update's target and verdict scope.
            Tree::V1 => assert_eq!(
                body["x-update"],
                serde_json::json!({
                    "state": "EXECUTED", "reset_kind": "component",
                    "target": "dev1", "verdict_scope": "update"
                }),
                "{tree:?}"
            ),
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => assert_eq!(
                body["x-update"],
                serde_json::json!({ "state": "EXECUTED", "reset_kind": "component" }),
                "{tree:?}"
            ),
        }

        let (st, body) = get_json(
            &server,
            &format!("{}/bulk-data", update_at(tree, "pkg-held")),
        )
        .await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        match tree {
            // `/v1` items also carry the Table 298 descriptor members.
            Tree::V1 => assert_eq!(
                body["items"],
                serde_json::json!([
                    { "part_id": "#kernel", "size": 2048, "sha256": "inner-kernel", "present": true,
                      "id": "#kernel", "mimetype": "application/octet-stream",
                      "hash": "inner-kernel", "hash_algorithm": "sha256" },
                    { "part_id": "#rootfs", "size": 1, "sha256": "inner-#rootfs", "present": true,
                      "id": "#rootfs", "mimetype": "application/octet-stream",
                      "hash": "inner-#rootfs", "hash_algorithm": "sha256" },
                ]),
                "{tree:?}"
            ),
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => assert_eq!(
                body["items"],
                serde_json::json!([
                    { "part_id": "#kernel", "size": 2048, "sha256": "inner-kernel", "present": true },
                    { "part_id": "#rootfs", "size": 1, "sha256": "inner-#rootfs", "present": true },
                ]),
                "{tree:?}"
            ),
        }

        // Neither registered nor held → 404.
        let (st, _) = get_json(&server, &update_at(tree, "pkg-none")).await;
        assert_eq!(st, reqwest::StatusCode::NOT_FOUND, "{tree:?}");
    }
}

#[tokio::test]
async fn held_state_maps_to_phase_status_and_x_update_state() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        for (state, phase, status, x_state) in [
            (HeldState::Preparing, "prepare", "inProgress", "PREPARING"),
            (HeldState::Prepared, "prepare", "completed", "PREPARED"),
            (HeldState::Executing, "execute", "inProgress", "EXECUTING"),
            (HeldState::Executed, "execute", "inProgress", "EXECUTED"),
        ] {
            *backend.held.lock() = vec![held("pkg-held", state, &[])];
            let body = get_status(&server, tree, "pkg-held").await;
            assert_eq!(body["phase"], phase, "{tree:?}: {body}");
            assert_eq!(body["status"], status, "{tree:?}: {body}");
            assert_eq!(body["x-update"]["state"], x_state, "{tree:?}: {body}");
        }
    }
}

#[tokio::test]
async fn verbs_on_a_held_only_update_are_404() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        *backend.held.lock() = vec![held("pkg-held", HeldState::Executed, &[("kernel", 1)])];
        for verb in ["x-update-commit", "x-update-rollback", "prepare", "execute"] {
            let resp = put(&server, &x_update_path(tree, "pkg-held", verb)).await;
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::NOT_FOUND,
                "{tree:?}: {verb}"
            );
        }
    }
}

#[tokio::test]
async fn registered_parts_report_present_by_name() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"m").await;
        upload_part(&server, tree, &id, "#kernel", b"k").await;
        let parts = |body: &Value| -> Vec<(String, bool)> {
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    assert!(i["href"].is_string(), "{tree:?}: {i}");
                    assert!(
                        i["href"].as_str().unwrap().starts_with(tree.base()),
                        "{tree:?}: {i}"
                    );
                    (
                        i["part_id"].as_str().unwrap().to_string(),
                        i["present"].as_bool().unwrap(),
                    )
                })
                .collect()
        };
        let path = format!("{}/bulk-data", update_at(tree, &id));

        // Nothing held.
        let (st, body) = get_json(&server, &path).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(
            parts(&body),
            vec![("manifest".into(), false), ("#kernel".into(), false)],
            "{tree:?}"
        );

        // Held under this id: matched by name, the `#` prefix aside.
        *backend.held.lock() = vec![held(&id, HeldState::Preparing, &[("kernel", 1)])];
        let (_, body) = get_json(&server, &path).await;
        assert_eq!(
            parts(&body),
            vec![("manifest".into(), false), ("#kernel".into(), true)],
            "{tree:?}"
        );

        // Not held under this id: any part held for the component counts.
        *backend.held.lock() = vec![held("other", HeldState::Prepared, &[("manifest", 1)])];
        let (_, body) = get_json(&server, &path).await;
        assert_eq!(
            parts(&body),
            vec![("manifest".into(), true), ("#kernel".into(), false)],
            "{tree:?}"
        );

        // The executor cannot report: the store's parts, none present.
        backend.held_error.store(true, Ordering::SeqCst);
        let (st, body) = get_json(&server, &path).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        assert_eq!(
            parts(&body),
            vec![("manifest".into(), false), ("#kernel".into(), false)],
            "{tree:?}"
        );
    }
}

/// Register `id` on dev1 under `base`.
async fn register_on(server: &TestServer, base: &str, id: &str) {
    let resp = http()
        .post(format!(
            "{}{base}/components/dev1/updates",
            server.base_url()
        ))
        .json(&serde_json::json!({ "id": id }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

async fn put_part(server: &TestServer, path: &str, mimetype: Option<&str>, data: &[u8]) {
    let mut req = http()
        .put(format!("{}{path}", server.base_url()))
        .body(data.to_vec());
    if let Some(mimetype) = mimetype {
        req = req.header("content-type", mimetype);
    }
    assert_eq!(
        req.send().await.unwrap().status(),
        reqwest::StatusCode::CREATED
    );
}

async fn get_part(server: &TestServer, path: &str) -> reqwest::Response {
    http()
        .get(format!("{}{path}", server.base_url()))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn uploaded_part_reads_back_on_v1_only() {
    let image: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
    let manifest = b"{\"suit\":1}".to_vec();
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let base = tree.base();
        let id = "readback";
        register_on(&server, base, id).await;
        let component = format!("{}/updates/{id}/bulk-data", comp(tree));
        let node = format!("{}/updates/{id}/bulk-data", tree.server());
        put_part(&server, &format!("{component}/manifest"), None, &manifest).await;
        put_part(
            &server,
            &format!("{node}/%23rt-firmware.s19"),
            Some("application/x-srec"),
            &image,
        )
        .await;
        for collection in [&component, &node] {
            for (part, mimetype, bytes) in [
                ("manifest", "application/octet-stream", &manifest),
                ("%23rt-firmware.s19", "application/x-srec", &image),
            ] {
                let resp = get_part(&server, &format!("{collection}/{part}")).await;
                match tree {
                    Tree::V1 => {
                        assert_eq!(
                            resp.status(),
                            reqwest::StatusCode::OK,
                            "{tree:?}: {collection}/{part}"
                        );
                        let headers = resp.headers().clone();
                        assert_eq!(headers["content-type"], mimetype, "{tree:?}");
                        assert_eq!(
                            headers["content-length"],
                            bytes.len().to_string().as_str(),
                            "{tree:?}"
                        );
                        assert!(headers.contains_key("etag"), "{tree:?}");
                        assert_eq!(&resp.bytes().await.unwrap()[..], &bytes[..], "{tree:?}");
                    }
                    // The frozen legacy tree has no read-back.
                    #[cfg(feature = "legacy-tree")]
                    Tree::Legacy => assert_eq!(
                        resp.status(),
                        reqwest::StatusCode::METHOD_NOT_ALLOWED,
                        "{tree:?}: {collection}/{part}"
                    ),
                }
            }
        }
    }
}

#[tokio::test]
async fn part_read_back_is_documented_on_v1_only() {
    let (server, _backend) = spawn_with("banked").await;
    for tree in Tree::ALL {
        let base = tree.base();
        let listed = tree == Tree::V1;
        let (st, doc) = get_json(&server, &format!("{base}/docs")).await;
        assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}");
        for path in [
            "/components/{component_id}/updates/{update_id}/bulk-data/{part_id}",
            "/updates/{update_id}/bulk-data/{part_id}",
        ] {
            let item = &doc["paths"][format!("{base}{path}")];
            assert!(item["put"].is_object(), "{base}{path}");
            assert_eq!(item["get"].is_object(), listed, "{base}{path}");
        }
    }
}

#[tokio::test]
async fn reading_back_an_unknown_part_or_update_is_404() {
    let (server, _backend) = spawn_with("banked").await;
    let id = open_update(&server, Tree::V1).await;
    upload_part(&server, Tree::V1, &id, "manifest", b"m").await;
    for path in [
        format!("/v1/components/dev1/updates/{id}/bulk-data/nope"),
        format!("/v1/updates/{id}/bulk-data/nope"),
        "/v1/components/dev1/updates/nope/bulk-data/manifest".to_string(),
        "/v1/updates/nope/bulk-data/manifest".to_string(),
    ] {
        let resp = get_part(&server, &path).await;
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{path}");
        let body: Value = resp.json().await.unwrap();
        assert!(body["error_code"].is_string(), "{path}: {body}");
    }

    // Deleted: the record is gone.
    let base = format!("/v1/components/dev1/updates/{id}");
    let resp = http()
        .delete(format!("{}{base}", server.base_url()))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let resp = get_part(&server, &format!("{base}/bulk-data/manifest")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reading_back_a_part_the_backend_no_longer_keeps_is_404() {
    let (server, backend) = spawn_with("banked").await;
    let id = open_update(&server, Tree::V1).await;
    upload_part(&server, Tree::V1, &id, "manifest", b"m").await;
    backend.received.lock().clear();
    let path = format!("/v1/components/dev1/updates/{id}/bulk-data/manifest");
    let resp = get_part(&server, &path).await;
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reading_back_without_backend_support_is_501() {
    let (server, backend) = spawn_with("banked").await;
    backend.read_part_unsupported.store(true, Ordering::SeqCst);
    let id = open_update(&server, Tree::V1).await;
    upload_part(&server, Tree::V1, &id, "manifest", b"m").await;
    for path in [
        format!("/v1/components/dev1/updates/{id}/bulk-data/manifest"),
        format!("/v1/updates/{id}/bulk-data/manifest"),
    ] {
        let resp = get_part(&server, &path).await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_IMPLEMENTED,
            "{path}"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error_code"], "vendor-specific", "{body}");
    }
}

// ---------------------------------------------------------------------------
// /v1 execute is always orchestrated
// ---------------------------------------------------------------------------

/// The exact 400 a `/v1` execute naming another `x-ota-control` mode answers.
const EXECUTE_CONTROL_REFUSED: &str = r#"{"error_code":"incomplete-request","message":"x-ota-control accepts only orchestrated: this server settles an update only on the tester's verdict","parameters":{"x-ota-control":["orchestrated"]}}"#;

/// The `/v1` execute requests that name a mode other than orchestrated.
const OTHER_CONTROL: [&str; 3] = [
    "?x-ota-control=auto",
    "?x-ota-control=",
    "?x-ota-control=Orchestrated",
];

/// The `/v1` execute requests that run orchestrated: x-update's, with no
/// parameter, and the x-ota alias.
const ORCHESTRATED: [&str; 2] = ["", "?x-ota-control=orchestrated"];

async fn get_text(server: &TestServer, path: &str) -> (reqwest::StatusCode, String) {
    let resp = http()
        .get(format!("{}{path}", server.base_url()))
        .send()
        .await
        .unwrap();
    (resp.status(), resp.text().await.unwrap())
}

/// Poll the `/v1` status of `update` until it is terminal.
async fn poll_terminal_at(server: &TestServer, update: &str) -> Value {
    for _ in 0..200 {
        let (st, body) = get_json(server, &format!("{update}/status")).await;
        assert_eq!(st, reqwest::StatusCode::OK);
        match body["status"].as_str() {
            Some("completed") | Some("failed") => return body,
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    panic!("{update} never reached terminal");
}

/// Register `id` on dev1 under `/v1`, upload its parts and prepare it; the
/// `/v1` update path.
async fn v1_prepared(server: &TestServer, id: &str) -> String {
    register_on(server, "/v1", id).await;
    let update = format!("/v1/components/dev1/updates/{id}");
    put_part(server, &format!("{update}/bulk-data/manifest"), None, b"m").await;
    put_part(
        server,
        &format!("{update}/bulk-data/%23kernel"),
        None,
        b"\xCAk",
    )
    .await;
    let resp = put(server, &format!("{update}/prepare")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let prepared = poll_terminal_at(server, &update).await;
    assert_eq!(prepared["phase"], "prepare");
    assert_eq!(prepared["status"], "completed");
    update
}

/// Every `/v1` execute naming another control mode on `id`, on both
/// collections, answers the exact 400 and changes nothing: the status body
/// is unchanged and no backend call is made.
async fn assert_execute_refused(server: &TestServer, backend: &MockBackend, id: &str) {
    let update = format!("/v1/components/dev1/updates/{id}");
    let (_, before) = get_text(server, &format!("{update}/status")).await;
    backend.hook_log.lock().clear();
    for execute in [
        format!("{update}/execute"),
        format!("/v1/updates/{id}/execute"),
    ] {
        for query in OTHER_CONTROL {
            let resp = put(server, &format!("{execute}{query}")).await;
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "{execute}{query}"
            );
            assert_eq!(
                resp.text().await.unwrap(),
                EXECUTE_CONTROL_REFUSED,
                "{execute}{query}"
            );
        }
    }
    let (_, after) = get_text(server, &format!("{update}/status")).await;
    assert_eq!(after, before);
    assert!(
        backend.hook_log.lock().is_empty(),
        "{:?}",
        backend.hook_log.lock()
    );
}

#[tokio::test]
async fn v1_banked_execute_is_orchestrated_with_or_without_the_alias() {
    for query in ORCHESTRATED {
        v1_banked_execute_awaits_the_verdict(query).await;
    }
}

async fn v1_banked_execute_awaits_the_verdict(query: &str) {
    let (server, backend) = spawn_with("banked").await;
    let update = v1_prepared(&server, "v1-banked").await;
    assert_execute_refused(&server, &backend, "v1-banked").await;

    let resp = put(&server, &format!("{update}/execute{query}")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{query}");
    let mut body = Value::Null;
    for _ in 0..200 {
        body = get_json(&server, &format!("{update}/status")).await.1;
        if body["x-ota-substate"] == "awaiting-verdict" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        body["x-ota-substate"], "awaiting-verdict",
        "{query}: {body}"
    );
    assert_eq!(
        *backend.hook_log.lock(),
        ["finalize_flash", "validate", "activate"],
        "{query}"
    );

    *backend.flash_state.lock() = CoreFlashState::Activated;
    let resp = put(&server, &format!("{update}/x-update-commit")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let body = poll_terminal_at(&server, &update).await;
    assert_eq!(body["phase"], "execute");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["x-update"]["state"], "COMMITTED");
    assert_eq!(*backend.flash_state.lock(), CoreFlashState::Committed);
}

#[tokio::test]
async fn v1_singleshot_execute_commits_with_or_without_the_alias() {
    for query in ORCHESTRATED {
        let (server, backend) = spawn_with("singleshot").await;
        let update = v1_prepared(&server, "v1-singleshot").await;
        assert_execute_refused(&server, &backend, "v1-singleshot").await;

        let resp = put(&server, &format!("{update}/execute{query}")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{query}");
        let body = poll_terminal_at(&server, &update).await;
        assert_eq!(body["status"], "completed", "{query}");
        assert_eq!(body["x-update"]["state"], "COMMITTED", "{query}");
        assert!(body.get("x-ota-substate").is_none(), "{query}");
        assert_eq!(
            *backend.hook_log.lock(),
            ["finalize_flash", "commit_flash"],
            "{query}"
        );
    }
}

#[tokio::test]
async fn v1_execute_ordering_404_then_400_then_state_checks() {
    let (server, _backend) = spawn_with("banked").await;
    for execute in [
        "/v1/components/dev1/updates/nope/execute",
        "/v1/updates/nope/execute",
    ] {
        let resp = put(&server, execute).await;
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "{execute}");
    }
    // Not prepared: another mode's 400 comes first; orchestrated, with or
    // without the alias, the state check answers as before.
    register_on(&server, "/v1", "v1-unprepared").await;
    let execute = "/v1/components/dev1/updates/v1-unprepared/execute";
    let resp = put(&server, &format!("{execute}?x-ota-control=auto")).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(resp.text().await.unwrap(), EXECUTE_CONTROL_REFUSED);
    for query in ORCHESTRATED {
        let resp = put(&server, &format!("{execute}{query}")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{query}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error_code"], "precondition-not-fulfilled", "{body}");
    }
}

/// The legacy tree keeps main's standard mode: a banked execute without the
/// control mode runs to activation and ends at execute/completed.
#[cfg(feature = "legacy-tree")]
#[tokio::test]
async fn legacy_execute_without_orchestrated_is_unchanged() {
    let (server, backend) = spawn_with("banked").await;
    let id = open_update(&server, Tree::Legacy).await;
    upload_part(&server, Tree::Legacy, &id, "manifest", b"banked").await;
    upload_part(&server, Tree::Legacy, &id, "#kernel", b"\xCAfake").await;
    let resp = put(
        &server,
        &format!("/vehicle/v1/components/dev1/updates/{id}/prepare"),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    poll_terminal(&server, Tree::Legacy, &id).await;

    let resp = put(
        &server,
        &format!("/vehicle/v1/components/dev1/updates/{id}/execute"),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        resp.headers()["location"],
        format!("/vehicle/v1/components/dev1/updates/{id}/status").as_str()
    );
    assert_eq!(resp.text().await.unwrap(), "");
    poll_terminal(&server, Tree::Legacy, &id).await;
    let (_, body) = get_text(
        &server,
        &format!("/vehicle/v1/components/dev1/updates/{id}/status"),
    )
    .await;
    assert_eq!(
        body,
        r#"{"phase":"execute","status":"completed","progress":100,"step":"staged for reset","x-ota-reset-kind":"local","x-update":{"state":"EXECUTING","reset_kind":"component"}}"#
    );
    assert_eq!(*backend.flash_state.lock(), CoreFlashState::AwaitingReboot);
}

#[tokio::test]
async fn v1_automated_is_not_supported() {
    let (server, backend) = spawn_with("singleshot").await;
    register_on(&server, "/v1", "v1-automated").await;
    let update = "/v1/components/dev1/updates/v1-automated";
    let (_, before) = get_text(&server, &format!("{update}/status")).await;
    backend.hook_log.lock().clear();
    for automated in [
        format!("{update}/automated"),
        "/v1/updates/v1-automated/automated".to_string(),
    ] {
        let resp = put(&server, &automated).await;
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{automated}");
        assert_eq!(
            resp.text().await.unwrap(),
            r#"{"error_code":"update-automated-not-supported","message":"the package cannot be installed automatically"}"#,
            "{automated}"
        );
    }
    let (_, after) = get_text(&server, &format!("{update}/status")).await;
    assert_eq!(after, before);
    assert!(backend.hook_log.lock().is_empty());
    let resp = put(&server, "/v1/components/dev1/updates/nope/automated").await;
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn execute_takes_no_parameter_on_v1() {
    let (server, _backend) = spawn_with("banked").await;
    let (st, doc) = get_json(&server, "/v1/docs").await;
    assert_eq!(st, reqwest::StatusCode::OK);
    for path in [
        "/v1/components/{component_id}/updates/{update_id}/execute",
        "/v1/updates/{update_id}/execute",
    ] {
        let op = &doc["paths"][path]["put"];
        assert!(op.is_object(), "{path}");
        assert!(op.get("parameters").is_none(), "{path}: {op}");
    }
    #[cfg(feature = "legacy-tree")]
    {
        let (st, doc) = get_json(&server, "/vehicle/v1/docs").await;
        assert_eq!(st, reqwest::StatusCode::OK);
        let paths = doc["paths"].as_object().unwrap();
        assert!(!paths.keys().any(|path| path.ends_with("/execute")));
    }

    for (shape, verdict) in [("banked", true), ("singleshot", false)] {
        let (server, _backend) = spawn_with(shape).await;
        let (_, body) = get_json(&server, "/v1/components/dev1").await;
        assert_eq!(
            body["capabilities"]["x-update"],
            serde_json::json!({ "verdict": verdict, "verdict_scope": "update", "transfer": ["push"] }),
            "{shape}"
        );
        #[cfg(feature = "legacy-tree")]
        {
            let (_, body) = get_json(&server, "/vehicle/v1/components/dev1").await;
            assert_eq!(
                body["capabilities"]["x-update"],
                serde_json::json!({ "verdict": verdict }),
                "{shape}"
            );
        }
    }

    let (_, exts) = get_json(&server, "/.well-known/sovd-extensions").await;
    assert_eq!(
        exts["extensions"]["x-ota-control"]["implied_on"],
        serde_json::json!(["/v1"])
    );
    assert!(exts["extensions"]["x-ota-control"]
        .get("required_on")
        .is_none());
}

// ---------------------------------------------------------------------------
// Upload forms: POST {update}/bulk-data is the upload, the PUT form its alias
// ---------------------------------------------------------------------------

/// `POST {update}/bulk-data` names the part in `Content-Disposition` and
/// answers 201 + `Location` of the part + `{"id"}` (ISO 17978-3 §7.20); the
/// `Location` carries the tree's base. A missing header or an unusable name is
/// 400 `incomplete-request`.
#[tokio::test]
async fn bulk_data_post_is_the_upload() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        for collection in [
            format!("{}/bulk-data", update_at(tree, &id)),
            format!("{}/bulk-data", node_update_at(tree, &id)),
        ] {
            let post = |disposition: Option<&str>, mimetype: Option<&str>, body: &'static [u8]| {
                let mut req = http().post(format!("{}{collection}", server.base_url()));
                if let Some(disposition) = disposition {
                    req = req.header("content-disposition", disposition);
                }
                if let Some(mimetype) = mimetype {
                    req = req.header("content-type", mimetype);
                }
                req.body(body).send()
            };

            let resp = post(
                Some(r#"form-data; name="manifest"; filename="manifest""#),
                Some("application/x-test"),
                b"m1",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            assert_eq!(
                resp.headers()["location"],
                format!("{collection}/manifest").as_str(),
                "{tree:?}"
            );
            assert!(resp.headers().contains_key("etag"), "{tree:?}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body, serde_json::json!({ "id": "manifest" }), "{tree:?}");

            // The same name again replaces the part: 201, same Location.
            let resp = post(
                Some(r#"form-data; name="manifest"; filename="manifest""#),
                None,
                b"m2",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            assert_eq!(
                resp.headers()["location"],
                format!("{collection}/manifest").as_str(),
                "{tree:?}"
            );

            // `filename` wins over `name`; `name` alone names the part; a `#`
            // in the name is encoded in the Location.
            let resp = post(
                Some(r##"form-data; name="ignored"; filename="#kernel""##),
                None,
                b"k",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            assert_eq!(
                resp.headers()["location"],
                format!("{collection}/%23kernel").as_str(),
                "{tree:?}"
            );
            assert_eq!(
                resp.json::<Value>().await.unwrap(),
                serde_json::json!({ "id": "#kernel" }),
                "{tree:?}"
            );
            let resp = post(Some(r#"form-data; name="by-name""#), None, b"n")
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            assert_eq!(
                resp.json::<Value>().await.unwrap(),
                serde_json::json!({ "id": "by-name" }),
                "{tree:?}"
            );

            // No header, no name, or a name that is no URL segment: 400.
            for disposition in [
                None,
                Some("form-data"),
                Some(r#"form-data; filename="""#),
                Some(r#"form-data; filename="a/b""#),
                Some(r#"form-data; filename=".""#),
                Some(r#"form-data; filename="..""#),
            ] {
                let resp = post(disposition, None, b"x").await.unwrap();
                assert_eq!(
                    resp.status(),
                    reqwest::StatusCode::BAD_REQUEST,
                    "{tree:?}: {disposition:?}"
                );
                let body: Value = resp.json().await.unwrap();
                assert_eq!(body["error_code"], "incomplete-request", "{tree:?}");
            }
        }
        // Both collections are one update: the parts, newest bytes kept.
        let (_, list) = get_json(&server, &format!("{}/bulk-data", update_at(tree, &id))).await;
        let names: Vec<_> = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["part_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["manifest", "#kernel", "by-name"], "{tree:?}");
        assert!(
            backend
                .hook_log
                .lock()
                .contains(&"part:#kernel".to_string()),
            "{tree:?}"
        );

        // Parts are accepted while the update is registered or uploading.
        prepare(&server, tree, &id).await;
        let resp = http()
            .post(format!(
                "{}{}/bulk-data",
                server.base_url(),
                update_at(tree, &id)
            ))
            .header("content-disposition", r#"form-data; filename="late""#)
            .body("late")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
    }
}

/// `PUT {update}/bulk-data/{part_id}` is the legacy alias of the `POST`, the
/// part named by the path; it records `Content-Type` alike and answers 201, the
/// `ETag` and `{part_id, size, sha256, href}`. Served on both trees.
#[tokio::test]
async fn bulk_data_put_alias_per_tree() {
    for tree in Tree::ALL {
        let (server, _backend) = spawn_with("banked").await;
        let id = open_update(&server, tree).await;
        let part = format!("{}/bulk-data/%23image", update_at(tree, &id));
        let resp = http()
            .put(format!("{}{part}", server.base_url()))
            .header("content-type", "application/x-test")
            .body("0123456789")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        assert!(resp.headers().contains_key("etag"), "{tree:?}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["part_id"], "#image", "{tree:?}: {body}");
        assert_eq!(body["size"], 10, "{tree:?}: {body}");
        assert_eq!(body["href"], part.as_str(), "{tree:?}: {body}");
        assert!(
            body["sha256"].as_str().is_some_and(|h| h.len() == 64),
            "{tree:?}: {body}"
        );

        // The mimetype is recorded as with the POST form.
        let (_, list) = get_json(&server, &format!("{}/bulk-data", update_at(tree, &id))).await;
        match tree {
            Tree::V1 => assert_eq!(list["items"][0]["mimetype"], "application/x-test"),
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => assert_eq!(list["items"][0]["part_id"], "#image"),
        }
    }
}

// ---------------------------------------------------------------------------
// Verdict scope, delete while running, and component scope per tree
// ---------------------------------------------------------------------------

/// A per-update verdict (and force-rollback) on a member of a node transaction
/// is refused with 409 `precondition-not-fulfilled` before any state check
/// under `/v1`; the legacy tree accepts it as before. The scope is reported as
/// `x-update.verdict_scope` under `/v1` only.
#[tokio::test]
async fn per_update_verdicts_of_a_node_member() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        backend.node_scope.store(true, Ordering::SeqCst);
        let id = open_update(&server, tree).await;
        upload_part(&server, tree, &id, "manifest", b"banked").await;
        prepare_and_orchestrated_execute(&server, tree, &id).await;
        wait_for_substate(&server, tree, &id, "awaiting-verdict").await;
        *backend.flash_state.lock() = CoreFlashState::Activated;

        match tree {
            Tree::V1 => {
                let body = get_status(&server, tree, &id).await;
                assert_eq!(body["x-update"]["verdict_scope"], "node", "{tree:?}");
                let (_, component) = get_json(&server, &comp(tree)).await;
                assert_eq!(
                    component["capabilities"]["x-update"]["verdict_scope"], "node",
                    "{tree:?}"
                );
                for verb in [
                    "x-update-commit",
                    "x-update-rollback",
                    "x-ota-commit",
                    "x-ota-rollback",
                ] {
                    for path in [
                        x_update_path(tree, &id, verb),
                        format!("{}/{verb}", node_update_at(tree, &id)),
                    ] {
                        let resp = put(&server, &path).await;
                        assert_eq!(
                            resp.status(),
                            reqwest::StatusCode::CONFLICT,
                            "{tree:?}: {path}"
                        );
                        let body: Value = resp.json().await.unwrap();
                        assert_eq!(
                            body["error_code"], "precondition-not-fulfilled",
                            "{tree:?}: {path}"
                        );
                    }
                }
                let resp = put(&server, &format!("{}/x-ota-force-rollback", comp(tree))).await;
                assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "{tree:?}");
                // Nothing was decided.
                let body = get_status(&server, tree, &id).await;
                assert_eq!(body["status"], "inProgress", "{tree:?}");
                assert_eq!(body["x-ota-substate"], "awaiting-verdict", "{tree:?}");
                assert_eq!(
                    *backend.flash_state.lock(),
                    CoreFlashState::Activated,
                    "{tree:?}"
                );
            }
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => {
                let body = get_status(&server, tree, &id).await;
                assert!(body["x-update"].get("verdict_scope").is_none(), "{tree:?}");
                let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
                assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
                let body = poll_terminal(&server, tree, &id).await;
                assert_eq!(body["x-update"]["state"], "COMMITTED", "{tree:?}");
            }
        }
    }
}

/// Under `/v1` a `DELETE` while the update runs in phase execute (EXECUTING,
/// EXECUTED, COMMITTING, ROLLING_BACK) answers 405 and leaves it; the legacy
/// tree deletes it, aborting the running step. A settled update is deleted on
/// both.
#[tokio::test]
async fn delete_while_executing_per_tree() {
    for tree in Tree::ALL {
        let (server, backend, id) = banked_awaiting_verdict(tree).await;
        for activated in [false, true] {
            if activated {
                *backend.flash_state.lock() = CoreFlashState::Activated;
            }
            let resp = http()
                .delete(format!("{}{}", server.base_url(), update_at(tree, &id)))
                .send()
                .await
                .unwrap();
            match tree {
                Tree::V1 => {
                    assert_eq!(
                        resp.status(),
                        reqwest::StatusCode::METHOD_NOT_ALLOWED,
                        "{tree:?}: activated={activated}"
                    );
                    let body = get_status(&server, tree, &id).await;
                    assert_eq!(body["status"], "inProgress", "{tree:?}");
                }
                #[cfg(feature = "legacy-tree")]
                Tree::Legacy => {
                    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");
                    let (st, _) = get_json(&server, &update_at(tree, &id)).await;
                    assert_eq!(st, reqwest::StatusCode::NOT_FOUND, "{tree:?}");
                    break;
                }
            }
        }
        if tree == Tree::V1 {
            // Settled: deletable.
            let resp = put(&server, &x_update_path(tree, &id, "x-update-commit")).await;
            assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
            poll_terminal(&server, tree, &id).await;
            let resp = http()
                .delete(format!("{}{}", server.base_url(), update_at(tree, &id)))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT, "{tree:?}");
        }
    }
}

/// Bearer tokens that grant one component each: `token-dev1` the update
/// target, `token-other` another component.
struct ComponentTokens;

#[async_trait::async_trait]
impl Authorizer for ComponentTokens {
    async fn authorize(&self, req: &AccessRequest<'_>) -> Result<ClientContext, AuthError> {
        let scopes = match req.bearer {
            Some("Bearer token-dev1") => vec!["component:dev1".to_string()],
            Some("Bearer token-other") => vec!["component:other".to_string()],
            Some(_) => return Err("invalid token".into()),
            None => return Err("missing Authorization header".into()),
        };
        let ctx = ClientContext {
            subject: "tester".to_string(),
            scopes,
        };
        if let Some(component) = req.component {
            if !ctx.can_access_component(component) {
                return Err(AuthError::Forbidden(format!(
                    "client not authorized for component '{component}'"
                )));
            }
        }
        Ok(ctx)
    }
}

/// A client whose token does not grant the update's component is refused every
/// update verb, on the component and on the node-level collection: 403 under
/// `/v1`, 401 under the legacy tree.
#[tokio::test]
async fn update_verbs_outside_the_component_scope_are_refused() {
    for tree in Tree::ALL {
        let backend = Arc::new(MockBackend::new("dev1", "banked"));
        let mut backends = HashMap::new();
        backends.insert("dev1".to_string(), backend as Arc<dyn DiagnosticBackend>);
        let state = AppState::new(backends).with_authorizer(Arc::new(ComponentTokens));
        let server = TestServer::start(create_router(state))
            .await
            .expect("test server");
        let send = |method: reqwest::Method, path: String, token: &str| {
            let req = http()
                .request(method, format!("{}{path}", server.base_url()))
                .bearer_auth(token);
            async move { req.send().await.expect("request") }
        };

        let resp = send(
            reqwest::Method::POST,
            format!("{}/updates", comp(tree)),
            "token-dev1",
        )
        .await;
        // No body: the id is the client's, so this is /v1's server-made id or
        // the legacy tree's 400; register one with a body instead.
        drop(resp);
        let resp = http()
            .post(format!("{}{}/updates", server.base_url(), comp(tree)))
            .bearer_auth("token-dev1")
            .json(&serde_json::json!({ "id": "authz" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");

        let expected = match tree {
            Tree::V1 => reqwest::StatusCode::FORBIDDEN,
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => reqwest::StatusCode::UNAUTHORIZED,
        };
        for (method, path) in [
            (reqwest::Method::POST, format!("{}/updates", comp(tree))),
            (reqwest::Method::GET, update_at(tree, "authz")),
            (reqwest::Method::DELETE, update_at(tree, "authz")),
            (
                reqwest::Method::POST,
                format!("{}/bulk-data", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/bulk-data/manifest", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/prepare", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/execute", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/x-update-commit", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/x-ota-rollback", update_at(tree, "authz")),
            ),
            (
                reqwest::Method::GET,
                format!("{}/updates/authz/status", comp(tree)),
            ),
            // The node-level collection checks the update's component.
            (reqwest::Method::GET, node_update_at(tree, "authz")),
            (
                reqwest::Method::PUT,
                format!("{}/prepare", node_update_at(tree, "authz")),
            ),
            (
                reqwest::Method::PUT,
                format!("{}/x-update-commit", node_update_at(tree, "authz")),
            ),
        ] {
            let resp = send(method.clone(), path.clone(), "token-other").await;
            assert_eq!(resp.status(), expected, "{tree:?}: {method} {path}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(
                body["error_code"], "insufficient-access-rights",
                "{tree:?}: {method} {path}"
            );
        }
        // The granted client is served.
        let resp = send(reqwest::Method::GET, update_at(tree, "authz"), "token-dev1").await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{tree:?}");
    }
}

// ---------------------------------------------------------------------------
// URLs the update flow emits carry the served tree's base
// ---------------------------------------------------------------------------

fn note_location(resp: &reqwest::Response, found: &mut Vec<String>) {
    if let Some(location) = resp.headers().get("location") {
        found.push(location.to_str().unwrap().to_string());
    }
}

/// Every `Location` header and every href / absolute-path member of an update
/// answer is under the base of the tree the request came in on, and `/v1`
/// answers spell nothing in the legacy base (even though the mock backend's
/// own `href` is legacy-spelled).
#[tokio::test]
async fn update_urls_carry_the_trees_base() {
    for tree in Tree::ALL {
        let (server, backend) = spawn_with("banked").await;
        *backend.held.lock() = vec![held("pkg-held", HeldState::Executed, &[("kernel", 8)])];
        let mut found: Vec<String> = Vec::new();
        let base = server.base_url();

        // Component and node-level registration.
        let resp = register(&server, tree, serde_json::json!({ "id": "urls-1" })).await;
        note_location(&resp, &mut found);
        let body: Value = resp.json().await.unwrap();
        common::urls(&body, &mut found);
        let resp = http()
            .post(format!("{base}{}/updates", tree.server()))
            .json(&serde_json::json!({ "id": "urls-2", "target": "dev1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
        note_location(&resp, &mut found);
        common::urls(&resp.json().await.unwrap(), &mut found);

        // Uploads in both forms, on both collections.
        for (n, update) in [update_at(tree, "urls-1"), node_update_at(tree, "urls-2")]
            .iter()
            .enumerate()
        {
            let resp = http()
                .put(format!("{base}{update}/bulk-data/put-form-{n}"))
                .body("bytes")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            note_location(&resp, &mut found);
            common::urls(&resp.json().await.unwrap(), &mut found);
            let resp = http()
                .post(format!("{base}{update}/bulk-data"))
                .header(
                    "content-disposition",
                    format!(r#"attachment; filename="post-form-{n}""#),
                )
                .body("bytes")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "{tree:?}");
            note_location(&resp, &mut found);
            common::urls(&resp.json().await.unwrap(), &mut found);
        }

        // Details, status, part listings, catalog; of registered and held-only.
        for path in [
            update_at(tree, "urls-1"),
            format!("{}/status", update_at(tree, "urls-1")),
            format!("{}/bulk-data", update_at(tree, "urls-1")),
            format!("{}/bulk-data", node_update_at(tree, "urls-2")),
            node_update_at(tree, "urls-2"),
            update_at(tree, "pkg-held"),
            format!("{}/status", update_at(tree, "pkg-held")),
            format!("{}/bulk-data", update_at(tree, "pkg-held")),
            format!("{}/updates?origin=proximity", comp(tree)),
            format!("{}/updates?origin=proximity", tree.server()),
            comp(tree),
        ] {
            let (st, body) = get_json(&server, &path).await;
            assert_eq!(st, reqwest::StatusCode::OK, "{tree:?}: {path}");
            common::urls(&body, &mut found);
        }

        // The verbs' `Location`.
        for verb in ["prepare", "execute?x-ota-control=orchestrated"] {
            let resp = put(&server, &format!("{}/{verb}", update_at(tree, "urls-1"))).await;
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::ACCEPTED,
                "{tree:?}: {verb}"
            );
            note_location(&resp, &mut found);
            if verb == "prepare" {
                poll_terminal(&server, tree, "urls-1").await;
            } else {
                wait_for_substate(&server, tree, "urls-1", "awaiting-verdict").await;
            }
        }
        *backend.flash_state.lock() = CoreFlashState::Activated;
        let resp = put(&server, &x_update_path(tree, "urls-1", "x-update-commit")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED, "{tree:?}");
        note_location(&resp, &mut found);

        assert!(
            found.len() > 20,
            "{tree:?}: only {} urls: {found:?}",
            found.len()
        );
        for url in &found {
            assert!(url.starts_with(tree.base()), "{tree:?}: {url}");
            if tree == Tree::V1 {
                assert!(!url.contains("/vehicle/v1"), "{tree:?}: {url}");
            }
        }
    }
}
