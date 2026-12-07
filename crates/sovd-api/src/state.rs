//! Application state for the SOVD API

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use sovd_conv::DidStore;
use sovd_core::{DiagnosticBackend, NodeData, OperationExecution};
use sovd_uds::config::OutputConfig;

use crate::auth::{AuthContext, Authorizer};
use crate::error::ApiError;
use crate::handlers::subscriptions::SubscriptionManager;
use crate::topology::NodeTopology;

/// Bounded recent-executions cache keyed by `(component_id, op_id, exec_id)`.
///
/// UDS RoutineControl is synchronous: `start_operation` returns the
/// final state immediately; subsequent backend polls have nothing new
/// to report.  Storing the start result here lets `GET .../executions/
/// {exec_id}` return the captured `OperationExecution` for ~64 recent
/// executions per component, after which entries roll off.
#[derive(Default)]
pub struct OperationExecutionCache {
    inner: Mutex<HashMap<(String, String, String), OperationExecution>>,
    // FIFO order of keys for bounded eviction.
    order: Mutex<VecDeque<(String, String, String)>>,
}

const OPERATION_EXEC_CACHE_CAP: usize = 64;

impl OperationExecutionCache {
    pub fn record(&self, component_id: &str, op_id: &str, execution: OperationExecution) {
        let key = (
            component_id.to_string(),
            op_id.to_string(),
            execution.execution_id.clone(),
        );
        let mut order = self.order.lock();
        let mut inner = self.inner.lock();
        if inner.len() >= OPERATION_EXEC_CACHE_CAP {
            if let Some(evict) = order.pop_front() {
                inner.remove(&evict);
            }
        }
        order.push_back(key.clone());
        inner.insert(key, execution);
    }

    pub fn get(
        &self,
        component_id: &str,
        op_id: &str,
        exec_id: &str,
    ) -> Option<OperationExecution> {
        self.inner
            .lock()
            .get(&(
                component_id.to_string(),
                op_id.to_string(),
                exec_id.to_string(),
            ))
            .cloned()
    }
}

/// Per-component log configuration — Spec §7.21 `logs/config`.
///
/// Initialised on first read with server defaults; mutated by
/// `PUT .../logs/config`; cleared by `DELETE .../logs/config`.  Held
/// in-memory only — restart drops it back to defaults.
#[derive(Clone, Debug, Default)]
pub struct LogConfigStore(pub Arc<Mutex<HashMap<String, serde_json::Value>>>);

/// Per-component clear-data activity tracker.  Each entry is the
/// most-recently issued clear-data action's status (`idle`, `running`,
/// `completed`, `failed`).
#[derive(Clone, Debug, Default)]
pub struct ClearDataStatusStore(pub Arc<Mutex<HashMap<String, String>>>);

/// Identity for an update, scoped to its component.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UpdateKey {
    component_id: String,
    update_id: String,
}

impl UpdateKey {
    pub fn new(component_id: &str, update_id: &str) -> Self {
        Self {
            component_id: component_id.to_string(),
            update_id: update_id.to_string(),
        }
    }

    pub fn component_id(&self) -> &str {
        &self.component_id
    }

    pub fn update_id(&self) -> &str {
        &self.update_id
    }
}

/// Per-update tracking for the spec-compliant `/updates` collection.
///
/// F.D2 adds a thin wire alias over the existing flash backend; the
/// backend already manages session state (transfer_id is the truth)
/// but the new wire surfaces `/bulk-data/{part_id}` PUTs that the
/// backend has no first-class notion of.  This store remembers which
/// part ids the SOVD layer has accepted for each update so:
///
/// - `GET /updates/{id}/bulk-data` can enumerate them.
/// - `POST /updates/{id}/executions {verify}` can refuse if zero parts
///   have been uploaded (otherwise the backend would just succeed on an
///   empty session).
///
/// Held in memory only — survives no restart.  Entries roll off when
/// the update reaches a terminal state.
#[derive(Clone, Debug, Default)]
pub struct UpdatesStore(pub Arc<Mutex<HashMap<UpdateKey, UpdatesEntry>>>);

#[derive(Clone, Debug, Default)]
pub struct UpdatesEntry {
    pub component_id: String,
    /// Identifies this incarnation of a component/update entry across
    /// asynchronous registration and upload work.
    pub registration_token: uuid::Uuid,
    /// Number of bulk-data uploads currently awaiting backend completion.
    pub uploads_in_progress: usize,
    pub parts: Vec<UpdatePart>,
    pub manifest: Option<serde_json::Value>,
    /// Legacy `state` field for the /executions wire (kept for the
    /// deprecation window).  New callers should consult `phase` +
    /// `status` (ISO 17978-3 §7.18.7 / Table 270).
    pub state: UpdateState,
    /// ISO 17978-3 §7.18.7 lifecycle phase. `prepare` and `execute`
    /// run in sequence; status transitions within each phase.
    pub phase: Phase,
    /// ISO 17978-3 §7.18.7 status within the current phase.
    pub status: Status,
    /// Optional progress 0..100, populated by long-running tasks
    /// (prepare's bulk-data verify loop, execute's bank installation).
    pub progress: Option<u8>,
    /// Optional free-form description of the current step; intended
    /// for UI ("validating manifest", "writing bank_b/kernel", ...).
    pub step: Option<String>,
    /// Populated only when `status == Failed` per Table 270.  Carries
    /// the GenericError the originating task hit.
    pub error: Option<UpdateError>,
    /// Vendor-extension fine-grained execute-phase substate, used
    /// when control mode is orchestrated.  See
    /// `tasks/spec-aligned-updates-wire.md` §2.2.
    pub substate: Option<&'static str>,
    /// Component's declared `ResetKind`, captured from
    /// `get_activation_state()` once at register time (the component is
    /// idle then, so the call is cheap — never re-read per status-poll).
    /// Surfaced on the wire as `x-ota-reset-kind` so the campaign
    /// orchestrator can coalesce RT/host-os ECU resets. `None` when the
    /// backend doesn't report activation state at register.
    pub reset_kind: Option<sovd_core::ResetKind>,
    /// Backend's transfer_id, populated once `start_flash` runs.
    pub transfer_id: Option<String>,
    /// Abort handle for the in-flight prepare/execute task, so
    /// `DELETE /updates/{id}` can cancel it.  `None` when no task
    /// is running; cleared when a task completes.
    pub task_handle: Option<tokio::task::AbortHandle>,
    /// Watch channel for the orchestrator's trial verdict.  Sender
    /// is held here so `PUT /x-ota-commit` / `/x-ota-rollback` can
    /// post to it.  `None` in standard mode (Phase A behaviour);
    /// `Some` when `PUT /execute?x-ota-control=orchestrated` runs
    /// and the task pauses at `substate=awaiting-verdict`.
    pub verdict_tx: Option<tokio::sync::watch::Sender<Verdict>>,
    /// Whether the verdict's `commit_flash` / `rollback_flash` succeeded;
    /// written by the execute task with its final state after a verdict and
    /// read by [`AppState::deliver_verdict`]. Not on the wire.
    pub(crate) verdict_succeeded: bool,
}

/// Subset of `GenericError` (sovd-core) carried in `UpdatesEntry.error`.
/// Wire shape matches Table 16's `GenericError`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct UpdateError {
    pub error_code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
}

#[derive(Clone, Debug)]
pub struct UpdatePart {
    pub part_id: String,
    pub size: u64,
    pub sha256: String,
    /// The upload's `Content-Type`; `None` when the upload sent none.
    pub mimetype: Option<String>,
    /// Backend's file_id from `receive_package_stream`; needed by the
    /// `verify` step which calls `verify_package(file_id)` per part.
    pub file_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Registered,
    Uploading,
    Verified,
    Finalized,
    Committed,
    RolledBack,
    Aborted,
}

impl UpdateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Uploading => "uploading",
            Self::Verified => "verified",
            Self::Finalized => "finalized",
            Self::Committed => "committed",
            Self::RolledBack => "rolledback",
            Self::Aborted => "aborted",
        }
    }
}

/// ISO 17978-3 §7.18.7 Table 271 `Phase` enum. Wire literals come from
/// `as_str()` only — do not add a serde derive; two serialization paths
/// can drift.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Default — no phase started yet. Wire emits this until the
    /// first `PUT /prepare` or `PUT /automated`.
    #[default]
    Prepare,
    Execute,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Execute => "execute",
        }
    }
}

/// ISO 17978-3 §7.18.7 Table 273 `Status` enum.  Same four values for
/// both phases; semantics shift per phase per Table 273. Wire literals
/// come from `as_str()` only (camelCase per Table 270, e.g.
/// `inProgress`) — do not add a serde derive; two serialization paths
/// can drift.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    /// Phase hasn't started yet (initial state after register or
    /// transition into a new phase).
    #[default]
    Pending,
    InProgress,
    Failed,
    Completed,
}

/// Orchestrator's trial-verdict signal.  Used only when the execute
/// phase runs in `x-ota-control=orchestrated` mode (Phase B).  Sent
/// over the per-entry watch channel; the paused execute task wakes
/// when the verdict transitions from `Pending`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verdict {
    /// No verdict yet — the task remains paused.
    #[default]
    Pending,
    /// Orchestrator confirmed the trial succeeded; commit_flash.
    Commit,
    /// Orchestrator rejected the trial; rollback_flash.
    Rollback,
}

/// What [`AppState::deliver_verdict`] found and how it ended.
#[derive(Clone, Debug)]
pub enum WaitingVerdict {
    /// No update of the component waits for a verdict: none is registered,
    /// it has already settled (or another delivery claimed it first), or the
    /// process restarted and holds no entry; none is executing either (that
    /// is a `Conflict`). The caller acts on the backend itself.
    NoneWaiting,
    /// The waiting updates took the verdict and their tasks have settled it;
    /// one item per update, never empty.
    Settled(Vec<SettledUpdate>),
}

/// One update settled by [`AppState::deliver_verdict`]: the entry as its
/// execute task left it.
#[derive(Clone, Debug)]
pub struct SettledUpdate {
    pub update_id: String,
    /// `Committed` or `RolledBack` once settled as asked; a failed commit
    /// keeps the state it had and carries `error`.
    pub state: UpdateState,
    /// What the task recorded: `update-execution-failed` for a failed
    /// commit, `x-ota-verdict-rollback` for a rollback (its message says
    /// whether `rollback_flash` failed); `None` for a commit that succeeded.
    pub error: Option<UpdateError>,
    /// Whether the verdict was carried out: `commit_flash` succeeded (the
    /// state is `Committed`) or `rollback_flash` did.
    pub succeeded: bool,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "inProgress",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }
}

/// Capability-description content contributed by the embedding server, merged
/// into the ISO 17978-3 §7.5 document (`GET /vehicle/v1/docs` and the
/// entity-scoped `{entity}/docs`). Neutral: SOVDd attaches no meaning to the
/// contents. `paths` are OpenAPI Path Item Objects keyed by path template and
/// are scoped into entity docs by the same matching as native paths; `schemas`
/// are merged verbatim into `components/schemas`. Empty by default — a server
/// that registers nothing emits the identical document as before.
///
/// A path is best contributed tree-relative, in `tree_paths`: it is rendered
/// under the base of each tree the build serves. A `paths` key spelled under
/// the legacy base `/vehicle/v1` is read only with the `legacy-tree` feature
/// (deprecated); without it such a key is under no base.
#[derive(Clone, Debug, Default)]
pub struct CapabilityExtensions {
    /// Path templates (`{param}` form) → OpenAPI Path Item Object. One under
    /// a base (`/v1`; `/vehicle/v1` with `legacy-tree`) is rebased onto each
    /// served tree; any other is listed verbatim.
    pub paths: serde_json::Map<String, serde_json::Value>,
    /// Schema name → schema object, merged into `components/schemas`.
    pub schemas: serde_json::Map<String, serde_json::Value>,
    /// Like `paths`, for routes the embedder serves on `/v1` only: listed in
    /// `/v1` docs and never in `/vehicle/v1` ones. Set via [`Self::with_v1_paths`].
    pub v1_paths: serde_json::Map<String, serde_json::Value>,
    /// Path templates relative to the tree (what follows the base, starting
    /// with `/`, e.g. `/components/{id}/x`) → OpenAPI Path Item Object;
    /// rendered under each served tree's base. Set via [`Self::with_tree_paths`]
    /// or [`Self::from_tree_openapi`].
    pub tree_paths: serde_json::Map<String, serde_json::Value>,
}

impl CapabilityExtensions {
    /// Extract the `paths` object and `components/schemas` object from a
    /// serialized OpenAPI document (or fragment). Absent or non-object members
    /// contribute nothing.
    pub fn from_openapi(doc: &serde_json::Value) -> Self {
        let paths = doc
            .get("paths")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let schemas = doc
            .get("components")
            .and_then(|c| c.get("schemas"))
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        Self {
            paths,
            schemas,
            v1_paths: Default::default(),
            tree_paths: Default::default(),
        }
    }

    /// Like [`Self::from_openapi`], for a document whose `paths` keys are
    /// relative to the tree: they become [`Self::tree_paths`].
    pub fn from_tree_openapi(doc: &serde_json::Value) -> Self {
        let based = Self::from_openapi(doc);
        Self {
            tree_paths: based.paths,
            schemas: based.schemas,
            ..Self::default()
        }
    }

    /// These extensions with `v1_paths` (path templates, `{param}` form, →
    /// OpenAPI Path Item Object) contributed for `/v1` only (see
    /// [`Self::v1_paths`]). Builder-style consume + return.
    pub fn with_v1_paths(mut self, v1_paths: serde_json::Map<String, serde_json::Value>) -> Self {
        self.v1_paths = v1_paths;
        self
    }

    /// These extensions with `tree_paths` (path templates relative to the
    /// tree, `{param}` form, → OpenAPI Path Item Object) rendered on every
    /// served tree (see [`Self::tree_paths`]). Builder-style consume + return.
    pub fn with_tree_paths(
        mut self,
        tree_paths: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.tree_paths = tree_paths;
        self
    }

    /// True when nothing has been contributed.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
            && self.schemas.is_empty()
            && self.v1_paths.is_empty()
            && self.tree_paths.is_empty()
    }
}

/// Application state shared across all handlers
#[derive(Clone)]
pub struct AppState {
    /// Map of component ID to backend implementation
    backends: Arc<HashMap<String, Arc<dyn DiagnosticBackend>>>,
    /// DID conversion store (shared across all backends)
    did_store: Arc<DidStore>,
    /// Subscription manager
    pub subscription_manager: Arc<SubscriptionManager>,
    /// Output configs per component: component_id -> Vec<OutputConfig>
    output_configs: Arc<HashMap<String, Vec<OutputConfig>>>,
    /// Bounded cache of recent operation executions for `GET ../executions/{id}`.
    pub operation_executions: Arc<OperationExecutionCache>,
    /// Per-component logs/config persistence.
    pub log_config: LogConfigStore,
    /// Per-component clear-data activity status.
    pub clear_data_status: ClearDataStatusStore,
    /// Per-update part tracking for the `/updates` collection.
    pub updates: UpdatesStore,
    /// Client→SOVDd authentication context (JWT-bearer slice). Defaults to
    /// disabled (open surface); set via [`AppState::with_auth`].
    auth: Arc<dyn Authorizer>,
    /// Embedder-contributed capability-description content, merged into the
    /// §7.5 document. Empty by default; set via
    /// [`AppState::with_capability_extensions`].
    capability_extensions: Arc<CapabilityExtensions>,
    /// The node this server is on `/v1`, its backends the node's
    /// subcomponents; `None` keeps every backend a top-level component only.
    /// Set via [`AppState::with_node`].
    node: Option<Arc<NodeTopology>>,
    /// The node-level data items SOVDd serves under `/v1/data`; `None` leaves
    /// that path to the embedder. Set via [`AppState::with_node_data`].
    node_data: Option<Arc<dyn NodeData>>,
}

impl AppState {
    /// Create a new AppState with the given backends
    pub fn new(backends: HashMap<String, Arc<dyn DiagnosticBackend>>) -> Self {
        Self {
            backends: Arc::new(backends),
            did_store: Arc::new(DidStore::new()),
            subscription_manager: Arc::new(SubscriptionManager::new()),
            output_configs: Arc::new(HashMap::new()),
            operation_executions: Arc::new(OperationExecutionCache::default()),
            log_config: LogConfigStore::default(),
            clear_data_status: ClearDataStatusStore::default(),
            updates: UpdatesStore::default(),
            auth: Arc::new(AuthContext::default()),
            capability_extensions: Arc::new(CapabilityExtensions::default()),
            node: None,
            node_data: None,
        }
    }

    /// Create a new AppState with backends and an existing DidStore
    pub fn with_did_store(
        backends: HashMap<String, Arc<dyn DiagnosticBackend>>,
        did_store: Arc<DidStore>,
    ) -> Self {
        Self {
            backends: Arc::new(backends),
            did_store,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            output_configs: Arc::new(HashMap::new()),
            operation_executions: Arc::new(OperationExecutionCache::default()),
            log_config: LogConfigStore::default(),
            clear_data_status: ClearDataStatusStore::default(),
            updates: UpdatesStore::default(),
            auth: Arc::new(AuthContext::default()),
            capability_extensions: Arc::new(CapabilityExtensions::default()),
            node: None,
            node_data: None,
        }
    }

    /// Create a new AppState with backends, DidStore, and output configs
    pub fn with_output_configs(
        backends: HashMap<String, Arc<dyn DiagnosticBackend>>,
        did_store: Arc<DidStore>,
        output_configs: HashMap<String, Vec<OutputConfig>>,
    ) -> Self {
        Self {
            backends: Arc::new(backends),
            did_store,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            output_configs: Arc::new(output_configs),
            operation_executions: Arc::new(OperationExecutionCache::default()),
            log_config: LogConfigStore::default(),
            clear_data_status: ClearDataStatusStore::default(),
            updates: UpdatesStore::default(),
            auth: Arc::new(AuthContext::default()),
            capability_extensions: Arc::new(CapabilityExtensions::default()),
            node: None,
            node_data: None,
        }
    }

    /// Attach the client-authentication context (JWT-bearer slice).
    /// Builder-style consume + return.
    pub fn with_auth(mut self, auth: Arc<AuthContext>) -> Self {
        self.auth = auth;
        self
    }

    /// Attach a custom authorizer — the injection seam. An embedder (the
    /// machine-manager layer) provides an HSM-backed / capability-tiered
    /// implementation; standalone SOVDd uses the built-in [`AuthContext`] modes
    /// via [`AppState::with_auth`].
    pub fn with_authorizer(mut self, auth: Arc<dyn Authorizer>) -> Self {
        self.auth = auth;
        self
    }

    /// The authorizer, read by the auth middleware.
    pub fn auth(&self) -> &dyn Authorizer {
        self.auth.as_ref()
    }

    /// Attach embedder-contributed capability-description content, merged into
    /// the §7.5 document. Builder-style consume + return.
    pub fn with_capability_extensions(mut self, extensions: CapabilityExtensions) -> Self {
        self.capability_extensions = Arc::new(extensions);
        self
    }

    /// The embedder-contributed capability-description content, read by the
    /// §7.5 doc builder.
    pub fn capability_extensions(&self) -> &CapabilityExtensions {
        &self.capability_extensions
    }

    /// Serve the backends on `/v1` as the subcomponents of `node` only (see
    /// [`crate::topology`]). Refused when the node's id is not a plain path
    /// segment (RFC 3986 unreserved characters) or is also a backend's id. The
    /// router the state ends up in has to be wrapped in
    /// [`crate::with_node_topology`].
    pub fn with_node(mut self, node: NodeTopology) -> Result<Self, String> {
        let id = node.id();
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return Err(format!(
                "node id '{id}' is not a path segment of letters, digits, '-', '.', '_' or '~'"
            ));
        }
        if self.backends.contains_key(id) {
            return Err(format!(
                "node id '{id}' is also a component's id; the node and its subcomponents need \
                 ids of their own"
            ));
        }
        self.node = Some(Arc::new(node));
        Ok(self)
    }

    /// The node this server is on `/v1`, if one is configured.
    pub fn node(&self) -> Option<&Arc<NodeTopology>> {
        self.node.as_ref()
    }

    /// Serve `node_data`'s items as the node-level data items on `/v1`:
    /// `GET /v1/data/{id}` reads one, `GET /v1/data` lists them with the
    /// node-level items of the capability extensions. Builder-style consume +
    /// return.
    pub fn with_node_data(mut self, node_data: Arc<dyn NodeData>) -> Self {
        self.node_data = Some(node_data);
        self
    }

    /// The node-level data items, if a provider is set.
    pub fn node_data(&self) -> Option<&Arc<dyn NodeData>> {
        self.node_data.as_ref()
    }

    /// Create AppState from a single backend (for simple single-entity servers)
    pub fn single(id: impl Into<String>, backend: Arc<dyn DiagnosticBackend>) -> Self {
        let mut backends = HashMap::new();
        backends.insert(id.into(), backend);
        Self::new(backends)
    }

    /// Get a backend by component ID
    pub fn get_backend(&self, component_id: &str) -> Result<&Arc<dyn DiagnosticBackend>, ApiError> {
        self.backends
            .get(component_id)
            .ok_or_else(|| ApiError::NotFound(format!("Component not found: {}", component_id)))
    }

    /// List all component IDs
    pub fn component_ids(&self) -> Vec<&String> {
        self.backends.keys().collect()
    }

    /// Get all backends
    pub fn backends(&self) -> &HashMap<String, Arc<dyn DiagnosticBackend>> {
        &self.backends
    }

    /// Get the DID store
    pub fn did_store(&self) -> &DidStore {
        &self.did_store
    }

    /// Get the DID store Arc (for sharing)
    pub fn did_store_arc(&self) -> Arc<DidStore> {
        self.did_store.clone()
    }

    /// Deliver an embedder's `verdict` (`Commit` or `Rollback`) to every
    /// update of `component_id` that waits for one after an orchestrated
    /// execute, and wait until their execute tasks have settled it. This is
    /// the settle path of an embedder's node operation (docs/x-update.md,
    /// "Per node"): it is not refused for a member of a node transaction, and
    /// afterwards the members' status reads COMMITTED or ROLLED_BACK as if a
    /// per-update verdict had been posted. No route serves it.
    ///
    /// Several updates of one component can wait at once (SOVDd keeps one
    /// entry per update id and leaves sessions to the backend, whose
    /// `commit_flash` / `rollback_flash` act on the whole component); each
    /// takes the verdict and is reported.
    ///
    /// While an update of the component is still executing (its execute
    /// task has not yet reached `awaiting-verdict`) the call is
    /// `ApiError::Conflict` and nothing is claimed, also when others wait:
    /// acting on the backend directly then would race that task.
    /// `Commit` requires the backend's activation state `Activated`, else
    /// `ApiError::Conflict` and nothing is claimed; `Rollback` has no
    /// precondition; `Pending` is `ApiError::BadRequest`. Of two concurrent
    /// deliveries only one claims an update; the other answers
    /// [`WaitingVerdict::NoneWaiting`]. A failing backend call is not an
    /// `Err`: it is in the settled update's `error`, as the status shows it.
    /// No time limit: the call returns when the backend calls do.
    pub async fn deliver_verdict(
        &self,
        component_id: &str,
        verdict: Verdict,
    ) -> Result<WaitingVerdict, ApiError> {
        crate::handlers::updates::deliver_verdict(self, component_id, verdict).await
    }

    /// Start the execute of `component_id`'s prepared update, as a `/v1`
    /// client's `PUT …/execute` would (orchestrated; the backend's
    /// `execute_members` applies). Returns the update id. This is the arming
    /// path of an embedder's node operation (docs/x-update.md, "Per node"):
    /// the members' updates then read EXECUTING as after a per-update
    /// execute. No route serves it, and no client scope is checked: the
    /// embedder authorizes its own route.
    ///
    /// The update is the component's only one that is prepared, failed in
    /// execute, or already executing; one already executing is accepted
    /// without effect, as a repeated execute is. With none the call is
    /// `ApiError::NotFound`, with several `ApiError::Conflict`; otherwise it
    /// answers what the route would (e.g. `ApiError::Conflict` when the
    /// backend's `execute_members` refuses). It returns once the execute has
    /// started, not when it waits for its verdict.
    pub async fn execute_prepared(&self, component_id: &str) -> Result<String, ApiError> {
        crate::handlers::updates::execute_prepared(self, component_id).await
    }

    /// Get the output config for a specific component and output
    pub fn get_output_config(&self, component_id: &str, output_id: &str) -> Option<&OutputConfig> {
        self.output_configs
            .get(component_id)
            .and_then(|configs| configs.iter().find(|c| c.id == output_id))
    }

    /// Get all output configs for a component
    pub fn get_output_configs(&self, component_id: &str) -> Option<&Vec<OutputConfig>> {
        self.output_configs.get(component_id)
    }
}

#[cfg(test)]
mod tests {
    use super::{Phase, Status, UpdateState};

    // These literals ARE the frozen ISO 17978-3 wire format (Tables
    // 270/271/273), consumed by e.g. `GET /updates/{id}/status`. Now that
    // the redundant serde derives are gone from `Phase` and `Status`,
    // `as_str()` is the single serialization source — pin every variant
    // here so a drifted literal fails loudly instead of silently breaking
    // spec conformance. In particular `"inProgress"` is camelCase per the
    // spec, not snake_case — do not "fix" it to `in_progress`.

    #[test]
    fn update_state_wire_literals() {
        assert_eq!(UpdateState::Registered.as_str(), "registered");
        assert_eq!(UpdateState::Uploading.as_str(), "uploading");
        assert_eq!(UpdateState::Verified.as_str(), "verified");
        assert_eq!(UpdateState::Finalized.as_str(), "finalized");
        assert_eq!(UpdateState::Committed.as_str(), "committed");
        assert_eq!(UpdateState::RolledBack.as_str(), "rolledback");
        assert_eq!(UpdateState::Aborted.as_str(), "aborted");
    }

    #[test]
    fn phase_wire_literals() {
        assert_eq!(Phase::Prepare.as_str(), "prepare");
        assert_eq!(Phase::Execute.as_str(), "execute");
    }

    #[test]
    fn status_wire_literals() {
        assert_eq!(Status::Pending.as_str(), "pending");
        assert_eq!(Status::InProgress.as_str(), "inProgress");
        assert_eq!(Status::Failed.as_str(), "failed");
        assert_eq!(Status::Completed.as_str(), "completed");
    }
}
