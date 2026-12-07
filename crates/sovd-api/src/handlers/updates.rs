//! Spec-compliant `/updates` collection — ISO 17978-3 §7.13 (UpdateStatusBody).
//!
//! F.D2 is a thin alias over the existing /files + /flash backend with
//! the SOVD layer doing the bookkeeping that the spec wire expects.
//! Multipart-inline transport only — URL-ref is F.D7.
//!
//! Wire → backend mapping:
//!
//! | Wire verb                       | Backend |
//! |---------------------------------|---------|
//! | `POST /updates`                 | (none — SOVD-side allocation of update_id) |
//! | `POST /bulk-data`               | `receive_package_part` (returns file_id, recorded per part) |
//! | `PUT /bulk-data/{part_id}`      | same; legacy alias of `POST /bulk-data` |
//! | `GET /bulk-data/{part_id}`      | `read_part(file_id)`, streamed back |
//! | `POST /executions {verify}`     | `verify_package` per part, then `start_flash` (allocates transfer_id) |
//! | `POST /executions {finalize}`   | `finalize_flash` + `activate` |
//! | `POST /executions {commit}`     | `commit_flash` |
//! | `POST /executions {rollback}`   | `rollback_flash` |
//! | `POST /executions {abort}`      | `abort_flash(transfer_id)` if known; SOVD state cleared |
//! | `DELETE /updates/{id}`          | same as abort |
//!
//! The dispatcher / per-part SUIT awareness arrives in F.D3.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::StreamExt;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sovd_core::{
    HeldState, HeldUpdate, PackageStream, TransferMode, UpdatePackageContext,
    UpdatePackageDescriptor, UpdatePartRef, VerdictScope,
};
use uuid::Uuid;

use crate::auth::ClientContext;
use crate::error::ApiError;
use crate::state::{
    AppState, Phase, SettledUpdate, Status, UpdateKey, UpdatePart, UpdateState, UpdatesEntry,
    Verdict, WaitingVerdict,
};
use crate::Tree;

/// Reserved update-package id (§7.18.1.5). On servers that self-select,
/// `GET /updates/autonomous` resolves to a concrete installable id; SOVDd
/// performs no self-governed selection, so `autonomous` is never a real
/// package and is refused as a registrable installable id.
const AUTONOMOUS_PACKAGE_ID: &str = "autonomous";

/// Percent-encode set for a package-id (or part-id) URL path segment. Mirrors
/// the client's `PART_SEGMENT_ENCODE` so server-emitted hrefs round-trip ids
/// carrying reserved chars (e.g. SUIT ids like `#kernel`).
const ID_SEGMENT_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'/')
    .add(b'%');

/// Percent-encode an id for safe interpolation into an href/Location path.
fn enc(segment: &str) -> String {
    utf8_percent_encode(segment, ID_SEGMENT_ENCODE).to_string()
}

/// The `/updates` collection a request came in on. The hrefs and Locations a
/// handler emits are rooted at it, so a client can follow them on the
/// collection it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdatePath {
    /// `{base}/components/{component_id}/updates`.
    Component,
    /// `{base}/updates`, the node-level alias (see [`register_node_update`]).
    Node,
}

impl UpdatePath {
    /// The collection's URL for an update on `component_id` under `tree`.
    fn collection(self, tree: Tree, component_id: &str) -> String {
        match self {
            Self::Component => format!("{}/updates", tree.component(component_id)),
            Self::Node => format!("{}/updates", tree.server()),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// Body for `POST /updates`.
///
/// `manifest` is the wire-level update description (not the raw SUIT
/// envelope — the envelope arrives in /bulk-data parts).  F.D2 records
/// it and echoes it back; F.D3 adds the optional `target` field which
/// the SOVD dispatcher validates against the path's component_id and
/// rejects on mismatch with HTTP 415.
///
/// Other manifest fields (parts list, version, security_ver, ...) are
/// not yet consumed at the SOVD layer; they ride along for the
/// downstream backend.
#[derive(Debug, Deserialize, Default)]
pub struct RegisterUpdateRequest {
    /// Client-declared stable package id (§7.18 Table 261 `id`). When present
    /// it becomes the catalog key / URL id. Absent (or null): under `/v1` the
    /// server mints a UUID (§7.18.9); the legacy tree refuses it (400). An
    /// empty string and the reserved id `autonomous` (§7.18.1.5) are refused
    /// (400) on both trees.
    #[serde(default)]
    pub id: Option<String>,
    /// Optional component id the manifest is addressed to.  When
    /// present, MUST match the path's `{component_id}` — otherwise the
    /// server returns 415 Unsupported Media Type before allocating an
    /// update_id.  Absent means "trust the path" (F.D2 behaviour).  On the
    /// node-level collection (`POST {base}/updates`) it is required and
    /// names the component to register on.
    #[serde(default)]
    pub target: Option<String>,
    /// Pass-through register document.  The §7.18.3 descriptor default impl
    /// reads declared `update_name`/`size`/`automated`/`notes`/`duration`/
    /// `preconditions` from it; a format-aware backend may parse more.
    #[serde(default)]
    pub manifest: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct RegisterUpdateResponse {
    /// §7.18.9 Table 277 `id`; same value as `update_id`.
    pub id: String,
    /// Pre-Table-277 name of `id`, kept for existing clients.
    pub update_id: String,
    pub href: String,
    pub bulk_data_href: String,
    pub executions_href: String,
}

/// `GET /updates` — ISO 17978-3 §7.18.2 Table 257: a catalog of update
/// package ids. (`autonomous` is included only on servers that self-select;
/// SOVDd does not, so it never appears here.)
#[derive(Debug, Serialize)]
pub struct UpdatesListResponse {
    pub items: Vec<String>,
}

/// ISO 17978-3 §7.18.7 Table 270 — body of `GET /updates/{id}/status`.
#[derive(Debug, Serialize)]
pub struct UpdateStatusBody {
    pub phase: &'static str,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<crate::state::UpdateError>,
    /// Vendor extension; populated only when control mode is
    /// orchestrated (Phase B).
    #[serde(rename = "x-ota-substate", skip_serializing_if = "Option::is_none")]
    pub substate: Option<&'static str>,
    /// Vendor extension (ISO 17978-3 §5.4.5 permits `x-<ext>-` fields):
    /// the component's declared `ResetKind` from its `ActivationState`,
    /// captured at register time and refreshed after activation. Lets the campaign orchestrator
    /// route RT/host-os components through a coalesced ECU reset instead
    /// of defaulting every component to `Local`.
    #[serde(rename = "x-ota-reset-kind", skip_serializing_if = "Option::is_none")]
    pub reset_kind: Option<sovd_core::ResetKind>,
    /// Vendor extension: the x-update view of this update — a verb-named
    /// state plus the reset kind. Filled for every update (a view, not a
    /// mode). See `docs/x-update.md`.
    #[serde(rename = "x-update", skip_serializing_if = "Option::is_none")]
    pub x_update: Option<XUpdateStatus>,
}

/// `x-update` member of [`UpdateStatusBody`].
#[derive(Debug, Clone, Serialize)]
pub struct XUpdateStatus {
    pub state: XUpdateState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_kind: Option<XUpdateResetKind>,
    /// The component the update is registered on (`/v1` only, see
    /// [`x_update_target`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// How the update is settled (`/v1` only, see
    /// [`x_update_verdict_scope`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict_scope: Option<XUpdateVerdictScope>,
}

/// Body of `GET /updates/{id}`: the §7.18.3 Table 261 descriptor plus, under
/// `/v1`, the `x-update` vendor member naming the update's component.
#[derive(Debug, Serialize)]
pub struct UpdateDetail {
    #[serde(flatten)]
    pub descriptor: UpdatePackageDescriptor,
    #[serde(rename = "x-update", skip_serializing_if = "Option::is_none")]
    pub x_update: Option<XUpdateTarget>,
}

/// `x-update` member of [`UpdateDetail`].
#[derive(Debug, Serialize)]
pub struct XUpdateTarget {
    pub target: String,
    /// How the update is settled (`/v1` only, see
    /// [`x_update_verdict_scope`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict_scope: Option<XUpdateVerdictScope>,
}

/// `x-update.target`: the component an update is registered on, which a
/// node-level client cannot read from the URL. Served under `/v1` only; the
/// legacy tree keeps its bodies as they were.
fn x_update_target(tree: Tree, component_id: &str) -> Option<String> {
    (tree == Tree::V1).then(|| component_id.to_string())
}

/// `x-update.verdict_scope`: whether an update on `backend`'s component is
/// settled by its own verdict verbs or only by the node operation. Served
/// under `/v1` only; the legacy tree keeps its bodies as they were.
pub(crate) fn x_update_verdict_scope(
    tree: Tree,
    backend: &dyn sovd_core::DiagnosticBackend,
) -> Option<XUpdateVerdictScope> {
    (tree == Tree::V1).then(|| backend.verdict_scope().into())
}

/// `x-update.transfer`: the transfer modes `backend`'s executor supports,
/// preferred first, as the backend states them. Served under `/v1` only; the
/// legacy tree keeps its bodies as they were.
pub(crate) fn x_update_transfer(
    tree: Tree,
    backend: &dyn sovd_core::DiagnosticBackend,
) -> Option<Vec<TransferMode>> {
    (tree == Tree::V1).then(|| backend.update_transfer())
}

/// `x-update.verdict_scope`: how this update is settled.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum XUpdateVerdictScope {
    /// Settled by its own `x-update-commit` / `x-update-rollback` verbs.
    Update,
    /// A member of a node transaction, settled only by the node operations.
    Node,
}

impl From<sovd_core::VerdictScope> for XUpdateVerdictScope {
    fn from(scope: sovd_core::VerdictScope) -> Self {
        match scope {
            sovd_core::VerdictScope::Update => Self::Update,
            sovd_core::VerdictScope::Node => Self::Node,
        }
    }
}

/// Verb-named lifecycle state carried in `x-update.state`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum XUpdateState {
    /// Legacy-tree name of the registered state; `/v1` renders it as
    /// [`XUpdateState::Registered`] (see [`XUpdateState::for_tree`]).
    Ready,
    /// `/v1` name of the registered state. Never derived, only rendered.
    Registered,
    Preparing,
    Prepared,
    Executing,
    Executed,
    Committing,
    Committed,
    RollingBack,
    RolledBack,
    Failed,
}

impl XUpdateState {
    /// The state as rendered under `tree`: `/v1` names the registered state
    /// `REGISTERED`, the legacy tree keeps `READY`.
    fn for_tree(self, tree: Tree) -> Self {
        match (tree, self) {
            (Tree::V1, Self::Ready) => Self::Registered,
            (_, state) => state,
        }
    }
}

/// `x-update.reset_kind`: what has to restart for the update to take effect.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum XUpdateResetKind {
    None,
    Component,
    Node,
}

impl From<sovd_core::ResetKind> for XUpdateResetKind {
    fn from(kind: sovd_core::ResetKind) -> Self {
        match kind {
            sovd_core::ResetKind::None => Self::None,
            sovd_core::ResetKind::Local => Self::Component,
            sovd_core::ResetKind::RequiresEcuReset => Self::Node,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BulkDataListResponse {
    pub items: Vec<PartStatusEntry>,
}

/// One part of `GET /updates/{id}/bulk-data`. Under `/v1` it also carries
/// the §7.20 Table 298 `BulkDataDescriptor` members (`id`, `mimetype`,
/// `size`, `hash`, `hash_algorithm`); the legacy tree keeps the pre-Table-298
/// shape.
#[derive(Debug, Serialize)]
pub struct PartStatusEntry {
    /// Table 298 `id`: the part name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Table 298 `mimetype`: the upload's `Content-Type`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mimetype: Option<String>,
    pub part_id: String,
    pub size: u64,
    pub sha256: String,
    /// Table 298 `hash` (same value as `sha256`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Table 298 `hash_algorithm` of `hash`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_algorithm: Option<&'static str>,
    /// Absent for a part the executor holds but this server never received.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// Whether the executor holds this part, matched by name (`name` or
    /// `#name`), not by hash: the executor's digest is of the stored part,
    /// `sha256` here is of the uploaded one.
    pub present: bool,
}

#[derive(Debug, Serialize)]
pub struct PartUploadResponse {
    pub part_id: String,
    pub size: u64,
    pub sha256: String,
    pub href: String,
}

/// Body of `POST /updates/{id}/bulk-data` — §7.20 Table 303.
#[derive(Debug, Serialize)]
pub struct PartCreatedResponse {
    pub id: String,
}

/// `PUT /updates/{id}/execute` query parameters.
///
/// `x-ota-control=orchestrated` opts the request into the Phase B
/// orchestrated-extension flow: the execute task pauses post-activation
/// at `substate=awaiting-verdict` and waits for the orchestrator to
/// issue `PUT /x-ota-commit` or `/x-ota-rollback` before transitioning
/// to a terminal status.  On `/v1` every execute is orchestrated: x-update
/// has no request parameter, the parameter is the x-ota alias and may be
/// left out; any value but those in [`EXECUTE_CONTROL`] → 400
/// `incomplete-request`.  On the legacy tree, absent or any other value →
/// standard server-driven flow (Phase A behaviour, deprecated).
///
/// `tasks/spec-aligned-updates-wire.md` §2.2.
#[derive(Debug, Deserialize, Default)]
pub struct ExecuteQuery {
    #[serde(rename = "x-ota-control", default)]
    pub control: Option<String>,
}

/// The `x-ota-control` values `PUT /v1/.../execute` accepts besides none:
/// this server settles an update only on the tester's verdict.
pub(crate) const EXECUTE_CONTROL: &[&str] = &["orchestrated"];

impl ExecuteQuery {
    fn is_orchestrated(&self) -> bool {
        self.control.as_deref() == Some("orchestrated")
    }

    /// Whether the execute runs orchestrated on `tree`: always on `/v1`
    /// (where only an unaccepted value is refused), on request on the
    /// legacy tree.
    fn orchestrated_on(&self, tree: Tree) -> bool {
        tree == Tree::V1 || self.is_orchestrated()
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// POST /vehicle/v1/components/{component_id}/updates
pub async fn register_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path(component_id): Path<String>,
    body: Option<Json<RegisterUpdateRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    register(state, tree, component_id, req, UpdatePath::Component).await
}

/// Register `req` on `component_id`. On the node-level collection (`at`) the
/// id must also be free on every other component; on `component_id` itself
/// the component collection's rule applies.
async fn register(
    state: AppState,
    tree: Tree,
    component_id: String,
    req: RegisterUpdateRequest,
    at: UpdatePath,
) -> Result<(StatusCode, HeaderMap, Json<RegisterUpdateResponse>), ApiError> {
    // Verify the component exists before allocating an id.
    let backend = state.get_backend(&component_id)?;

    // F.D3 dispatcher target validation.  If the manifest carries an
    // explicit `target`, it MUST match the addressed component.  We
    // reject the mismatch up-front with 415 so the caller doesn't burn
    // bandwidth uploading a payload the backend would refuse anyway.
    if let Some(target) = req.target.as_deref() {
        if target != component_id {
            return Err(ApiError::UnsupportedMediaType(format!(
                "manifest target {:?} does not match addressed component {:?}",
                target, component_id
            )));
        }
    }

    // A requested package id (Table 261 `id`) becomes the catalog key
    // verbatim. Without one, `/v1` mints a UUID (§7.18.9: the server creates
    // the id); the legacy tree keeps refusing it. An empty id is malformed on
    // both trees. `autonomous` is reserved (§7.18.1.5) and cannot be
    // registered as an installable package.
    let update_id = match req.id.as_deref() {
        Some(AUTONOMOUS_PACKAGE_ID) => {
            return Err(ApiError::BadRequest(
                "'autonomous' is a reserved update-package id and cannot be registered \
                 (§7.18.1.5)"
                    .into(),
            ));
        }
        Some(id) if !id.is_empty() => id.to_string(),
        None if tree == Tree::V1 => Uuid::new_v4().to_string(),
        _ => {
            return Err(ApiError::BadRequest(
                "a registration carries the client's update id".into(),
            ))
        }
    };
    let manifest = req.manifest;
    let key = UpdateKey::new(&component_id, &update_id);
    let registration_token = Uuid::new_v4();

    // Collision handling on a (now possibly client-stable) id, scoped to the
    // component. A still-active package → 409 update-process-in-progress
    // (C-111). A terminal or untouched-Registered entry → tear down any
    // residue and replace (idempotent re-flash). Insert the replacement while
    // holding the same lock so a concurrent registration sees the reservation.
    let prior = {
        let mut store = state.updates.0.lock();
        if at == UpdatePath::Node {
            if let Some(owner) = store
                .keys()
                .find(|k| k.update_id() == update_id && k.component_id() != component_id)
            {
                return Err(duplicate_node_id(&update_id, owner.component_id()));
            }
        }
        let prior = if let Some(entry) = store.get(&key) {
            let terminal = matches!(
                entry.state,
                UpdateState::Committed | UpdateState::RolledBack | UpdateState::Aborted
            ) || entry.status == Status::Failed;
            let untouched = entry.state == UpdateState::Registered
                && entry.status == Status::Pending
                && entry.uploads_in_progress == 0
                && entry.substate.is_none();
            if !(terminal || untouched) {
                return Err(ApiError::UpdateInProgress(format!(
                    "update package {update_id:?} on {component_id:?} is in progress; \
                     finish, abort, or roll it back before re-registering"
                )));
            }
            Some((entry.transfer_id.clone(), entry.task_handle.clone()))
        } else {
            None
        };
        store.insert(
            key.clone(),
            UpdatesEntry {
                component_id: component_id.clone(),
                registration_token,
                uploads_in_progress: 0,
                parts: Vec::new(),
                manifest,
                state: UpdateState::Registered,
                phase: Phase::default(),
                status: Status::InProgress,
                progress: None,
                step: Some("registering".into()),
                error: None,
                substate: None,
                reset_kind: None,
                transfer_id: None,
                task_handle: None,
                verdict_tx: None,
                verdict_succeeded: false,
            },
        );
        prior
    };
    if let Some((prior_tid, prior_task)) = prior {
        // Replaceable: tear down any residue after reserving the key.
        if let Some(handle) = prior_task {
            handle.abort();
        }
        if let Some(tid) = prior_tid {
            let _ = backend.abort_flash(&tid).await;
        }
    }

    // Open the backend's flash session up-front. Backends such as
    // `VmBackend` need to be in their `AwaitingManifest` state
    // before the first `receive_package_stream` call, otherwise the
    // upload falls into the "legacy integrated envelope" path that
    // doesn't run the staging pipeline. Calling start_flash here
    // mirrors the legacy /flash wire's ordering (start_flash →
    // upload → finalize) while keeping /updates' separate endpoints.
    //
    // Best-effort: backends that don't preallocate (`NotSupported`) or
    // that require an already-verified package (tier-1 supplier
    // pattern in `ManagedEcuBackend`, errors with `InvalidRequest`)
    // simply skip this step. The actual flash session will be opened
    // later when the package is ready (during the /executions wire's
    // `verify` action or at `PUT /prepare`).
    match backend.note_update_id(&update_id).await {
        Ok(()) | Err(sovd_core::BackendError::NotSupported(_)) => {}
        Err(e) => {
            remove_registration(&state, &key, registration_token);
            return Err(e.into());
        }
    }
    let transfer_id = match backend.start_flash().await {
        Ok(tid) => Some(tid),
        // Backends that don't preallocate (`NotSupported`), or that require an
        // already-verified package (`InvalidRequest`, the tier-1 supplier
        // pattern), legitimately skip this step — the session opens later at
        // verify/prepare.
        Err(sovd_core::BackendError::NotSupported(_))
        | Err(sovd_core::BackendError::InvalidRequest(_)) => None,
        // Any other error is real — surface it. In particular `Busy` (409) means
        // the bank set is in trial mode and must be committed/rolled back first;
        // falling through here would let the later bulk-data PUT hit the
        // unguarded legacy path and wipe the rollback bank.
        Err(e) => {
            remove_registration(&state, &key, registration_token);
            return Err(e.into());
        }
    };

    // Capture the component's declared ResetKind while it's idle (cheap
    // here; `get_activation_state` can be slow mid-flash, so we never
    // re-read it per status-poll — only once more, right after
    // activation). Surfaced on the wire as `x-ota-reset-kind` for the
    // campaign orchestrator. Done before
    // taking the `state.updates` lock — never `.await` while holding it.
    let reset_kind = backend
        .get_activation_state()
        .await
        .ok()
        .map(|a| a.reset_kind);

    let finalized = {
        let mut store = state.updates.0.lock();
        match store.get_mut(&key) {
            Some(entry) if entry.registration_token == registration_token => {
                entry.status = Status::Pending;
                entry.step = None;
                entry.reset_kind = reset_kind;
                entry.transfer_id = transfer_id.clone();
                true
            }
            _ => false,
        }
    };
    if !finalized {
        if let Some(tid) = transfer_id {
            let _ = backend.abort_flash(&tid).await;
        }
        return Err(ApiError::Conflict(format!(
            "update registration {update_id:?} was deleted or replaced during backend setup"
        )));
    }

    let base = format!("{}/{}", at.collection(tree, &component_id), enc(&update_id));
    let resp = RegisterUpdateResponse {
        id: update_id.clone(),
        update_id: update_id.clone(),
        href: base.clone(),
        bulk_data_href: format!("{base}/bulk-data"),
        executions_href: format!("{base}/executions"),
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&base)
            .map_err(|e| ApiError::Internal(format!("bad Location header: {e}")))?,
    );

    Ok((StatusCode::CREATED, headers, Json(resp)))
}

/// `GET /updates` query (§7.18.2 / Table 255). `origin` (Table 254) selects
/// the environment; `target-version` is accepted for wire-compat (SOVDd's
/// staged packages are version-pinned by their manifest, not filtered here).
#[derive(Debug, Deserialize, Default)]
pub struct ListUpdatesQuery {
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(rename = "target-version", default)]
    pub target_version: Option<String>,
}

/// Validate a Table 254 `UpdateOrigins` token and report whether SOVDd's
/// (proximity-origin) staged catalog applies. `None` defaults to `remote`
/// (Table 255) → not applicable. The reserved `x-sovd-` prefix and malformed
/// tokens are rejected with 400 (§7.18.1.2 / C-026).
fn origin_lists_catalog(raw: Option<&str>) -> Result<bool, ApiError> {
    let Some(value) = raw else {
        return Ok(false); // default `remote` — no SOVDd-pulled remote catalog
    };
    match value {
        "remote" => Ok(false),
        "proximity" => Ok(true),
        other if other.starts_with("x-sovd-") => Err(ApiError::BadRequest(format!(
            "origin {other:?} uses the reserved x-sovd- prefix (§7.18.1.2)"
        ))),
        other
            if other.starts_with("x-")
                && other.matches('-').count() >= 2
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
        {
            Ok(true) // custom x-<ext>- origin: workshop-defined → applies
        }
        other => Err(ApiError::BadRequest(format!(
            "origin {other:?} is not a valid UpdateOrigins value \
             (remote|proximity|x-<ext>-<name>)"
        ))),
    }
}

/// GET /vehicle/v1/components/{component_id}/updates — §7.18.2 Table 257.
/// Returns the catalog of update-package ids (strings) for this component.
pub async fn list_updates(
    State(state): State<AppState>,
    Path(component_id): Path<String>,
    Query(query): Query<ListUpdatesQuery>,
) -> Result<Json<UpdatesListResponse>, ApiError> {
    let backend = state.get_backend(&component_id)?;

    // SOVDd's `/updates` tracks workshop-pushed (proximity) staging sessions;
    // there is no server-pulled `remote` catalog, so a `remote` query (the
    // Table 255 default) lists nothing (200, C-044).
    if !origin_lists_catalog(query.origin.as_deref())? {
        return Ok(Json(UpdatesListResponse { items: Vec::new() }));
    }

    let mut items: Vec<String> = state
        .updates
        .0
        .lock()
        .iter()
        .filter(|(key, _)| key.component_id() == component_id)
        .map(|(key, _)| key.update_id().to_string())
        .collect();
    // The executor's held updates survive a server restart; list them too.
    items.extend(held_updates(backend).await?.into_iter().map(|h| h.id));
    items.sort(); // deterministic (HashMap iteration order is not)
    items.dedup();
    Ok(Json(UpdatesListResponse { items }))
}

/// GET /vehicle/v1/components/{component_id}/updates/{update_id} — §7.18.3
/// Table 261 detail body, resolved via the backend's package describer.
pub async fn get_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<Json<UpdateDetail>, ApiError> {
    let backend = state.get_backend(&component_id)?;

    // §7.18.1.5: `autonomous` is a read-only indirection to a concrete id on
    // servers that self-select. SOVDd performs no self-governed selection, so
    // it is never a real package here → not applicable.
    if update_id == AUTONOMOUS_PACKAGE_ID {
        return Err(ApiError::NotFound(format!(
            "autonomous update package not supported on component {component_id:?} \
             (this entity does not perform self-governed updates)"
        )));
    }

    // Snapshot what the describer needs, then DROP the lock before the
    // (async, possibly I/O-bound) describe call — never hold a parking_lot
    // guard across `.await`.
    let snapshot: Option<(Option<serde_json::Value>, Vec<UpdatePart>)> = state
        .updates
        .0
        .lock()
        .get(&UpdateKey::new(&component_id, &update_id))
        .map(|entry| (entry.manifest.clone(), entry.parts.clone()));
    let Some((register_body, parts)) = snapshot else {
        // Not registered here, but possibly held by the executor (e.g. after
        // a server restart): describe it from what the executor reports.
        let held = held_update(backend, &update_id).await?;
        let descriptor = held_descriptor(&component_id, &held);
        return Ok(Json(update_detail(
            tree,
            &component_id,
            backend.as_ref(),
            descriptor,
        )));
    };

    let part_refs: Vec<UpdatePartRef<'_>> = parts
        .iter()
        .map(|p| UpdatePartRef {
            part_id: &p.part_id,
            size: p.size,
            sha256: &p.sha256,
            file_id: &p.file_id,
        })
        .collect();
    let ctx = UpdatePackageContext {
        id: &update_id,
        component_id: &component_id,
        register_body: register_body.as_ref(),
        parts: &part_refs,
    };
    let descriptor = backend.describe_update_package(&ctx).await?;
    Ok(Json(update_detail(
        tree,
        &component_id,
        backend.as_ref(),
        descriptor,
    )))
}

/// The `GET /updates/{id}` body under `tree`. The descriptor's entity-path
/// references come from the backend, tree-relative (`/components/...`, as
/// the default descriptor's) or under a base ([`crate::strip_base`]): either
/// is re-emitted under `tree`'s base, in the node form on a server with a
/// node (see [`crate::topology`]); any other is kept verbatim.
fn update_detail(
    tree: Tree,
    component_id: &str,
    backend: &dyn sovd_core::DiagnosticBackend,
    mut descriptor: UpdatePackageDescriptor,
) -> UpdateDetail {
    for refs in [
        &mut descriptor.added_components,
        &mut descriptor.removed_components,
        &mut descriptor.updated_components,
        &mut descriptor.affected_components,
    ] {
        for entry in refs.iter_mut() {
            let relative = entry.starts_with("/components/").then_some(entry.as_str());
            if let Some(rest) = relative.or_else(|| crate::strip_base(entry)) {
                *entry = crate::topology::served_form(format!("{}{rest}", tree.base()));
            }
        }
    }
    UpdateDetail {
        descriptor,
        x_update: x_update_target(tree, component_id).map(|target| XUpdateTarget {
            target,
            verdict_scope: x_update_verdict_scope(tree, backend),
        }),
    }
}

/// DELETE /vehicle/v1/components/{component_id}/updates/{update_id}
///
/// Under `/v1`, §7.18.8 Table 275: an update still running in phase execute
/// (EXECUTING, EXECUTED, COMMITTING, ROLLING_BACK) is not deletable → 405.
/// The legacy tree deletes it (aborting the task) as before.
pub async fn delete_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let backend = state.get_backend(&component_id)?;
    let key = UpdateKey::new(&component_id, &update_id);
    if tree == Tree::V1 {
        let activation = execute_activation(&state, backend, &key, &update_id).await?;
        let store = state.updates.0.lock();
        let entry = store
            .get(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        if matches!(
            x_update_state(entry, activation),
            XUpdateState::Executing
                | XUpdateState::Executed
                | XUpdateState::Committing
                | XUpdateState::RollingBack
        ) {
            let err = sovd_core::GenericError::vendor(
                "method-not-allowed",
                format!("update {update_id} is in phase execute and cannot be deleted (§7.18.8)"),
            );
            return Ok((StatusCode::METHOD_NOT_ALLOWED, Json(err)).into_response());
        }
    }
    let (registration_token, transfer_id, abort_handle) = {
        let store = state.updates.0.lock();
        let entry = store
            .get(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        (
            entry.registration_token,
            entry.transfer_id.clone(),
            entry.task_handle.clone(),
        )
    };
    if let Some(handle) = abort_handle {
        handle.abort();
    }
    if let Some(tid) = transfer_id {
        let _ = backend.abort_flash(&tid).await;
    }
    remove_registration(&state, &key, registration_token);
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------------------------------------------------------------------------
// ISO 17978-3 §7.18 spec-conformant lifecycle: PUT prepare / execute /
// automated + GET status.  Async (202 + Location → poll /status).  See
// `tasks/spec-aligned-updates-wire.md` UPDATE-WIRE-001.
// ---------------------------------------------------------------------------

/// Common 202-response shape for all three lifecycle PUTs.
fn accepted_with_status_location(
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let location = format!(
        "{}/{}/status",
        at.collection(tree, component_id),
        enc(update_id)
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&location)
            .map_err(|e| ApiError::Internal(format!("bad Location header: {e}")))?,
    );
    Ok((StatusCode::ACCEPTED, headers))
}

/// Update the entry's wire-state, holding the lock for as short as
/// possible.  Returns Err if the entry has been deleted out from under
/// us (which the spawned task should treat as a cancellation).
fn mutate_entry<F>(
    state: &AppState,
    key: &UpdateKey,
    registration_token: Uuid,
    f: F,
) -> Result<(), &'static str>
where
    F: FnOnce(&mut UpdatesEntry),
{
    let mut store = state.updates.0.lock();
    match store.get_mut(key) {
        Some(entry) if entry.registration_token == registration_token => {
            f(entry);
            Ok(())
        }
        _ => Err("update entry vanished or was replaced mid-task"),
    }
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/prepare`
/// — ISO 17978-3 §7.18.5.  Spawns a background task that re-verifies
/// every uploaded part against its recorded SHA-256 and waits for the
/// backend's staging pipeline to settle.  Returns immediately with
/// `202 Accepted` + `Location: .../status`.
pub async fn put_prepare(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    put_prepare_inner(
        state,
        tree,
        UpdatePath::Component,
        component_id,
        update_id,
        None,
    )
    .await
}

async fn put_prepare_inner(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: String,
    update_id: String,
    expected_token: Option<Uuid>,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    // Validate component exists up-front; the actual backend handle
    // is re-acquired inside the spawned task.
    let _ = state.get_backend(&component_id)?;
    let key = UpdateKey::new(&component_id, &update_id);

    // Snapshot the parts list + transfer_id under the lock; bail if
    // the entry isn't in a startable phase/status.
    let (parts, transfer_id, registration_token) = {
        let mut store = state.updates.0.lock();
        let entry = store
            .get_mut(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        if expected_token.is_some_and(|token| token != entry.registration_token) {
            return Err(ApiError::Conflict(format!(
                "update {update_id} was replaced before prepare started"
            )));
        }
        if matches!(entry.status, Status::InProgress) {
            return Err(ApiError::UpdatePreparationInProgress(format!(
                "update {update_id} is already in {} phase, status inProgress",
                entry.phase.as_str()
            )));
        }
        if entry.uploads_in_progress != 0 {
            return Err(ApiError::UpdatePreparationInProgress(format!(
                "update {update_id} has {} bulk-data upload(s) in progress",
                entry.uploads_in_progress
            )));
        }
        if entry.parts.is_empty() {
            return Err(ApiError::BadRequest(
                "prepare called before any /bulk-data part uploaded".into(),
            ));
        }
        entry.phase = Phase::Prepare;
        entry.status = Status::InProgress;
        entry.progress = Some(0);
        entry.step = Some("starting prepare".into());
        entry.error = None;
        let parts = entry
            .parts
            .iter()
            .map(|p| (p.part_id.clone(), p.file_id.clone(), p.sha256.clone()))
            .collect::<Vec<_>>();
        (parts, entry.transfer_id.clone(), entry.registration_token)
    };

    // Spawn the prepare task. Use AbortHandle so DELETE can cancel.
    let task_state = state.clone();
    let task_component_id = component_id.clone();
    let task_key = key.clone();
    let join = tokio::spawn(async move {
        let backend = match task_state.get_backend(&task_component_id) {
            Ok(b) => b,
            Err(e) => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some("backend missing".into());
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "internal-server-error".into(),
                        message: format!("{e:?}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        };

        let total = parts.len() as u64;
        for (idx, (part_id, file_id, sha256)) in parts.iter().enumerate() {
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.step = Some(format!("verifying part {part_id}"));
                entry.progress = Some(((idx as u64 * 100) / total) as u8);
            });
            let verify = match backend.verify_part(file_id, sha256).await {
                Ok(()) => Ok(()),
                Err(sovd_core::BackendError::NotSupported(_)) => {
                    if part_id == "manifest" {
                        backend.verify_package(file_id).await.map(|_| ())
                    } else {
                        Ok(())
                    }
                }
                Err(e) => Err(e),
            };
            if let Err(e) = verify {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some(format!("part {part_id} verify failed"));
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "update-preparation-failed".into(),
                        message: format!("verify part {part_id}: {e}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        }

        // If register_update couldn't preallocate the backend flash
        // session (NotSupported / not-yet-ready), retry now — by this
        // point any verified-package precondition the backend wanted
        // has had a chance to land via the bulk-data uploads.
        let active_transfer = match transfer_id {
            Some(tid) => Some(tid),
            None => match backend.start_flash().await {
                Ok(tid) => {
                    let tid_clone = tid.clone();
                    let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                        entry.transfer_id = Some(tid_clone);
                    });
                    Some(tid)
                }
                Err(sovd_core::BackendError::NotSupported(_)) => None,
                Err(e) => {
                    let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                        entry.status = Status::Failed;
                        entry.step = Some("start_flash failed".into());
                        entry.error = Some(crate::state::UpdateError {
                            error_code: "update-preparation-failed".into(),
                            message: format!("start_flash: {e:?}"),
                            parameters: None,
                        });
                        entry.task_handle = None;
                    });
                    return;
                }
            },
        };

        if let Some(tid) = active_transfer.as_deref() {
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.step = Some("waiting for staging pipeline".into());
                entry.progress = Some(80);
            });
            if let Err(e) = await_flash_settled(backend.as_ref(), tid).await {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some("staging pipeline failed".into());
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "update-preparation-failed".into(),
                        message: format!("settle: {e:?}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        }

        let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
            entry.status = Status::Completed;
            entry.progress = Some(100);
            entry.step = Some("prepared".into());
            entry.state = UpdateState::Verified; // legacy wire alignment
            entry.task_handle = None;
        });
    });

    let abort = join.abort_handle();
    {
        let mut store = state.updates.0.lock();
        if let Some(entry) = store
            .get_mut(&key)
            .filter(|entry| entry.registration_token == registration_token)
        {
            entry.task_handle = Some(abort);
        }
    }

    let (status, headers) = accepted_with_status_location(tree, at, &component_id, &update_id)?;
    Ok((status, headers))
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/execute`
/// — ISO 17978-3 §7.18.6.  Phase A: standard mode (server-driven
/// finalize → auto-commit for singleshot, finalize → validate →
/// activate for banked).  Phase B adds `?x-ota-control=orchestrated`
/// for orchestrator-driven trial verdict on banked components.
pub async fn put_execute(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    Path((component_id, update_id)): Path<(String, String)>,
    Query(query): Query<ExecuteQuery>,
) -> Result<impl IntoResponse, ApiError> {
    put_execute_inner(
        state,
        tree,
        UpdatePath::Component,
        component_id,
        update_id,
        query,
        None,
        client.as_deref(),
    )
    .await
}

/// `client` is the requester whose component scope must cover every member
/// of the node transaction the execute arms; `None` when auth is off or for
/// an embedder's call.
#[allow(clippy::too_many_arguments)]
async fn put_execute_inner(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: String,
    update_id: String,
    query: ExecuteQuery,
    expected_token: Option<Uuid>,
    client: Option<&ClientContext>,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let backend = state.get_backend(&component_id)?;
    let is_singleshot = backend.update_shape() == "singleshot";
    // Orchestrated control mode is only meaningful for banked
    // components — singleshot has no trial phase to pause at.  We
    // accept the query param on singleshot but silently treat it as
    // standard mode so callers can use one verb across both shapes.
    let orchestrated = query.orchestrated_on(tree) && !is_singleshot;
    let key = UpdateKey::new(&component_id, &update_id);
    let check = |store: &std::collections::HashMap<UpdateKey, UpdatesEntry>| {
        let entry = store
            .get(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        execute_precheck(tree, &query, expected_token, &update_id, entry)
    };

    // `/v1`: the members of the node transaction this execute arms. Asked
    // only for a fresh execute (a repeated one changes nothing) and outside
    // the store lock (the backend may consult its own state); any refusal
    // comes before a state change. Singleshot has no node transaction.
    // Scope comes before the members' update state, so a client without
    // scope over a member learns nothing about that member's updates.
    let mut members = Vec::new();
    if tree == Tree::V1 && !is_singleshot {
        if check(&state.updates.0.lock())? == ExecuteStart::Repeated {
            return accepted_with_status_location(tree, at, &component_id, &update_id);
        }
        members = backend.execute_members()?;
        for member in &members {
            authorize_component(tree, client, member)?;
        }
        refuse_unprepared_members(&state, &members)?;
    }

    let registration_token = {
        let mut store = state.updates.0.lock();
        // Checked again: another execute may have started meanwhile.
        if check(&store)? == ExecuteStart::Repeated {
            return accepted_with_status_location(tree, at, &component_id, &update_id);
        }
        let entry = store.get_mut(&key).expect("checked above");
        begin_execute(entry);
        entry.registration_token
    };

    spawn_execute(
        &state,
        key,
        registration_token,
        is_singleshot,
        orchestrated,
        members,
    );
    accepted_with_status_location(tree, at, &component_id, &update_id)
}

/// How an execute request on an update proceeds.
#[derive(Debug, PartialEq, Eq)]
enum ExecuteStart {
    /// Prepared (or failed in execute): start the execute.
    Fresh,
    /// `/v1`, already in phase execute and in progress: accepted, nothing
    /// changes.
    Repeated,
}

/// The checks of an execute request on `entry`, before any state change.
fn execute_precheck(
    tree: Tree,
    query: &ExecuteQuery,
    expected_token: Option<Uuid>,
    update_id: &str,
    entry: &UpdatesEntry,
) -> Result<ExecuteStart, ApiError> {
    // `/v1` never runs an execute nobody will settle: every execute is
    // orchestrated, so the x-ota alias may name only that mode.  Another
    // value is refused before any state change.
    if tree == Tree::V1 && query.control.is_some() && !query.is_orchestrated() {
        return Err(ApiError::MissingParameter {
            message: "x-ota-control accepts only orchestrated: this server \
                      settles an update only on the tester's verdict"
                .into(),
            name: "x-ota-control",
            accepted: EXECUTE_CONTROL,
        });
    }
    if expected_token.is_some_and(|token| token != entry.registration_token) {
        return Err(ApiError::Conflict(format!(
            "update {update_id} was replaced before execute started"
        )));
    }
    // `/v1`: an execute that is already running (or waits for its verdict)
    // is accepted again without effect, so a client that executes the
    // members of a node transaction one by one finds the later ones armed.
    if tree == Tree::V1 && entry.phase == Phase::Execute && entry.status == Status::InProgress {
        return Ok(ExecuteStart::Repeated);
    }
    if matches!(entry.status, Status::InProgress) {
        return Err(ApiError::UpdateExecutionInProgress(format!(
            "update {update_id} is already in {} phase, status inProgress",
            entry.phase.as_str()
        )));
    }
    // Spec §7.18.6: execute requires prepare to have completed.
    if !(entry.phase == Phase::Prepare && entry.status == Status::Completed
        || entry.phase == Phase::Execute && entry.status == Status::Failed)
    {
        return Err(ApiError::Conflict(format!(
            "execute requires prepare/completed, got {}/{}",
            entry.phase.as_str(),
            entry.status.as_str()
        )));
    }
    Ok(ExecuteStart::Fresh)
}

/// Move a checked entry into execute/inProgress, the state its task starts
/// from.
fn begin_execute(entry: &mut UpdatesEntry) {
    entry.phase = Phase::Execute;
    entry.status = Status::InProgress;
    entry.progress = Some(0);
    entry.step = Some("starting execute".into());
    entry.error = None;
}

/// The update of `component_id` that an execute naming no update id
/// addresses: its only one that is prepared, failed in execute, or already
/// executing. `NotFound` with none, `Conflict` with several.
fn sole_executable(
    store: &std::collections::HashMap<UpdateKey, UpdatesEntry>,
    component_id: &str,
) -> Result<(UpdateKey, Uuid), ApiError> {
    let found: Vec<(&UpdateKey, &UpdatesEntry)> = store
        .iter()
        .filter(|(key, entry)| {
            key.component_id() == component_id
                && matches!(
                    (entry.phase, entry.status),
                    (Phase::Prepare, Status::Completed)
                        | (Phase::Execute, Status::Failed)
                        | (Phase::Execute, Status::InProgress)
                )
        })
        .collect();
    match found.as_slice() {
        [] => Err(ApiError::NotFound(format!(
            "no prepared update on component {component_id}"
        ))),
        [(key, entry)] => Ok(((*key).clone(), entry.registration_token)),
        _ => Err(ApiError::Conflict(format!(
            "component {component_id} has several updates to execute ({})",
            found
                .iter()
                .map(|(key, _)| key.update_id())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// `/v1`: an execute that arms a node transaction is refused (409
/// `precondition-not-fulfilled`, nothing armed) while a member is not
/// PREPARED; the message names each such member (docs/x-update.md,
/// "Execute"). The backend names the members, but only this server knows
/// their update state, so the refusal is ours. A member counts as prepared
/// when it has exactly one update to execute ([`sole_executable`]).
/// Singleshot members take no part and are exempt.
fn refuse_unprepared_members(state: &AppState, members: &[String]) -> Result<(), ApiError> {
    let mut why = Vec::new();
    let mut banked = Vec::new();
    for member in members {
        match state.get_backend(member) {
            Ok(backend) if backend.update_shape() == "singleshot" => {}
            Ok(_) => banked.push(member),
            Err(_) => why.push(format!("{member} is not a known component")),
        }
    }
    {
        let store = state.updates.0.lock();
        for member in banked {
            match sole_executable(&store, member) {
                Ok(_) => {}
                Err(ApiError::Conflict(_)) => {
                    why.push(format!("{member} has several updates to execute"))
                }
                Err(_) => why.push(format!("{member} has no prepared update")),
            }
        }
    }
    if why.is_empty() {
        Ok(())
    } else {
        Err(ApiError::Conflict(format!(
            "execute refused: {}",
            why.join("; ")
        )))
    }
}

/// Start the execute of member `component_id`'s prepared update, as a `/v1`
/// execute of it would (orchestrated), on behalf of the update that arms its
/// node transaction. The member's own `execute_members` is not asked: the
/// initiator has armed the whole transaction. A member that is already
/// executing is left as it is; a singleshot one (no node transaction) is
/// skipped with a warning. The execute was refused up front when a member
/// had no single update to execute ([`refuse_unprepared_members`]); the skip
/// with a warning below covers only the residual race of such an update
/// being deleted or replaced since. Never fails the initiator.
fn start_member(state: &AppState, component_id: &str) {
    let skip = |why: String| {
        tracing::warn!(
            member = component_id,
            "node transaction member not armed: {why}"
        );
    };
    match state.get_backend(component_id) {
        Ok(backend) if backend.update_shape() == "singleshot" => {
            return skip("singleshot updates are not armed as members".into())
        }
        Ok(_) => {}
        Err(e) => return skip(format!("{e:?}")),
    }
    let (key, registration_token) = {
        let mut store = state.updates.0.lock();
        let (key, token) = match sole_executable(&store, component_id) {
            Ok(found) => found,
            Err(e) => return skip(format!("{e:?}")),
        };
        let entry = store.get_mut(&key).expect("found above");
        if entry.phase == Phase::Execute && entry.status == Status::InProgress {
            return;
        }
        begin_execute(entry);
        (key, token)
    };
    spawn_execute(state, key, registration_token, false, true, Vec::new());
}

/// [`AppState::execute_prepared`].
pub(crate) async fn execute_prepared(
    state: &AppState,
    component_id: &str,
) -> Result<String, ApiError> {
    state.get_backend(component_id)?;
    let (key, token) = sole_executable(&state.updates.0.lock(), component_id)?;
    put_execute_inner(
        state.clone(),
        Tree::V1,
        UpdatePath::Component,
        component_id.to_string(),
        key.update_id().to_string(),
        ExecuteQuery::default(),
        Some(token),
        None,
    )
    .await?;
    Ok(key.update_id().to_string())
}

/// Spawn the execute task of the entry at `key` (already in
/// execute/inProgress, incarnation `registration_token`) and record its
/// handle. Once this update's `finalize_flash` has held, the task starts the
/// execute of each of `members` (see [`start_member`]); a failed finalize
/// leaves them prepared.
fn spawn_execute(
    state: &AppState,
    key: UpdateKey,
    registration_token: Uuid,
    is_singleshot: bool,
    orchestrated: bool,
    members: Vec<String>,
) {
    let task_state = state.clone();
    let task_component_id = key.component_id().to_string();
    let task_key = key.clone();
    let join = tokio::spawn(async move {
        let backend = match task_state.get_backend(&task_component_id) {
            Ok(b) => b,
            Err(e) => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "internal-server-error".into(),
                        message: format!("{e:?}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        };

        // finalize_flash: writes live for singleshot, stages bank pointer for banked.
        let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
            entry.step = Some("finalizing".into());
            entry.progress = Some(20);
        });
        if let Err(e) = backend.finalize_flash().await {
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.status = Status::Failed;
                entry.step = Some("finalize_flash failed".into());
                entry.error = Some(crate::state::UpdateError {
                    error_code: "update-execution-failed".into(),
                    message: format!("finalize: {e}"),
                    parameters: None,
                });
                entry.task_handle = None;
            });
            return;
        }
        // This update is armed: arm the rest of its node transaction.
        for member in &members {
            start_member(&task_state, member);
        }

        if is_singleshot {
            // Singleshot: finalize_flash already wrote live and
            // transitioned the backend to Activated. commit_flash
            // raises the security floor; failure here is bookkeeping
            // and should not auto-rollback the install.
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.step = Some("committing".into());
                entry.progress = Some(90);
            });
            if let Err(e) = backend.commit_flash().await {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some("commit_flash failed".into());
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "update-execution-failed".into(),
                        message: format!("commit: {e}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.status = Status::Completed;
                entry.progress = Some(100);
                entry.step = Some("completed".into());
                entry.state = UpdateState::Committed; // legacy wire alignment
                entry.task_handle = None;
            });
            return;
        }

        // Banked: validate + activate (legacy state-machine
        // transitions) bring the backend to AwaitingReboot.  In
        // standard mode we leave the entry at execute/completed and
        // the orchestrator drives reset + post-reset health check via
        // the legacy /executions wire (or the entity-restart endpoint).
        // In orchestrated mode (Phase B) we pause after activate at
        // substate=awaiting-verdict and wait for the orchestrator to
        // post commit / rollback via the x-ota verbs.
        let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
            entry.step = Some("validating".into());
            entry.progress = Some(50);
        });
        match backend.validate().await {
            Ok(()) => {}
            Err(sovd_core::BackendError::NotSupported(_)) => {}
            Err(e) => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some("validate failed".into());
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "update-execution-failed".into(),
                        message: format!("validate: {e}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        }
        let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
            entry.step = Some("activating".into());
            entry.progress = Some(80);
        });
        match backend.activate().await {
            Ok(()) => {}
            Err(sovd_core::BackendError::NotSupported(_)) => {}
            Err(e) => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.step = Some("activate failed".into());
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "update-execution-failed".into(),
                        message: format!("activate: {e}"),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
                return;
            }
        }
        // Re-read the restart need now that the update is in effect: a
        // backend may have activated it without any restart. Read before
        // the entry pauses or completes, so a client that sees either
        // already sees the new value; on a failed read the registration
        // value stays.
        if let Ok(a) = backend.get_activation_state().await {
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.reset_kind = Some(a.reset_kind);
            });
        }
        if !orchestrated {
            let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                entry.status = Status::Completed;
                entry.progress = Some(100);
                entry.step = Some("staged for reset".into());
                entry.state = UpdateState::Finalized; // legacy wire alignment
                entry.task_handle = None;
            });
            return;
        }

        // Orchestrated mode: install verdict channel and pause until
        // the orchestrator commits or rolls back.  The wait has no time
        // limit: only a posted verdict (or deleting the entry) ends it.
        // Watch::changed() returns Ok on any transition away from
        // Pending, including Commit and Rollback; we re-read .borrow()
        // to discriminate.
        let (verdict_tx, mut verdict_rx) =
            tokio::sync::watch::channel(crate::state::Verdict::Pending);
        let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
            entry.step = Some("trial boot active, awaiting orchestrator verdict".into());
            entry.progress = Some(85);
            entry.substate = Some("awaiting-verdict");
            entry.verdict_tx = Some(verdict_tx);
        });

        let verdict = if verdict_rx.changed().await.is_err() {
            // Sender dropped (entry deleted) — treat as rollback intent.
            crate::state::Verdict::Rollback
        } else {
            *verdict_rx.borrow()
        };

        match verdict {
            crate::state::Verdict::Commit => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.step = Some("committing".into());
                    entry.substate = Some("committing");
                });
                if let Err(e) = backend.commit_flash().await {
                    let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                        entry.status = Status::Failed;
                        entry.step = Some("commit_flash failed".into());
                        entry.substate = None;
                        entry.verdict_tx = None;
                        entry.verdict_succeeded = false;
                        entry.error = Some(crate::state::UpdateError {
                            error_code: "update-execution-failed".into(),
                            message: format!("commit: {e}"),
                            parameters: None,
                        });
                        entry.task_handle = None;
                    });
                    return;
                }
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Completed;
                    entry.progress = Some(100);
                    entry.step = Some("completed".into());
                    entry.substate = None;
                    entry.verdict_tx = None;
                    entry.verdict_succeeded = true;
                    entry.state = UpdateState::Committed;
                    entry.task_handle = None;
                });
            }
            crate::state::Verdict::Rollback => {
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.step = Some("rolling back".into());
                    entry.substate = Some("rolling-back");
                });
                let rb_result = backend.rollback_flash().await;
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.substate = None;
                    entry.verdict_tx = None;
                    entry.verdict_succeeded = rb_result.is_ok();
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "x-ota-verdict-rollback".into(),
                        message: match rb_result {
                            Ok(()) => "rolled back by orchestrator verdict".into(),
                            Err(e) => format!("rollback_flash failed: {e}"),
                        },
                        parameters: None,
                    });
                    entry.state = UpdateState::RolledBack;
                    entry.task_handle = None;
                });
            }
            crate::state::Verdict::Pending => {
                // Should never happen — changed() only returns when
                // the value transitions away from the initial state.
                let _ = mutate_entry(&task_state, &task_key, registration_token, |entry| {
                    entry.status = Status::Failed;
                    entry.substate = None;
                    entry.verdict_tx = None;
                    entry.verdict_succeeded = false;
                    entry.error = Some(crate::state::UpdateError {
                        error_code: "internal-server-error".into(),
                        message: "verdict channel woke without transition".into(),
                        parameters: None,
                    });
                    entry.task_handle = None;
                });
            }
        }
    });

    {
        let mut store = state.updates.0.lock();
        if let Some(entry) = store
            .get_mut(&key)
            .filter(|entry| entry.registration_token == registration_token)
        {
            entry.task_handle = Some(join.abort_handle());
        }
    }
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/automated`
/// — ISO 17978-3 §7.18.4.  Server-driven prepare+execute chain.
/// Phase A: thin wrapper that runs prepare followed by execute when
/// prepare completes.  Returns `409` if the package isn't marked
/// `automated` — and always on `/v1`, whose execute requires the
/// orchestrated control mode an automated chain cannot give.
pub async fn put_automated(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    automated(state, tree, UpdatePath::Component, component_id, update_id).await
}

async fn automated(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: String,
    update_id: String,
) -> Result<Response, ApiError> {
    let key = UpdateKey::new(&component_id, &update_id);
    // Phase A: only block if the package declared automated=false in
    // its registration manifest.  Default true unless explicitly
    // disabled, to match Table 261's default.
    let (allowed, registration_token) = {
        let store = state.updates.0.lock();
        let entry = store
            .get(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        (
            entry
                .manifest
                .as_ref()
                .and_then(|m| m.get("automated"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            entry.registration_token,
        )
    };
    if tree == Tree::V1 || !allowed {
        return Err(ApiError::UpdateAutomatedNotSupported(
            "the package cannot be installed automatically".into(),
        ));
    }

    // Run prepare; if it succeeds, chain into execute.  Reuses the
    // same task machinery so both phases drive the same wire fields.
    let prepare_resp = put_prepare_inner(
        state.clone(),
        tree,
        at,
        component_id.clone(),
        update_id.clone(),
        Some(registration_token),
    )
    .await?
    .into_response();
    if prepare_resp.status() != StatusCode::ACCEPTED {
        return Ok(prepare_resp);
    }

    // Chain: wait for prepare to complete, then kick off execute.
    let task_state = state.clone();
    let task_update_id = update_id.clone();
    let task_component_id = component_id.clone();
    let task_key = key;
    tokio::spawn(async move {
        // Poll our own store for prepare/completed before invoking execute.
        loop {
            let ready = {
                let store = task_state.updates.0.lock();
                match store
                    .get(&task_key)
                    .filter(|entry| entry.registration_token == registration_token)
                {
                    Some(e) => match (e.phase, e.status) {
                        (Phase::Prepare, Status::Completed) => Some(true),
                        (Phase::Prepare, Status::Failed) => Some(false),
                        _ => None,
                    },
                    None => Some(false),
                }
            };
            match ready {
                Some(true) => break,
                Some(false) => return,
                None => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            }
        }
        // Kick off execute via the standard handler.  /automated is
        // server-driven by definition, so always use standard mode
        // (empty query → not orchestrated).
        let _ = put_execute_inner(
            task_state,
            tree,
            at,
            task_component_id,
            task_update_id,
            ExecuteQuery::default(),
            Some(registration_token),
            None,
        )
        .await;
    });

    let (status, headers) = accepted_with_status_location(tree, at, &component_id, &update_id)?;
    Ok((status, headers).into_response())
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/x-ota-commit`
///
/// Vendor extension (`x-ota-` prefix per spec §extension rules)
/// used by orchestrators driving the execute phase under
/// `?x-ota-control=orchestrated`.  Sends a `Commit` verdict to the
/// paused execute task; rejected with `409` if the entry isn't in
/// `awaiting-verdict`.  Returns `202 + Location: .../status`.
pub async fn put_x_ota_commit(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    x_ota_commit(
        &state,
        tree,
        UpdatePath::Component,
        &component_id,
        &update_id,
    )
    .await
}

async fn x_ota_commit(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    refuse_node_verdict(state, tree, component_id, Some(update_id))?;
    verdict_commit(state, tree, at, component_id, update_id).await
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/x-ota-rollback`
///
/// Symmetric to `x-ota-commit`; sends a `Rollback` verdict.
pub async fn put_x_ota_rollback(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    x_ota_rollback(
        &state,
        tree,
        UpdatePath::Component,
        &component_id,
        &update_id,
    )
}

fn x_ota_rollback(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    refuse_node_verdict(state, tree, component_id, Some(update_id))?;
    verdict_rollback(state, tree, at, component_id, update_id)
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/x-update-commit`
///
/// x-update alias of `x-ota-commit`: same precondition (`EXECUTED`) and
/// response (`202 + Location: .../status`); repeated on a `COMMITTED`
/// update it is accepted and changes nothing.
pub async fn put_x_update_commit(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    x_update_commit(
        &state,
        tree,
        UpdatePath::Component,
        &component_id,
        &update_id,
    )
    .await
}

async fn x_update_commit(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    refuse_node_verdict(state, tree, component_id, Some(update_id))?;
    if settled_as(state, component_id, update_id, XUpdateState::Committed).await? {
        return accepted_with_status_location(tree, at, component_id, update_id);
    }
    verdict_commit(state, tree, at, component_id, update_id).await
}

/// `PUT /vehicle/v1/components/{component_id}/updates/{update_id}/x-update-rollback`
///
/// x-update alias of `x-ota-rollback`: accepted in `EXECUTING` and
/// `EXECUTED`, and repeated on a `ROLLED_BACK` update, where it changes
/// nothing. `202 + Location: .../status`.
pub async fn put_x_update_rollback(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    x_update_rollback(
        &state,
        tree,
        UpdatePath::Component,
        &component_id,
        &update_id,
    )
    .await
}

async fn x_update_rollback(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    refuse_node_verdict(state, tree, component_id, Some(update_id))?;
    if settled_as(state, component_id, update_id, XUpdateState::RolledBack).await? {
        return accepted_with_status_location(tree, at, component_id, update_id);
    }
    verdict_rollback(state, tree, at, component_id, update_id)
}

/// Under `/v1`, refuse a per-update verdict (or a force-rollback, `update_id`
/// `None`) on a component whose updates are settled by the node operation.
/// Runs before any state check so the client learns the settle path first.
/// `/vehicle/v1` keeps accepting them for existing clients.
fn refuse_node_verdict(
    state: &AppState,
    tree: Tree,
    component_id: &str,
    update_id: Option<&str>,
) -> Result<(), ApiError> {
    if tree != Tree::V1 || state.get_backend(component_id)?.verdict_scope() != VerdictScope::Node {
        return Ok(());
    }
    let subject = match update_id {
        Some(update_id) => format!("update '{update_id}' on '{component_id}'"),
        None => format!("component '{component_id}'"),
    };
    let base = tree.server();
    Err(ApiError::PreconditionFailed(format!(
        "{subject} belongs to a node transaction; settle it with \
         POST {base}/operations/x-update-commit/executions or \
         POST {base}/operations/x-update-rollback/executions"
    )))
}

/// Whether the update already settled the way a repeated verdict asks for: a
/// commit on a COMMITTED update (or a rollback on a ROLLED_BACK one) is
/// accepted and changes nothing, so a client may send the verdict to every
/// update of a node transaction, one after another.
async fn settled_as(
    state: &AppState,
    component_id: &str,
    update_id: &str,
    settled: XUpdateState,
) -> Result<bool, ApiError> {
    let backend = state.get_backend(component_id)?;
    let key = UpdateKey::new(component_id, update_id);
    let activation = execute_activation(state, backend, &key, update_id).await?;
    let store = state.updates.0.lock();
    let entry = store
        .get(&key)
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
    Ok(x_update_state(entry, activation) == settled)
}

/// Commit verdict: requires the backend to report `Activated` (the trial is
/// live) before the verdict is claimed.
async fn verdict_commit(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let registration_token = validate_verdict(state, component_id, update_id)?;
    let backend = state.get_backend(component_id)?;
    let activation = backend.get_activation_state().await?;
    if activation.state != sovd_core::FlashState::Activated {
        return Err(ApiError::Conflict(format!(
            "x-ota commit requires activation state Activated, got {:?}",
            activation.state
        )));
    }

    claim_verdict(
        state,
        component_id,
        update_id,
        registration_token,
        crate::state::Verdict::Commit,
    )?;
    accepted_with_status_location(tree, at, component_id, update_id)
}

/// Rollback verdict: no activation check — rolling back is always allowed
/// from `awaiting-verdict`.
fn verdict_rollback(
    state: &AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let registration_token = validate_verdict(state, component_id, update_id)?;
    claim_verdict(
        state,
        component_id,
        update_id,
        registration_token,
        crate::state::Verdict::Rollback,
    )?;
    accepted_with_status_location(tree, at, component_id, update_id)
}

/// `PUT /vehicle/v1/components/{component_id}/x-ota-force-rollback`
///
/// Vendor extension for the trial-recovery edge case: a previous flash
/// session left the backend in trial state (post-finalize, uncommitted)
/// without leaving any SOVDd-side `/updates` entry at
/// `awaiting-verdict`.  Calls `backend.rollback_flash()`
/// unconditionally so the next `start_flash` won't 409 with "trial
/// mode".  Idempotent.  Returns 204.
///
/// Distinct from `x-ota-rollback` which posts a verdict to an active
/// execute task — `force-rollback` doesn't care about any task and
/// just clears whatever backend trial state is stuck on this
/// component.  Lives at the component root (not under `/updates/{id}`)
/// because by definition there may be no in-flight update_id.
pub async fn put_x_ota_force_rollback(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path(component_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    refuse_node_verdict(&state, tree, &component_id, None)?;
    let backend = state.get_backend(&component_id)?;
    backend.rollback_flash().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Validate without claiming so commit can query activation state while
/// preserving 404 / lifecycle-error precedence and leaving query failures
/// retryable.
fn validate_verdict(
    state: &AppState,
    component_id: &str,
    update_id: &str,
) -> Result<Uuid, ApiError> {
    let _ = state.get_backend(component_id)?;
    let store = state.updates.0.lock();
    let entry = store
        .get(&UpdateKey::new(component_id, update_id))
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
    if entry.substate != Some("awaiting-verdict") {
        return Err(ApiError::Conflict(format!(
            "x-ota verdict requires execute/awaiting-verdict, got {}/{} substate={:?}",
            entry.phase.as_str(),
            entry.status.as_str(),
            entry.substate
        )));
    }
    if entry.verdict_tx.is_none() {
        return Err(ApiError::Conflict(
            "x-ota verdict: no orchestrator channel on entry".into(),
        ));
    }
    Ok(entry.registration_token)
}

/// Revalidate the same incarnation and atomically take its sender before
/// posting. Taking the sender is the verdict claim: an opposing request can
/// no longer also return 202.
fn claim_verdict(
    state: &AppState,
    component_id: &str,
    update_id: &str,
    registration_token: Uuid,
    verdict: crate::state::Verdict,
) -> Result<(), ApiError> {
    let mut store = state.updates.0.lock();
    let entry = store
        .get_mut(&UpdateKey::new(component_id, update_id))
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
    if entry.registration_token != registration_token {
        return Err(ApiError::Conflict(format!(
            "update {update_id} was replaced while validating the verdict"
        )));
    }
    if entry.substate != Some("awaiting-verdict") {
        return Err(ApiError::Conflict(format!(
            "x-ota verdict requires execute/awaiting-verdict, got {}/{} substate={:?}",
            entry.phase.as_str(),
            entry.status.as_str(),
            entry.substate
        )));
    }
    let tx = entry.verdict_tx.take().ok_or_else(|| {
        ApiError::Conflict("x-ota verdict has already been claimed for this update".into())
    })?;
    let _ = tx.send_replace(verdict);
    Ok(())
}

/// [`AppState::deliver_verdict`]. The updates waiting at the start are
/// claimed in one lock, each only while still the same incarnation in
/// `awaiting-verdict` with its sender in place (the checks of
/// [`claim_verdict`]); one that fails them is skipped, not an error, so a
/// concurrent delivery that lost the race answers `NoneWaiting`.
pub(crate) async fn deliver_verdict(
    state: &AppState,
    component_id: &str,
    verdict: Verdict,
) -> Result<WaitingVerdict, ApiError> {
    let backend = state.get_backend(component_id)?;
    if verdict == Verdict::Pending {
        return Err(ApiError::BadRequest(
            "a delivered verdict is Commit or Rollback".into(),
        ));
    }
    let waiting: Vec<(UpdateKey, Uuid)> = {
        let store = state.updates.0.lock();
        refuse_executing(&store, component_id)?;
        store
            .iter()
            .filter(|(key, entry)| {
                key.component_id() == component_id
                    && awaits_verdict(entry, entry.registration_token)
            })
            .map(|(key, entry)| (key.clone(), entry.registration_token))
            .collect()
    };
    if waiting.is_empty() {
        return Ok(WaitingVerdict::NoneWaiting);
    }
    if verdict == Verdict::Commit {
        let activation = backend.get_activation_state().await?;
        if activation.state != sovd_core::FlashState::Activated {
            let store = state.updates.0.lock();
            if !waiting.iter().any(|(key, token)| {
                store
                    .get(key)
                    .is_some_and(|entry| awaits_verdict(entry, *token))
            }) {
                // Settled by a concurrent delivery meanwhile.
                return Ok(WaitingVerdict::NoneWaiting);
            }
            return Err(ApiError::Conflict(format!(
                "x-ota commit requires activation state Activated, got {:?}",
                activation.state
            )));
        }
    }

    let claimed: Vec<(UpdateKey, Uuid, tokio::sync::watch::Sender<Verdict>)> = {
        let mut store = state.updates.0.lock();
        // An execute may have started while the activation state was read.
        refuse_executing(&store, component_id)?;
        waiting
            .into_iter()
            .filter_map(|(key, token)| {
                let entry = store
                    .get_mut(&key)
                    .filter(|entry| awaits_verdict(entry, token))?;
                let tx = entry.verdict_tx.take()?;
                tx.send_replace(verdict);
                Some((key, token, tx))
            })
            .collect()
    };
    if claimed.is_empty() {
        return Ok(WaitingVerdict::NoneWaiting);
    }

    let mut settled = Vec::with_capacity(claimed.len());
    for (key, token, tx) in claimed {
        // The execute task holds the channel's only receiver until it
        // returns, after its last write to the entry (or until it is
        // aborted); `closed` completes at once if it is already gone.
        tx.closed().await;
        let store = state.updates.0.lock();
        let entry = store
            .get(&key)
            .filter(|entry| entry.registration_token == token)
            .ok_or_else(|| {
                ApiError::Conflict(format!(
                    "update {} was deleted or replaced while its verdict was settled",
                    key.update_id()
                ))
            })?;
        settled.push(SettledUpdate {
            update_id: key.update_id().to_string(),
            state: entry.state,
            error: entry.error.clone(),
            succeeded: entry.verdict_succeeded,
        });
    }
    Ok(WaitingVerdict::Settled(settled))
}

/// `Conflict` if an update of `component_id` is still executing: put_execute
/// sets execute/inProgress without a substate before it spawns the task, and
/// the task leaves that only by setting `awaiting-verdict` or ending the
/// phase (failed / completed). Its `task_handle` does not tell: it is set
/// after the spawn and stays while the task waits for a verdict.
fn refuse_executing(
    store: &std::collections::HashMap<UpdateKey, UpdatesEntry>,
    component_id: &str,
) -> Result<(), ApiError> {
    match store.iter().find(|(key, entry)| {
        key.component_id() == component_id
            && entry.phase == Phase::Execute
            && entry.status == Status::InProgress
            && entry.substate.is_none()
    }) {
        Some((key, _)) => Err(ApiError::Conflict(format!(
            "update {} is still executing; a verdict can be delivered once it waits for one",
            key.update_id()
        ))),
        None => Ok(()),
    }
}

/// Whether `entry` is incarnation `token`, in `awaiting-verdict` and with its
/// verdict sender in place.
fn awaits_verdict(entry: &UpdatesEntry, token: Uuid) -> bool {
    entry.registration_token == token
        && entry.substate == Some("awaiting-verdict")
        && entry.verdict_tx.is_some()
}

/// `GET /vehicle/v1/components/{component_id}/updates/{update_id}/status`
/// — ISO 17978-3 §7.18.7.  Returns Table 270's `UpdateStatusBody`.
pub async fn get_status(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<Json<UpdateStatusBody>, ApiError> {
    let backend = state.get_backend(&component_id)?;
    let key = UpdateKey::new(&component_id, &update_id);
    if !state.updates.0.lock().contains_key(&key) {
        let held = held_update(backend, &update_id).await?;
        let reset_kind = backend
            .get_activation_state()
            .await
            .ok()
            .map(|a| a.reset_kind);
        let target = x_update_target(tree, &component_id);
        let verdict_scope = x_update_verdict_scope(tree, backend.as_ref());
        return Ok(Json(held_status(
            target,
            verdict_scope,
            &held.state,
            reset_kind,
        )));
    }
    let activation = execute_activation(&state, backend, &key, &update_id).await?;
    let store = state.updates.0.lock();
    let entry = store
        .get(&key)
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
    Ok(Json(UpdateStatusBody {
        phase: entry.phase.as_str(),
        status: entry.status.as_str(),
        progress: entry.progress,
        step: entry.step.clone(),
        error: if entry.status == Status::Failed {
            entry.error.clone()
        } else {
            None
        },
        substate: entry.substate,
        reset_kind: entry.reset_kind,
        x_update: Some(XUpdateStatus {
            state: x_update_state(entry, activation).for_tree(tree),
            reset_kind: entry.reset_kind.map(Into::into),
            target: x_update_target(tree, &component_id),
            verdict_scope: x_update_verdict_scope(tree, backend.as_ref()),
        }),
    }))
}

/// The backend's activation state, read for an update in the execute phase
/// only (it tells executing from executed). Read outside the store lock; a
/// failure here must never fail the caller.
async fn execute_activation(
    state: &AppState,
    backend: &Arc<dyn sovd_core::DiagnosticBackend>,
    key: &UpdateKey,
    update_id: &str,
) -> Result<Option<sovd_core::FlashState>, ApiError> {
    let phase = state
        .updates
        .0
        .lock()
        .get(key)
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?
        .phase;
    Ok(if phase == Phase::Execute {
        backend.get_activation_state().await.ok().map(|a| a.state)
    } else {
        None
    })
}

/// Derive the x-update verb-named state from the entry's spec phase/status,
/// its orchestrated substate and legacy state, and (execute phase only) the
/// backend's activation state.
pub(crate) fn x_update_state(
    entry: &UpdatesEntry,
    activation: Option<sovd_core::FlashState>,
) -> XUpdateState {
    use sovd_core::FlashState;
    match (entry.phase, entry.status) {
        (Phase::Prepare, Status::Pending) => XUpdateState::Ready,
        (Phase::Prepare, Status::InProgress) => XUpdateState::Preparing,
        (Phase::Prepare, Status::Completed) => XUpdateState::Prepared,
        (Phase::Prepare, Status::Failed) => XUpdateState::Failed,
        (Phase::Execute, Status::InProgress) => match entry.substate {
            Some("awaiting-verdict") if activation == Some(FlashState::Activated) => {
                XUpdateState::Executed
            }
            Some("committing") => XUpdateState::Committing,
            Some("rolling-back") => XUpdateState::RollingBack,
            _ => XUpdateState::Executing,
        },
        (Phase::Execute, Status::Completed) => match entry.state {
            UpdateState::Committed => XUpdateState::Committed,
            UpdateState::Finalized => match activation {
                Some(FlashState::Committed) => XUpdateState::Committed,
                Some(FlashState::Activated) => XUpdateState::Executed,
                _ => XUpdateState::Executing,
            },
            _ => XUpdateState::Committed,
        },
        (Phase::Execute, Status::Failed) => match entry.state {
            UpdateState::RolledBack => XUpdateState::RolledBack,
            _ => XUpdateState::Failed,
        },
        (Phase::Execute, Status::Pending) => XUpdateState::Executing,
    }
}

/// GET /vehicle/v1/components/{component_id}/updates/{update_id}/bulk-data
pub async fn list_bulk_data(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
) -> Result<Json<BulkDataListResponse>, ApiError> {
    bulk_data_list(state, tree, UpdatePath::Component, component_id, update_id).await
}

async fn bulk_data_list(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    component_id: String,
    update_id: String,
) -> Result<Json<BulkDataListResponse>, ApiError> {
    let backend = state.get_backend(&component_id)?;
    let parts: Option<Vec<UpdatePart>> = state
        .updates
        .0
        .lock()
        .get(&UpdateKey::new(&component_id, &update_id))
        .map(|entry| entry.parts.clone());
    let Some(parts) = parts else {
        // Held only: list the executor's parts themselves.
        let held = held_update(backend, &update_id).await?;
        let items = held
            .parts
            .into_iter()
            .map(|p| {
                let part_id = if p.name.starts_with('#') {
                    p.name
                } else {
                    format!("#{}", p.name)
                };
                let mut item = PartStatusEntry {
                    id: None,
                    mimetype: None,
                    part_id,
                    size: p.size,
                    sha256: p.sha256,
                    hash: None,
                    hash_algorithm: None,
                    href: None,
                    present: true,
                };
                describe_part(tree, &mut item, None);
                item
            })
            .collect();
        return Ok(Json(BulkDataListResponse { items }));
    };
    // `present` is advisory: an executor that cannot report never fails the
    // listing of a registered update, whose parts come from the store.
    let held = held_updates(backend).await.unwrap_or_else(|e| {
        tracing::warn!(
            component_id = %component_id,
            update_id = %update_id,
            error = ?e,
            "held updates unavailable; reporting no part present"
        );
        Vec::new()
    });
    // The held parts of this update; if the executor does not hold it by
    // this id, any part it holds for this component.
    let held_names: Vec<String> = match held.iter().find(|h| h.id == update_id) {
        Some(h) => h.parts.iter().map(|p| p.name.clone()).collect(),
        None => held
            .iter()
            .flat_map(|h| h.parts.iter().map(|p| p.name.clone()))
            .collect(),
    };
    let items: Vec<PartStatusEntry> = parts
        .iter()
        .map(|p| {
            let mut item = part_status_entry(tree, at, &component_id, &update_id, p);
            item.present = held_names
                .iter()
                .any(|name| held_part_matches(&p.part_id, name));
            item
        })
        .collect();
    Ok(Json(BulkDataListResponse { items }))
}

/// PUT /vehicle/v1/components/{component_id}/updates/{update_id}/bulk-data/{part_id}
pub async fn put_bulk_data_part(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id, part_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    bulk_data_part(
        state,
        tree,
        UpdatePath::Component,
        (component_id, update_id, part_id),
        headers,
        body,
    )
    .await
}

/// GET /vehicle/v1/components/{component_id}/updates/{update_id}/bulk-data/{part_id}
pub async fn get_bulk_data_part(
    State(state): State<AppState>,
    Path((component_id, update_id, part_id)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    read_part(&state, &component_id, &update_id, &part_id).await
}

/// A part as uploaded, streamed from the backend ([`sovd_core::DiagnosticBackend::read_part`])
/// with its recorded `Content-Type`, its size as `Content-Length` and its `ETag`. 404 for an
/// update or part this server holds no record of, or a part the backend no longer keeps; 501
/// when the backend cannot read parts back.
async fn read_part(
    state: &AppState,
    component_id: &str,
    update_id: &str,
    part_id: &str,
) -> Result<Response, ApiError> {
    let backend = state.get_backend(component_id)?;
    let part = state
        .updates
        .0
        .lock()
        .get(&UpdateKey::new(component_id, update_id))
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?
        .parts
        .iter()
        .find(|p| p.part_id == part_id)
        .cloned()
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} has no part {part_id:?}")))?;
    let stream = backend.read_part(&part.file_id).await?;
    let mut headers = etag_headers(&part.sha256)?;
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(part.mimetype.as_deref().unwrap_or(DEFAULT_PART_MIMETYPE))
            .map_err(|e| ApiError::Internal(format!("bad Content-Type header: {e}")))?,
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(part.size));
    Ok((StatusCode::OK, headers, Body::from_stream(stream)).into_response())
}

/// POST /vehicle/v1/components/{component_id}/updates/{update_id}/bulk-data
pub async fn post_bulk_data_part(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    Path((component_id, update_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    let path = (component_id, update_id);
    bulk_data_post(state, tree, UpdatePath::Component, path, headers, body).await
}

/// The legacy `PUT {update}/bulk-data/{part_id}`: [`store_part`], answered
/// with the pre-§7.20 body.
async fn bulk_data_part(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    path: (String, String, String),
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, HeaderMap, Json<PartUploadResponse>), ApiError> {
    tracing::info!(
        legacy_bulk_data_put = true,
        tree = tree.base(),
        user_agent = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "legacy_bulk_data_put: PUT bulk-data part upload"
    );
    let mimetype = content_type(&headers);
    let stored = store_part(state, tree, at, path, mimetype, &headers, body).await?;
    let response_headers = etag_headers(&stored.sha256)?;
    let resp = PartUploadResponse {
        part_id: stored.part_id,
        size: stored.size,
        sha256: stored.sha256,
        href: stored.href,
    };
    Ok((StatusCode::CREATED, response_headers, Json(resp)))
}

/// `POST {update}/bulk-data` — §7.20 upload: the body is the part, named by
/// `Content-Disposition`; 201 + `Location` of the part + Table 303 `{id}`.
async fn bulk_data_post(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    (component_id, update_id): (String, String),
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, HeaderMap, Json<PartCreatedResponse>), ApiError> {
    let part_id = disposition_part_name(&headers)?;
    let mimetype = content_type(&headers);
    let path = (component_id, update_id, part_id);
    let stored = store_part(state, tree, at, path, mimetype, &headers, body).await?;
    let mut response_headers = etag_headers(&stored.sha256)?;
    response_headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&stored.href)
            .map_err(|e| ApiError::Internal(format!("bad Location header: {e}")))?,
    );
    let resp = PartCreatedResponse { id: stored.part_id };
    Ok((StatusCode::CREATED, response_headers, Json(resp)))
}

/// `Content-Type` reported for a part whose upload did not record one.
const DEFAULT_PART_MIMETYPE: &str = "application/octet-stream";

/// An upload's `Content-Type`, recorded as the part's mimetype.
fn content_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The part name of a `POST {update}/bulk-data`: the `filename` parameter of
/// `Content-Disposition`, else its `name`. It must be usable as the part's
/// URL segment (`{update}/bulk-data/{part_id}`): non-empty, no `/`, not `.`
/// or `..`. 400 otherwise, or when the header is absent.
fn disposition_part_name(headers: &HeaderMap) -> Result<String, ApiError> {
    let value = headers
        .get(header::CONTENT_DISPOSITION)
        .ok_or_else(|| {
            ApiError::BadRequest("a bulk-data upload names its part in Content-Disposition".into())
        })?
        .to_str()
        .map_err(|_| ApiError::BadRequest("Content-Disposition is not ASCII".into()))?;
    let params = disposition_params(value);
    let param = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
    };
    let name = param("filename").or_else(|| param("name")).ok_or_else(|| {
        ApiError::BadRequest(
            "Content-Disposition names no part (no filename or name parameter)".into(),
        )
    })?;
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(ApiError::BadRequest(format!(
            "invalid bulk-data part name {name:?}"
        )));
    }
    Ok(name)
}

/// The `key=value` parameters of a `Content-Disposition` value (RFC 6266),
/// after the disposition type; quoted values are unquoted.
fn disposition_params(value: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut chars = value.chars().peekable();
    // Skip the disposition type.
    chars.by_ref().find(|c| *c == ';');
    while chars.peek().is_some() {
        let mut key = String::new();
        let mut has_value = false;
        for c in chars.by_ref() {
            match c {
                '=' => {
                    has_value = true;
                    break;
                }
                ';' => break,
                c => key.push(c),
            }
        }
        let mut val = String::new();
        if has_value {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            if chars.next_if_eq(&'"').is_some() {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => val.extend(chars.next()),
                        c => val.push(c),
                    }
                }
                chars.by_ref().find(|c| *c == ';');
            } else {
                val.extend(chars.by_ref().take_while(|c| *c != ';'));
            }
        }
        let key = key.trim();
        if !key.is_empty() {
            params.push((key.to_string(), val.trim().to_string()));
        }
    }
    params
}

/// The `ETag` of an uploaded part: its SHA-256.
fn etag_headers(sha256: &str) -> Result<HeaderMap, ApiError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{sha256}\""))
            .map_err(|e| ApiError::Internal(format!("bad ETag header: {e}")))?,
    );
    Ok(headers)
}

/// A part [`store_part`] recorded.
struct StoredPart {
    part_id: String,
    size: u64,
    sha256: String,
    href: String,
}

/// Stream `body` to the backend as part `part_id` of the update and record
/// it (replacing a part of that id), the shared core of the `POST` and the
/// legacy `PUT` upload.
async fn store_part(
    state: AppState,
    tree: Tree,
    at: UpdatePath,
    (component_id, update_id, part_id): (String, String, String),
    mimetype: Option<String>,
    headers: &HeaderMap,
    body: Body,
) -> Result<StoredPart, ApiError> {
    let backend = state.get_backend(&component_id)?;
    let key = UpdateKey::new(&component_id, &update_id);
    let registration_token = {
        let mut store = state.updates.0.lock();
        let entry = store
            .get_mut(&key)
            .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))?;
        if entry.state == UpdateState::Registered && entry.status == Status::InProgress {
            return Err(ApiError::UpdateInProgress(format!(
                "update {update_id} is still being registered"
            )));
        }
        if !matches!(
            entry.state,
            UpdateState::Registered | UpdateState::Uploading
        ) {
            return Err(ApiError::Conflict(format!(
                "update {update_id} is in state {} — parts can only be uploaded \
                 while Registered or Uploading",
                entry.state.as_str()
            )));
        }
        entry.uploads_in_progress += 1;
        entry.registration_token
    };

    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    let hasher = Arc::new(Mutex::new(Sha256::new()));
    let size_counter = Arc::new(AtomicU64::new(0));
    let hasher_clone = hasher.clone();
    let size_clone = size_counter.clone();
    let data_stream = body.into_data_stream().map(move |chunk_res| {
        let chunk =
            chunk_res.map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
        size_clone.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        if let Ok(mut h) = hasher_clone.lock() {
            h.update(&chunk);
        }
        Ok(chunk)
    });
    let pkg_stream: PackageStream = Box::pin(data_stream);
    let file_id = match backend
        .receive_package_part(&part_id, pkg_stream, content_length)
        .await
    {
        Ok(file_id) => file_id,
        Err(error) => {
            let _ = mutate_entry(&state, &key, registration_token, |entry| {
                entry.uploads_in_progress = entry.uploads_in_progress.saturating_sub(1);
            });
            return Err(error.into());
        }
    };

    let final_size = size_counter.load(Ordering::Relaxed);
    let digest = hasher
        .lock()
        .map_err(|e| ApiError::Internal(format!("hasher mutex poisoned: {e}")))?
        .clone()
        .finalize();
    let sha256 = hex::encode(digest);

    let stored = {
        let mut store = state.updates.0.lock();
        match store.get_mut(&key) {
            Some(entry) if entry.registration_token == registration_token => {
                entry.uploads_in_progress = entry.uploads_in_progress.saturating_sub(1);
                if entry.phase != Phase::Prepare
                    || entry.status != Status::Pending
                    || !matches!(
                        entry.state,
                        UpdateState::Registered | UpdateState::Uploading
                    )
                {
                    false
                } else {
                    entry.parts.retain(|p| p.part_id != part_id);
                    entry.parts.push(UpdatePart {
                        part_id: part_id.clone(),
                        size: final_size,
                        sha256: sha256.clone(),
                        mimetype,
                        file_id,
                    });
                    entry.state = UpdateState::Uploading;
                    true
                }
            }
            _ => false,
        }
    };
    if !stored {
        return Err(ApiError::Conflict(format!(
            "update {update_id} was deleted or replaced while part {part_id:?} was uploading"
        )));
    }

    let href = format!(
        "{}/{}/bulk-data/{}",
        at.collection(tree, &component_id),
        enc(&update_id),
        enc(&part_id)
    );
    Ok(StoredPart {
        part_id,
        size: final_size,
        sha256,
        href,
    })
}

// ---------------------------------------------------------------------------
// Node-level collection: `{base}/updates` (ISO 17978-3 §7.18.1.1 names the
// server root the primary location). An alias of the per-component
// collections: a registration names its component in `target`, every other
// verb resolves the component from the update id and runs the per-component
// handler, with the URLs it emits rooted at `{base}/updates`. See
// `docs/x-update.md` "Node-level collection".
// ---------------------------------------------------------------------------

/// `POST {base}/updates` — register on the component named by `target`, one
/// of the root document's `x-update.update-targets`. The id must be free on
/// every other component (409 otherwise); on `target` itself the answer is
/// that of `POST {base}/components/{target}/updates`.
pub async fn register_node_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    body: Option<Json<RegisterUpdateRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let target = match req.target.as_deref() {
        None => {
            return Err(ApiError::BadRequest(
                "a registration on the node-level collection names its component in `target`"
                    .into(),
            ))
        }
        Some(target) if !update_targets(&state).iter().any(|(id, _)| *id == target) => {
            return Err(ApiError::BadRequest(format!(
                "target {target:?} is not one of x-update.update-targets"
            )))
        }
        Some(target) => target.to_string(),
    };
    authorize_component(tree, client.as_deref(), &target)?;
    // Ids other components' executors hold count as taken; the store is
    // checked under its lock at insertion.
    if let Some(id) = req.id.as_deref() {
        for (owner, backend) in update_targets(&state) {
            if owner != target && held_updates(backend).await?.iter().any(|h| h.id == id) {
                return Err(duplicate_node_id(id, owner));
            }
        }
    }
    register(state, tree, target, req, UpdatePath::Node).await
}

/// `GET {base}/updates` — the update ids of every update target the client
/// may access, registered or held; same `origin` gate as [`list_updates`].
pub async fn list_node_updates(
    State(state): State<AppState>,
    client: Option<Extension<ClientContext>>,
    Query(query): Query<ListUpdatesQuery>,
) -> Result<Json<UpdatesListResponse>, ApiError> {
    if !origin_lists_catalog(query.origin.as_deref())? {
        return Ok(Json(UpdatesListResponse { items: Vec::new() }));
    }
    let client = client.as_deref();
    let targets: Vec<_> = update_targets(&state)
        .into_iter()
        .filter(|(id, _)| client.is_none_or(|c| c.can_access_component(id)))
        .collect();
    let mut items: Vec<String> = state
        .updates
        .0
        .lock()
        .keys()
        .filter(|key| targets.iter().any(|(id, _)| *id == key.component_id()))
        .map(|key| key.update_id().to_string())
        .collect();
    for (_, backend) in &targets {
        items.extend(held_updates(backend).await?.into_iter().map(|h| h.id));
    }
    items.sort();
    items.dedup();
    Ok(Json(UpdatesListResponse { items }))
}

/// `GET {base}/updates/{update_id}`.
pub async fn get_node_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<Json<UpdateDetail>, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    get_update(State(state), Extension(tree), Path((owner, update_id))).await
}

/// `DELETE {base}/updates/{update_id}`.
pub async fn delete_node_update(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<Response, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    delete_update(State(state), Extension(tree), Path((owner, update_id))).await
}

/// `GET {base}/updates/{update_id}/status`.
pub async fn get_node_status(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<Json<UpdateStatusBody>, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    get_status(State(state), Extension(tree), Path((owner, update_id))).await
}

/// `GET {base}/updates/{update_id}/bulk-data`.
pub async fn list_node_bulk_data(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<Json<BulkDataListResponse>, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    bulk_data_list(state, tree, UpdatePath::Node, owner, update_id).await
}

/// `PUT {base}/updates/{update_id}/bulk-data/{part_id}`.
pub async fn put_node_bulk_data_part(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path((update_id, part_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    let path = (owner, update_id, part_id);
    bulk_data_part(state, tree, UpdatePath::Node, path, headers, body).await
}

/// `GET {base}/updates/{update_id}/bulk-data/{part_id}`.
pub async fn get_node_bulk_data_part(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path((update_id, part_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    read_part(&state, &owner, &update_id, &part_id).await
}

/// `POST {base}/updates/{update_id}/bulk-data`.
pub async fn post_node_bulk_data_part(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    bulk_data_post(
        state,
        tree,
        UpdatePath::Node,
        (owner, update_id),
        headers,
        body,
    )
    .await
}

/// `PUT {base}/updates/{update_id}/prepare`.
pub async fn put_node_prepare(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    put_prepare_inner(state, tree, UpdatePath::Node, owner, update_id, None).await
}

/// `PUT {base}/updates/{update_id}/execute`.
pub async fn put_node_execute(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
    Query(query): Query<ExecuteQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    put_execute_inner(
        state,
        tree,
        UpdatePath::Node,
        owner,
        update_id,
        query,
        None,
        client.as_deref(),
    )
    .await
}

/// `PUT {base}/updates/{update_id}/automated`.
pub async fn put_node_automated(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    automated(state, tree, UpdatePath::Node, owner, update_id).await
}

/// `PUT {base}/updates/{update_id}/x-ota-commit`.
pub async fn put_node_x_ota_commit(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    x_ota_commit(&state, tree, UpdatePath::Node, &owner, &update_id).await
}

/// `PUT {base}/updates/{update_id}/x-ota-rollback`.
pub async fn put_node_x_ota_rollback(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    x_ota_rollback(&state, tree, UpdatePath::Node, &owner, &update_id)
}

/// `PUT {base}/updates/{update_id}/x-update-commit`.
pub async fn put_node_x_update_commit(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    x_update_commit(&state, tree, UpdatePath::Node, &owner, &update_id).await
}

/// `PUT {base}/updates/{update_id}/x-update-rollback`.
pub async fn put_node_x_update_rollback(
    State(state): State<AppState>,
    Extension(tree): Extension<Tree>,
    client: Option<Extension<ClientContext>>,
    uri: Uri,
    Path(update_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let owner = node_owner(&state, tree, client.as_deref(), &uri, &update_id).await?;
    x_update_rollback(&state, tree, UpdatePath::Node, &owner, &update_id).await
}

/// The components whose backend supports software update (the root
/// document's `x-update.update-targets`), sorted by id.
fn update_targets(state: &AppState) -> Vec<(&str, &Arc<dyn sovd_core::DiagnosticBackend>)> {
    let mut targets: Vec<_> = state
        .backends()
        .iter()
        .filter(|(_, backend)| backend.capabilities().software_update)
        .map(|(id, backend)| (id.as_str(), backend))
        .collect();
    targets.sort_by_key(|(id, _)| *id);
    targets
}

/// The component a node-level `{base}/updates/{update_id}/…` request
/// addresses: the one that has the update registered or, failing that, whose
/// executor holds it. The client's component scope is then checked as for a
/// component-addressed route.
async fn node_owner(
    state: &AppState,
    tree: Tree,
    client: Option<&ClientContext>,
    uri: &Uri,
    update_id: &str,
) -> Result<String, ApiError> {
    let mut owners: Vec<String> = state
        .updates
        .0
        .lock()
        .keys()
        .filter(|key| key.update_id() == update_id)
        .map(|key| key.component_id().to_string())
        .collect();
    if owners.is_empty() {
        for (id, backend) in update_targets(state) {
            if held_updates(backend)
                .await?
                .iter()
                .any(|h| h.id == update_id)
            {
                owners.push(id.to_string());
            }
        }
    }
    owners.sort();
    match owners.as_slice() {
        [] => Err(ApiError::NotFound(format!(
            "No resource at {}",
            crate::topology::served_form(uri.path().to_owned())
        ))),
        [owner] => {
            authorize_component(tree, client, owner)?;
            Ok(owner.clone())
        }
        _ => Err(ApiError::Conflict(format!(
            "update id '{update_id}' is registered on several components ({}); \
             use the entity-level collection",
            owners.join(", ")
        ))),
    }
}

/// The component-scope check the auth middleware makes on a
/// component-addressed route (C-031), for a node-level route whose component
/// is known only from the request: 403 under `/v1`, the legacy tree's 401.
fn authorize_component(
    tree: Tree,
    client: Option<&ClientContext>,
    component_id: &str,
) -> Result<(), ApiError> {
    match client {
        Some(ctx) if !ctx.can_access_component(component_id) => {
            let msg = format!("client not authorized for component '{component_id}'");
            Err(match tree {
                Tree::V1 => ApiError::Forbidden(msg),
                #[cfg(feature = "legacy-tree")]
                Tree::Legacy => ApiError::Unauthorized(msg),
            })
        }
        _ => Ok(()),
    }
}

/// 409 for a node-level registration whose id is taken on `owner`.
fn duplicate_node_id(update_id: &str, owner: &str) -> ApiError {
    ApiError::UpdateInProgress(format!(
        "update package {update_id:?} is already registered on {owner:?}; \
         an id is registered on one component only in the node-level collection"
    ))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn remove_registration(state: &AppState, key: &UpdateKey, registration_token: Uuid) {
    let mut store = state.updates.0.lock();
    if store
        .get(key)
        .is_some_and(|entry| entry.registration_token == registration_token)
    {
        store.remove(key);
    }
}

fn part_status_entry(
    tree: Tree,
    at: UpdatePath,
    component_id: &str,
    update_id: &str,
    p: &UpdatePart,
) -> PartStatusEntry {
    let mut item = PartStatusEntry {
        id: None,
        mimetype: None,
        part_id: p.part_id.clone(),
        size: p.size,
        sha256: p.sha256.clone(),
        hash: None,
        hash_algorithm: None,
        href: Some(format!(
            "{}/{}/bulk-data/{}",
            at.collection(tree, component_id),
            enc(update_id),
            enc(&p.part_id)
        )),
        present: false,
    };
    describe_part(tree, &mut item, p.mimetype.as_deref());
    item
}

/// Fill the Table 298 members of a listed part under `/v1`; the legacy
/// tree's listing keeps its pre-Table-298 shape.
fn describe_part(tree: Tree, item: &mut PartStatusEntry, mimetype: Option<&str>) {
    if tree != Tree::V1 {
        return;
    }
    item.id = Some(item.part_id.clone());
    item.mimetype = Some(mimetype.unwrap_or(DEFAULT_PART_MIMETYPE).to_string());
    item.hash = Some(item.sha256.clone());
    item.hash_algorithm = Some("sha256");
}

/// The updates the component's executor holds. An executor that does not
/// report held updates (`NotSupported`) holds none.
async fn held_updates(
    backend: &Arc<dyn sovd_core::DiagnosticBackend>,
) -> Result<Vec<HeldUpdate>, ApiError> {
    match backend.held_updates().await {
        Ok(held) => Ok(held),
        Err(sovd_core::BackendError::NotSupported(_)) => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// The held update with this id; 404 when the executor does not hold it.
async fn held_update(
    backend: &Arc<dyn sovd_core::DiagnosticBackend>,
    update_id: &str,
) -> Result<HeldUpdate, ApiError> {
    held_updates(backend)
        .await?
        .into_iter()
        .find(|h| h.id == update_id)
        .ok_or_else(|| ApiError::NotFound(format!("update {update_id} not found")))
}

/// Whether a registered part id names the held part `name`: the executor
/// reports the stored name (`kernel`), a client may address it by payload
/// uri (`#kernel`).
fn held_part_matches(part_id: &str, name: &str) -> bool {
    part_id == name || part_id.strip_prefix('#') == Some(name)
}

/// Table 261 descriptor of a held update: no register body is known, so the
/// name is the id and the size is that of the held parts.
fn held_descriptor(component_id: &str, held: &HeldUpdate) -> UpdatePackageDescriptor {
    let ctx = UpdatePackageContext {
        id: &held.id,
        component_id,
        register_body: None,
        parts: &[],
    };
    let mut descriptor = sovd_core::default_descriptor_from_context(&ctx);
    descriptor.size = held
        .parts
        .iter()
        .map(|p| p.size)
        .sum::<u64>()
        .div_ceil(1024);
    descriptor
}

/// Table 270 status of a held update, from the executor's held state.
fn held_status(
    target: Option<String>,
    verdict_scope: Option<XUpdateVerdictScope>,
    state: &HeldState,
    reset_kind: Option<sovd_core::ResetKind>,
) -> UpdateStatusBody {
    let (phase, status, x_state) = match state {
        HeldState::Preparing => (Phase::Prepare, Status::InProgress, XUpdateState::Preparing),
        HeldState::Prepared => (Phase::Prepare, Status::Completed, XUpdateState::Prepared),
        HeldState::Executing => (Phase::Execute, Status::InProgress, XUpdateState::Executing),
        HeldState::Executed => (Phase::Execute, Status::InProgress, XUpdateState::Executed),
    };
    UpdateStatusBody {
        phase: phase.as_str(),
        status: status.as_str(),
        progress: None,
        step: None,
        error: None,
        substate: None,
        reset_kind,
        x_update: Some(XUpdateStatus {
            state: x_state,
            reset_kind: reset_kind.map(Into::into),
            target,
            verdict_scope,
        }),
    }
}

/// Block until the backend's flash transfer reaches a settled state
/// (`AwaitingActivation` or beyond, or a terminal failure).  The
/// `backend.start_flash` call spawns the actual UDS download as a
/// background task; this helper bridges that asynchrony for the
/// /updates wire which is otherwise synchronous.  Bounded by a 30 s
/// wait — beyond that the caller can re-issue `verify` (idempotent)
/// or `abort`.
async fn await_flash_settled(
    backend: &dyn sovd_core::DiagnosticBackend,
    transfer_id: &str,
) -> Result<(), ApiError> {
    use sovd_core::FlashState;
    for _ in 0..300 {
        let status = backend.get_flash_status(transfer_id).await?;
        if matches!(
            status.state,
            FlashState::AwaitingActivation
                | FlashState::Validated
                | FlashState::AwaitingReboot
                | FlashState::Activated
                | FlashState::Complete
                | FlashState::Committed
        ) {
            return Ok(());
        }
        if matches!(status.state, FlashState::Failed) {
            return Err(ApiError::Conflict(format!(
                "flash transfer failed during verify: state={:?}",
                status.state
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(ApiError::GatewayTimeout(
        "flash transfer did not settle within 30s after start_flash".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovd_core::FlashState;

    fn entry(
        phase: Phase,
        status: Status,
        substate: Option<&'static str>,
        state: UpdateState,
    ) -> UpdatesEntry {
        UpdatesEntry {
            phase,
            status,
            substate,
            state,
            ..Default::default()
        }
    }

    #[test]
    fn x_update_wire_strings() {
        let body = UpdateStatusBody {
            phase: Phase::Execute.as_str(),
            status: Status::Failed.as_str(),
            progress: None,
            step: None,
            error: None,
            substate: None,
            reset_kind: None,
            x_update: Some(XUpdateStatus {
                state: XUpdateState::RolledBack,
                reset_kind: Some(sovd_core::ResetKind::RequiresEcuReset.into()),
                target: None,
                verdict_scope: None,
            }),
        };
        let json = serde_json::to_string(&body).unwrap();
        assert!(
            json.contains(r#""x-update":{"state":"ROLLED_BACK","reset_kind":"node"}"#),
            "{json}"
        );
        assert_eq!(
            serde_json::to_value(XUpdateState::RollingBack).unwrap(),
            "ROLLING_BACK"
        );
        assert_eq!(
            serde_json::to_value(XUpdateResetKind::from(sovd_core::ResetKind::None)).unwrap(),
            "none"
        );
        assert_eq!(
            serde_json::to_value(XUpdateResetKind::from(sovd_core::ResetKind::Local)).unwrap(),
            "component"
        );
    }

    #[test]
    fn x_update_state_derivation() {
        use Phase::*;
        use Status::*;
        let reg = UpdateState::Registered;
        let act = Some(FlashState::Activated);
        let cases: &[(UpdatesEntry, Option<FlashState>, XUpdateState)] = &[
            (
                entry(Prepare, Pending, None, reg),
                None,
                XUpdateState::Ready,
            ),
            (
                entry(Prepare, InProgress, None, reg),
                None,
                XUpdateState::Preparing,
            ),
            (
                entry(Prepare, Completed, None, reg),
                None,
                XUpdateState::Prepared,
            ),
            (
                entry(Prepare, Failed, None, reg),
                None,
                XUpdateState::Failed,
            ),
            (
                entry(Execute, InProgress, None, reg),
                act,
                XUpdateState::Executing,
            ),
            (
                entry(Execute, InProgress, Some("awaiting-verdict"), reg),
                act,
                XUpdateState::Executed,
            ),
            (
                entry(Execute, InProgress, Some("awaiting-verdict"), reg),
                Some(FlashState::AwaitingReboot),
                XUpdateState::Executing,
            ),
            (
                entry(Execute, InProgress, Some("awaiting-verdict"), reg),
                None,
                XUpdateState::Executing,
            ),
            (
                entry(Execute, InProgress, Some("committing"), reg),
                act,
                XUpdateState::Committing,
            ),
            (
                entry(Execute, InProgress, Some("rolling-back"), reg),
                act,
                XUpdateState::RollingBack,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Committed),
                None,
                XUpdateState::Committed,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Finalized),
                Some(FlashState::Committed),
                XUpdateState::Committed,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Finalized),
                act,
                XUpdateState::Executed,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Finalized),
                Some(FlashState::AwaitingReboot),
                XUpdateState::Executing,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Finalized),
                None,
                XUpdateState::Executing,
            ),
            (
                entry(Execute, Completed, None, UpdateState::Verified),
                None,
                XUpdateState::Committed,
            ),
            (
                entry(Execute, Failed, None, UpdateState::RolledBack),
                None,
                XUpdateState::RolledBack,
            ),
            (
                entry(Execute, Failed, None, reg),
                None,
                XUpdateState::Failed,
            ),
        ];
        for (e, activation, want) in cases {
            assert_eq!(
                x_update_state(e, *activation),
                *want,
                "{:?}/{:?} substate={:?} state={:?} activation={:?}",
                e.phase,
                e.status,
                e.substate,
                e.state,
                activation
            );
        }
    }
}
