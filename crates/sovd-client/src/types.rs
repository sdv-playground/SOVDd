//! Request and response types for SOVD client

use serde::{Deserialize, Serialize};

// =============================================================================
// Component Types
// =============================================================================

/// Component information returned by the server
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Component {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "type")]
    pub component_type: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    /// Component capabilities (returned by detail endpoint)
    #[serde(default)]
    pub capabilities: Option<ComponentCapabilities>,
    /// Data endpoint URL
    #[serde(default)]
    pub data: Option<String>,
    /// Faults endpoint URL
    #[serde(default)]
    pub faults: Option<String>,
    /// Operations endpoint URL
    #[serde(default)]
    pub operations: Option<String>,
    /// Logs endpoint URL (if supported)
    #[serde(default)]
    pub logs: Option<String>,
    /// Sub-entities/apps endpoint URL (if supported)
    #[serde(default)]
    pub apps: Option<String>,
}

/// Component capabilities
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComponentCapabilities {
    #[serde(default)]
    pub read_data: bool,
    #[serde(default)]
    pub write_data: bool,
    #[serde(default)]
    pub faults: bool,
    #[serde(default)]
    pub clear_faults: bool,
    #[serde(default)]
    pub logs: bool,
    #[serde(default)]
    pub operations: bool,
    #[serde(default)]
    pub software_update: bool,
    #[serde(default)]
    pub io_control: bool,
    #[serde(default)]
    pub sessions: bool,
    #[serde(default)]
    pub security: bool,
    #[serde(default)]
    pub sub_entities: bool,
    #[serde(default)]
    pub subscriptions: bool,
    /// §7.20 bulk-data collection (log-file download / large payloads).
    #[serde(default)]
    pub bulk_data: bool,
    /// §7.9 diagnostics collection (read-only system probes).
    #[serde(default)]
    pub diagnostics: bool,
    /// §7.12 configurations collection (read/write/reset configurations).
    #[serde(default)]
    pub configurations: bool,
    /// Vendor extension: the component's x-update executor properties.
    /// Absent when the server does not advertise them → `None`.
    #[serde(default, rename = "x-update", skip_serializing_if = "Option::is_none")]
    pub x_update: Option<XUpdateCapability>,
}

/// `capabilities.x-update` member of a component (`docs/x-update.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct XUpdateCapability {
    /// Whether an update pauses in trial for a verdict (`true`) or completes
    /// without one (`false`). `None` when the server cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<bool>,
    /// Where that verdict is given. Served under `/v1` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_scope: Option<VerdictScope>,
    /// The transfer modes the executor supports, preferred first (`push`,
    /// `pull`). Strings, so a future mode does not fail the parse. Served
    /// under `/v1` only; empty when absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfer: Vec<String>,
}

/// Where a verdict (commit / rollback) on an update is settled — the
/// `x-update.verdict_scope` member a `/v1` server serves on an update's status
/// and on a component's `capabilities.x-update` (`docs/x-update.md`).
///
/// Open: a value this client does not know parses as [`VerdictScope::Other`]
/// instead of failing the whole answer, as the other x-update members are kept
/// as strings for the same reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictScope {
    /// `update`: each update is settled by its own verdict verbs.
    Update,
    /// `node`: the update is a member of a node transaction, settled by the
    /// node operation; a per-update verdict is refused (409).
    Node,
    /// A value this client does not know, as served.
    Other(String),
}

impl VerdictScope {
    /// The wire value.
    pub fn as_str(&self) -> &str {
        match self {
            VerdictScope::Update => "update",
            VerdictScope::Node => "node",
            VerdictScope::Other(s) => s,
        }
    }
}

impl std::fmt::Display for VerdictScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for VerdictScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for VerdictScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "update" => VerdictScope::Update,
            "node" => VerdictScope::Node,
            _ => VerdictScope::Other(s),
        })
    }
}

/// List of components response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentList {
    pub items: Vec<Component>,
}

// =============================================================================
// Bulk-data (SOVD §7.20) — the spec-native large-payload / log-file download.
// =============================================================================

/// `GET /{entity}/bulk-data` — one category.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkCategoryRef {
    pub id: String,
    #[serde(default)]
    pub href: Option<String>,
}

/// `GET /{entity}/bulk-data/{category}` — one downloadable item's metadata.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkItemRef {
    pub id: String,
    #[serde(default)]
    pub size: u64,
    /// RFC 3339 UTC creation/mtime.
    #[serde(default)]
    pub created: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
}

/// Envelope for the category list.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkCategoriesResponse {
    #[serde(default)]
    pub items: Vec<BulkCategoryRef>,
}

/// Envelope for the item list.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkItemsResponse {
    #[serde(default)]
    pub items: Vec<BulkItemRef>,
}

// =============================================================================
// Data/Parameter Types
// =============================================================================

/// Parameter/DID information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterInfo {
    /// SOVD-compliant parameter identifier (semantic name or DID fallback)
    /// Use this in API calls: /data/{id}
    pub id: String,
    /// DID in hex format (for UDS debugging)
    pub did: String,
    /// Display name
    #[serde(default)]
    pub name: Option<String>,
    /// Data type (e.g., "uint8", "uint16")
    #[serde(default)]
    pub data_type: Option<String>,
    /// Unit
    #[serde(default)]
    pub unit: Option<String>,
    /// ISO 17978-3 §7.9 data category (Table 70 `ValueMetaData.category`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<sovd_core::DataCategory>,
    /// Whether this parameter supports writing
    #[serde(default)]
    pub writable: bool,
    /// API endpoint
    pub href: String,
}

/// Parameters list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParametersResponse {
    pub count: usize,
    pub items: Vec<ParameterInfo>,
}

/// Data read response (DID response format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataResponse {
    /// DID in hex format
    pub did: Option<String>,
    /// Decoded value (or raw hex if no conversion). A body carries it as one of
    /// two members, never both (a body with both fails to parse): the legacy
    /// `/vehicle/v1` `value`, or `data` of the ISO 17978-3 `ReadValue` that a
    /// `/v1` data read is.
    #[serde(alias = "data")]
    pub value: serde_json::Value,
    /// Unit (if conversion registered)
    #[serde(default)]
    pub unit: Option<String>,
    /// Raw hex bytes
    #[serde(default)]
    pub raw: Option<String>,
    /// Byte length
    #[serde(default)]
    pub length: Option<usize>,
    /// Whether conversion was applied
    #[serde(default)]
    pub converted: Option<bool>,
    /// Server-side read time, RFC 3339 (ISO 17978-3 C-050).
    #[serde(default)]
    pub timestamp: Option<String>,
}

impl DataResponse {
    /// Get raw bytes from the response
    ///
    /// Useful for client-side conversion of private data when the server
    /// doesn't have the DID definition.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let response = client.read_data_raw("ecu", "F405").await?;
    /// let raw_bytes = response.raw_bytes()?;
    /// // Apply your own conversion: value = raw * scale + offset
    /// let temp = raw_bytes[0] as f64 * 1.0 + (-40.0);
    /// ```
    pub fn raw_bytes(&self) -> Result<Vec<u8>, String> {
        self.raw
            .as_ref()
            .ok_or_else(|| "No raw bytes in response".to_string())
            .and_then(|hex_str| {
                hex::decode(hex_str).map_err(|e| format!("Invalid hex in raw field: {}", e))
            })
    }

    /// Check if this response has server-side conversion applied
    pub fn is_converted(&self) -> bool {
        self.converted.unwrap_or(false)
    }

    /// Get value as f64 (for numeric values)
    pub fn as_f64(&self) -> Option<f64> {
        self.value.as_f64()
    }

    /// Get value as i64 (for integer values)
    pub fn as_i64(&self) -> Option<i64> {
        self.value.as_i64()
    }

    /// Get value as string
    pub fn as_str(&self) -> Option<&str> {
        self.value.as_str()
    }
}

/// Multiple data values response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataListResponse {
    pub data: Vec<DataResponse>,
}

/// Write data request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteDataRequest {
    pub value: serde_json::Value,
}

// =============================================================================
// Fault Types
// =============================================================================

/// Fault/DTC information per ISO 17978-3 §7.8 Table 61.
/// `severity` is integer 1..4 (1=Critical, 2=Error, 3=Warning, 4=Info).
///
/// The non-spec `id`, `category`, `active` extras were dropped in
/// Phase F.6.  Clients derive "active" from `status.testFailed`; the
/// id is implicit in the resource path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultInfo {
    pub code: String,
    pub fault_name: String,
    pub severity: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symptom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_translation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symptom_translation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<serde_json::Value>,
    pub href: String,
}

/// Faults list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultsResponse {
    pub items: Vec<FaultInfo>,
    #[serde(default)]
    pub total_count: usize,
}

/// Clear faults response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClearFaultsResponse {
    pub success: bool,
    #[serde(default)]
    pub cleared_count: Option<u32>,
    #[serde(default)]
    pub message: Option<String>,
}

// =============================================================================
// Operation Types
// =============================================================================

/// Operation information.
///
/// Carries the spec routine fields plus IO control fields (per
/// ISO 17978-3 C-133: UDS InputOutputControl folds under /operations).
/// IO control fields are `Some(_)` only when the server marked the
/// operation as an output (sets `output_id`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub requires_security: bool,
    #[serde(default)]
    pub security_level: u8,
    pub href: String,

    // i18n
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_translation_id: Option<String>,

    // IO control (UDS 0x2F) — present only for outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controlled_by_tester: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<bool>,
}

/// Operations list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationsResponse {
    pub items: Vec<OperationInfo>,
}

/// Operation start request body — ISO 17978-3 §7.14.
///
/// `parameters` is polymorphic: a hex string for RoutineControl (0x31)
/// or a JSON object `{ "action": "...", "value"?: ... }` for
/// InputOutputControl (0x2F).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartExecutionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
}

/// Status of an operation execution — ISO 17978-3 §7.14 line 387.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    /// Operation is currently running.
    Running,
    /// Operation completed successfully.
    Completed,
    /// Operation failed.
    Failed,
    /// Operation was stopped (UDS RoutineControl 0x31 0x02).
    Stopped,
}

impl std::fmt::Display for OperationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OperationStatus::Running => write!(f, "running"),
            OperationStatus::Completed => write!(f, "completed"),
            OperationStatus::Failed => write!(f, "failed"),
            OperationStatus::Stopped => write!(f, "stopped"),
        }
    }
}

/// Operation execution resource — ISO 17978-3 §7.14 (mirror of
/// `sovd_core::OperationExecution`).
///
/// The server allocates `execution_id` on POST and returns it in the
/// `Location` header.  Clients re-use it for `GET .../executions/{exec_id}`
/// polls and `DELETE .../executions/{exec_id}` stop calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationExecution {
    pub execution_id: String,
    pub operation_id: String,
    pub status: OperationStatus,
    /// Result payload (if completed) — opaque JSON, schema is operation-defined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error message (if status == failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// RFC 3339 start time.
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

// =============================================================================
// Script (developer-registered test) Types — SOVD §7.15
// =============================================================================
//
// `scripts` exposes developer-registered TESTS: a script = a registered test,
// an execution = a test run. Mirrors the server wire shapes in
// `sovd-api::handlers::scripts` (which map `sovd_core::{ScriptInfo,
// ScriptExecution}`). The mechanism is framework-agnostic — the test's own
// framework output rides in `stdout_tail`; the log-cursor BRACKET
// (`log_from`/`log_to`) lets a tester page exactly the run's log window.

/// One registered script (test) — §7.15 metadata (mirror of the server
/// `ScriptRef` / `sovd_core::ScriptInfo`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptInfo {
    /// Script id, unique within the entity — for tests, `<layer>.<id>`.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Resource URL for this script (server-provided).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScriptsResponse {
    pub items: Vec<ScriptInfo>,
}

/// Lifecycle status of a script (test) execution — §7.15 execution.status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptStatus {
    /// The test is still running (async backend); poll again.
    Running,
    /// The test has finished — `verdict` + output tails are populated.
    Done,
}

impl std::fmt::Display for ScriptStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptStatus::Running => write!(f, "running"),
            ScriptStatus::Done => write!(f, "done"),
        }
    }
}

/// A finished test's verdict — passed through the developer's framework outcome
/// per the entry's `result` interpreter. `Error` (couldn't run / read the
/// result) is distinct from a clean `Fail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptVerdict {
    Pass,
    Fail,
    Error,
}

impl std::fmt::Display for ScriptVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptVerdict::Pass => write!(f, "pass"),
            ScriptVerdict::Fail => write!(f, "fail"),
            ScriptVerdict::Error => write!(f, "error"),
        }
    }
}

/// One execution of a script (test) — §7.15 execution resource (mirror of the
/// server `ScriptExecutionResponse` / `sovd_core::ScriptExecution`). Carries the
/// framework's native output tails plus the vendor log-cursor BRACKET.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptExecution {
    pub exec_id: String,
    pub script_id: String,
    pub status: ScriptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ScriptVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// Vendor log-cursor BRACKET: the log tip just BEFORE the run (`log_from`)
    /// and just AFTER (`log_to`). Page `logs after = log_from` to capture
    /// exactly this run's window. Best-effort — `None` when the source can't
    /// name a tip.
    #[serde(default, rename = "x-log-from")]
    pub log_from: Option<String>,
    #[serde(default, rename = "x-log-to")]
    pub log_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

// =============================================================================
// Diagnostic (read-only system probe) Types — SOVD §7.9
// =============================================================================
//
// `diagnostics` exposes a guest's READ-ONLY system probes (mem/df/du/…),
// proxied from its diag-agent. Mirrors the server wire shapes in
// `sovd-api::handlers::diagnostics` (which map `sovd_core::{DiagnosticInfo,
// DiagnosticResult}`). See tasks/diag-agent-design.md.

/// One registered diagnostic probe — §7.9 metadata (mirror of the server
/// `DiagnosticRef` / `sovd_core::DiagnosticInfo`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticInfo {
    /// Probe id, unique within the entity — for guests, `<layer>.<id>`.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Resource URL for this probe (server-provided).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiagnosticsResponse {
    pub items: Vec<DiagnosticInfo>,
}

/// A gathered probe's result — `GET /diagnostics/{id}`. `ok` distinguishes a
/// clean read from a gather failure; `output` is the captured text (bounded by
/// the agent). Mirror of `sovd_core::DiagnosticResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticResult {
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// =============================================================================
// Log Types (for message passing pattern and HPC logs)
// =============================================================================

/// Log entry - supports both text logs and binary dumps
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    /// Unique identifier for this log entry
    pub id: String,
    /// Timestamp of the log entry
    pub timestamp: String,
    /// Log priority/level
    #[serde(alias = "level")]
    pub priority: String,
    /// Log message content
    pub message: String,
    /// Source of the log (service name, container, etc.)
    #[serde(default)]
    pub source: Option<String>,
    /// Process/PID that generated the log
    #[serde(default)]
    pub pid: Option<u32>,
    /// Log type for categorization (e.g., "engine_dump", "diagnostic")
    #[serde(default, rename = "type")]
    pub log_type: Option<String>,
    /// Size of content in bytes (for binary logs)
    #[serde(default)]
    pub size: Option<u64>,
    /// Retrieval status (pending, retrieved, processed)
    #[serde(default)]
    pub status: Option<String>,
    /// URL to download content (for large binary data)
    #[serde(default)]
    pub href: Option<String>,
    /// Structured key/value fields (journald fields, the slog2 `emitter`, …).
    #[serde(default)]
    pub fields: Option<serde_json::Value>,
    /// Additional metadata (trigger, fault codes, etc.)
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    /// Monotonic runtime (seconds since the producer's boot) at which this entry
    /// was logged — jump-proof, unlike `timestamp` (wall clock). The axis the
    /// `x-log-runtime` window filters on. Wire name `x-log-uptime-secs`.
    #[serde(default, rename = "x-log-uptime-secs")]
    pub uptime_secs: Option<u64>,
}

/// Logs response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsResponse {
    /// Log entries (server returns "items")
    #[serde(alias = "logs")]
    pub items: Vec<LogEntry>,
    /// Total count of logs
    #[serde(default, alias = "total")]
    pub total_count: Option<usize>,
    /// Opaque cursor for the next page; feed back as `LogFilter::after`. `None`
    /// once the head is reached — a paging loop stops here. Absent when the
    /// backend doesn't paginate. Wire name `x-log-next-cursor` (vendor ext).
    #[serde(default, rename = "x-log-next-cursor")]
    pub next_cursor: Option<String>,
    /// Oldest position still available (gap detection). Absent when unknown.
    #[serde(default, rename = "x-log-oldest-cursor")]
    pub oldest_cursor: Option<String>,
    /// Cursor at the current head ("now") — poll `after = tip_cursor` to follow
    /// only new entries. Present even when `next_cursor` is None.
    #[serde(default, rename = "x-log-tip-cursor")]
    pub tip_cursor: Option<String>,
}

/// Kind of a log source (how to retrieve it) — mirrors `sovd_core::LogSourceKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogSourceKind {
    /// A live line stream you page (slog2 ring, journald).
    Journal,
    /// A text file downloaded whole via bulk-data.
    File,
    /// A dump artifact (message-passing pattern).
    Dump,
}

/// One entry in the `GET /logs/sources` catalog (vendor extension).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSourceInfo {
    pub name: String,
    pub kind: LogSourceKind,
    /// Whether `/logs/sources/{name}` supports cursor paging.
    #[serde(default)]
    pub cursor: bool,
    /// Known emitter (sub-source) names for a multiplexed journal; may be empty.
    #[serde(default)]
    pub emitters: Vec<String>,
    /// URL to read/download this source.
    #[serde(default)]
    pub href: String,
}

/// Response of `GET /logs/sources`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSourcesResponse {
    pub items: Vec<LogSourceInfo>,
}

/// Log filter for querying logs
#[derive(Debug, Clone, Default, Serialize)]
pub struct LogFilter {
    /// Filter by log type (e.g., "engine_dump", "diagnostic")
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    pub log_type: Option<String>,
    /// Filter by retrieval status (pending, retrieved)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Filter by priority level
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Filter by source
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Filter by EMITTER (sub-source) — comma-separated, prefix-matched. Narrows
    /// within a multi-emitter source (the slog2 ring). Sent as `x-log-emitter`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitter: Option<String>,
    /// EXCLUDE emitters (comma-separated, prefix-matched) — mute a high-volume
    /// sub-source (e.g. `devb_`). Sent as `x-log-emitter-exclude`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitter_exclude: Option<String>,
    /// Maximum number of entries to return
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque pagination cursor — return entries strictly after this position.
    /// From a prior response's `next_cursor`; never constructed by hand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Lower time bound (RFC 3339). Coarse on the host tier (file mtime), precise
    /// on journald. Caveat: the ECU wall clock is non-monotonic across reboots — a
    /// cursor is the reliable resume token; time filters are a convenience.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Upper time bound (RFC 3339). Same caveats as `since`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// RUNTIME window — the last N of the producer's MONOTONIC runtime, as a
    /// duration string (`3h`/`90s`) or bare seconds. Jump-proof: the right axis on
    /// an ECU whose wall clock is unreliable (and, offboard, is the workstation's,
    /// not the device's). Sent as `x-log-runtime`; resolved by the backend against
    /// each source's tip uptime. Prefer this over since/until for "last N".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
}

// =============================================================================
// Sub-entity (App) Types
// =============================================================================

/// App/sub-entity information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "type")]
    pub app_type: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    /// Capabilities (present in detail responses, absent in list responses)
    #[serde(default)]
    pub capabilities: Option<ComponentCapabilities>,
}

/// Apps list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppsResponse {
    pub items: Vec<AppInfo>,
}

// =============================================================================
// Cyclic-subscription Types — ISO 17978-3 §7.10
// =============================================================================

/// Spec line 358 — coarse polling cadence.  Server maps these to
/// concrete rates (fast=20 Hz / normal=5 Hz / slow=1 Hz on SOVDd).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionInterval {
    Fast,
    Normal,
    Slow,
}

/// Request body for `POST .../cyclic-subscriptions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CyclicSubscriptionRequest {
    /// URI-reference to the subscribed parameter.
    pub resource: String,
    pub interval: SubscriptionInterval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u32>,
}

/// Created cyclic subscription (mirror of the server's
/// `CyclicSubscription`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CyclicSubscription {
    pub subscription_id: String,
    pub component_id: String,
    pub resource: String,
    pub interval: SubscriptionInterval,
    pub protocol: String,
    pub status: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// List response for `GET .../cyclic-subscriptions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CyclicSubscriptionsResponse {
    pub items: Vec<CyclicSubscription>,
}

// =============================================================================
// Admin/Definition Types
// =============================================================================

/// DID definition info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefinitionInfo {
    /// SOVD-compliant semantic identifier
    pub id: String,
    /// DID in hex format
    pub did: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "type")]
    pub data_type: Option<String>,
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub offset: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
}

/// Definitions list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefinitionsResponse {
    pub count: usize,
    pub dids: Vec<DefinitionInfo>,
    #[serde(default)]
    pub meta: Option<serde_json::Value>,
}

/// Upload definitions response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadDefinitionsResponse {
    pub status: String,
    pub loaded: usize,
}

// =============================================================================
// Error Types
// =============================================================================

/// Error response from server — ISO 17978-3 §5.8.3 (`GenericError`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error_code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation_id: Option<String>,
    #[serde(default)]
    pub parameters: std::collections::BTreeMap<String, Vec<String>>,
}

// =============================================================================
// Session/Security Types
// =============================================================================

/// UDS session types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionType {
    Default,
    Extended,
    Programming,
    Engineering,
}

impl SessionType {
    /// Get the UDS session byte value
    pub fn as_uds_byte(&self) -> u8 {
        match self {
            SessionType::Default => 0x01,
            SessionType::Programming => 0x02,
            SessionType::Extended => 0x03,
            SessionType::Engineering => 0x60,
        }
    }

    /// Get the session name for the API
    pub fn as_name(&self) -> &'static str {
        match self {
            SessionType::Default => "default",
            SessionType::Programming => "programming",
            SessionType::Extended => "extended",
            SessionType::Engineering => "engineering",
        }
    }
}

impl std::fmt::Display for SessionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_name())
    }
}

impl std::str::FromStr for SessionType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "default" => Ok(SessionType::Default),
            "programming" => Ok(SessionType::Programming),
            "extended" => Ok(SessionType::Extended),
            "engineering" => Ok(SessionType::Engineering),
            _ => Err(format!("Invalid session type: {}", s)),
        }
    }
}

/// Security access level
///
/// In UDS, security access uses odd numbers for seed requests
/// and even numbers (odd + 1) for key responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityLevel(pub u8);

impl SecurityLevel {
    /// Security level 1 (seed request 0x01, key send 0x02)
    pub const LEVEL_1: SecurityLevel = SecurityLevel(0x01);
    /// Security level 2 (seed request 0x03, key send 0x04)
    pub const LEVEL_3: SecurityLevel = SecurityLevel(0x03);
    /// Programming security (seed request 0x11, key send 0x12)
    pub const PROGRAMMING: SecurityLevel = SecurityLevel(0x11);

    /// Get the seed request sub-function (odd number)
    pub fn seed_request(&self) -> u8 {
        self.0
    }

    /// Get the key send sub-function (even number = seed + 1)
    pub fn key_send(&self) -> u8 {
        self.0 + 1
    }

    /// Get the level number (1-based) for the API
    pub fn as_level_number(&self) -> u8 {
        // Level 1 = 0x01, Level 2 = 0x03, etc.
        self.0.div_ceil(2)
    }
}

// =============================================================================
// Health Check
// =============================================================================

/// Health check response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub uptime_secs: Option<u64>,
}

// =============================================================================
// Software Download (UDS 0x34/0x36/0x37)
// =============================================================================

/// Response from starting a download session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartDownloadResponse {
    /// Unique session identifier
    pub session_id: String,
    /// Maximum bytes per transfer block
    pub max_block_size: u32,
    /// Expected number of blocks
    #[serde(default)]
    pub expected_blocks: u32,
    /// URL for transferring data blocks
    #[serde(default)]
    pub transfer_url: Option<String>,
    /// URL for finalizing the download
    #[serde(default)]
    pub finalize_url: Option<String>,
}

/// Response from transferring a data block
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferDataResponse {
    /// Current block counter
    pub block_counter: u8,
    /// Total bytes transferred so far
    pub bytes_transferred: u32,
    /// Remaining bytes to transfer
    #[serde(default)]
    pub remaining_bytes: u32,
    /// Progress percentage (0-100)
    #[serde(default)]
    pub progress_percent: f64,
}

/// Response from finalizing a download session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalizeDownloadResponse {
    /// Whether the download completed successfully
    pub success: bool,
    /// Total bytes transferred
    #[serde(default)]
    pub total_bytes: u32,
    /// Number of blocks transferred
    #[serde(default)]
    pub blocks_transferred: u32,
    /// Duration in milliseconds
    #[serde(default)]
    pub duration_ms: u64,
    /// CRC32 checksum (hex string)
    #[serde(default)]
    pub crc32: Option<String>,
}

/// Response from ECU reset on the legacy tree — a vendor legacy body, not an
/// ISO 17978-3 shape. The ISO tree answers 202 with no body; a
/// `Dialect::V1` client then fills `status: "running"`,
/// `reset_type` and `href` (the `Location`) and leaves the rest empty.
///
/// Server returns 202 + `Location` header to a status sub-resource.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcuResetResponse {
    /// Execution status as reported by the backend: `completed` when the
    /// reset has taken effect, `running` when it was only triggered.
    pub status: String,
    /// Server-allocated execution id (also embedded in `href`).
    pub exec_id: String,
    /// Type of reset performed ("hard", "soft", "key_off_on", "custom").
    pub reset_type: String,
    /// Human-readable message.
    pub message: String,
    /// Power-down time in seconds (if provided by ECU).
    #[serde(default)]
    pub power_down_time: Option<u8>,
    /// HATEOAS link to the status sub-resource.
    pub href: String,
}

// =============================================================================
// Mode Types
// =============================================================================

/// Mode response (generic for session, security, link, etc.)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeResponse {
    /// Mode identifier
    pub id: String,
    /// Human-readable name
    #[serde(default)]
    pub name: Option<String>,
    /// Current value
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Seed for security access (if applicable)
    #[serde(default)]
    pub seed: Option<serde_json::Value>,
    /// Human-readable description
    #[serde(default)]
    pub description: Option<String>,
    /// Error message (if failed)
    #[serde(default)]
    pub error: Option<String>,
    /// Current baud rate (for link mode)
    #[serde(default)]
    pub current_baud_rate: Option<u32>,
    /// Link state (for link mode)
    #[serde(default)]
    pub link_state: Option<String>,
}

// =============================================================================
// Output/I/O Control Types
// =============================================================================

/// Output/actuator information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputInfo {
    /// Output identifier
    pub id: String,
    /// Display name
    #[serde(default)]
    pub name: Option<String>,
    /// Description
    #[serde(default)]
    pub description: Option<String>,
    /// Data type
    #[serde(default)]
    pub data_type: Option<String>,
    /// Supported control types
    #[serde(default)]
    pub control_types: Vec<String>,
    /// API endpoint
    #[serde(default)]
    pub href: Option<String>,
    /// Current raw value (hex string, e.g. "00")
    #[serde(default)]
    pub current_value: Option<String>,
    /// Default raw value (hex string, e.g. "00")
    #[serde(default)]
    pub default_value: Option<String>,
    /// Current value label (e.g. "off") or number
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Default value label (e.g. "off") or number
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    /// Allowed value labels (e.g. ["off", "slow", "fast"])
    #[serde(default)]
    pub allowed: Option<Vec<serde_json::Value>>,
    /// Whether the output is currently controlled by a tester
    #[serde(default)]
    pub controlled_by_tester: Option<bool>,
    /// Whether the output is currently frozen
    #[serde(default)]
    pub frozen: Option<bool>,
    /// Whether the output requires security unlock
    #[serde(default)]
    pub requires_security: Option<bool>,
    /// Required security level (0 = none)
    #[serde(default)]
    pub security_level: Option<u8>,
}

/// Outputs list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputsResponse {
    pub items: Vec<OutputInfo>,
}

/// Output control response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputControlResponse {
    /// Output identifier
    pub output_id: String,
    /// Action that was performed
    pub action: String,
    /// Whether the action succeeded
    pub success: bool,
    /// Whether the output is controlled by tester
    pub controlled_by_tester: bool,
    /// Whether the output is frozen
    pub frozen: bool,
    /// New value (if applicable, hex string)
    #[serde(default)]
    pub new_value: Option<String>,
    /// Typed new value (decoded from raw bytes using type metadata)
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Error message (if failed)
    #[serde(default)]
    pub error: Option<String>,
}

// =============================================================================
// Dynamic Data Identifier Types
// =============================================================================

/// Source DID for dynamic data definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataDefinitionSource {
    /// Source DID in hex format
    pub did: String,
    /// Byte position in source DID (1-based, serializes as "position" for server)
    #[serde(default, rename = "position", alias = "start_byte")]
    pub start_byte: Option<usize>,
    /// Number of bytes to extract
    #[serde(default)]
    pub size: Option<usize>,
}

/// Data definition response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataDefinitionResponse {
    /// DDID in hex format
    pub ddid: String,
    /// Status message (or status field for backwards compat)
    #[serde(alias = "message", default)]
    pub status: String,
    /// HATEOAS link
    #[serde(default)]
    pub href: Option<String>,
    /// Source DIDs included (legacy)
    #[serde(default)]
    pub source_dids: Vec<String>,
    /// Error message (if failed)
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod cursor_wire_tests {
    use super::*;

    /// The server emits the cursor fields as `x-log-*` (vendor-extension names,
    /// §6.2.7). A rename typo here would silently break paging — pin the wire
    /// contract: a server body with those exact keys must populate the struct.
    #[test]
    fn logs_response_deserializes_x_log_cursors() {
        let body = r#"{
            "items": [],
            "total_count": 0,
            "x-log-next-cursor": "NEXT",
            "x-log-oldest-cursor": "OLD",
            "x-log-tip-cursor": "TIP"
        }"#;
        let r: LogsResponse = serde_json::from_str(body).expect("parse");
        assert_eq!(r.next_cursor.as_deref(), Some("NEXT"));
        assert_eq!(r.oldest_cursor.as_deref(), Some("OLD"));
        assert_eq!(r.tip_cursor.as_deref(), Some("TIP"));
        // Absent cursors → None (a non-paging server omits them).
        let none: LogsResponse = serde_json::from_str(r#"{"items":[],"total_count":0}"#).unwrap();
        assert!(none.next_cursor.is_none() && none.tip_cursor.is_none());
    }

    /// `after` is the cursor a client feeds back; the field must be set-able and
    /// serialize (the client sends it as the `x-log-after` query param, built in
    /// client.rs). LogFilter is Serialize-only, so just assert serialization.
    #[test]
    fn log_filter_after_serializes() {
        let f = LogFilter {
            after: Some("CURSOR".into()),
            ..Default::default()
        };
        let j = serde_json::to_string(&f).unwrap();
        assert!(j.contains("CURSOR"), "after must serialize: {j}");
        // An unset filter omits after (skip_serializing_if).
        let empty = serde_json::to_string(&LogFilter::default()).unwrap();
        assert!(!empty.contains("after"), "unset after omitted: {empty}");
    }

    /// Bulk-data item metadata deserializes from the server's item shape
    /// (id/size/created/mime/source/href).
    #[test]
    fn bulk_item_deserializes() {
        let body = r#"{"id":"abc","size":42,"created":"2026-07-24T10:00:00Z","mime":"text/plain","source":"svc","href":"/x/abc"}"#;
        let it: BulkItemRef = serde_json::from_str(body).unwrap();
        assert_eq!(it.id, "abc");
        assert_eq!(it.size, 42);
        assert_eq!(it.source.as_deref(), Some("svc"));
    }
}

#[cfg(test)]
mod x_update_capability_tests {
    use super::*;

    /// A `/v1` component's `capabilities.x-update`, as the server serves it.
    #[test]
    fn v1_capability_parses() {
        let body = r#"{"software_update":true,
            "x-update":{"verdict":true,"verdict_scope":"node","transfer":["pull","push"]}}"#;
        let caps: ComponentCapabilities = serde_json::from_str(body).unwrap();
        let x = caps.x_update.unwrap();
        assert_eq!(x.verdict, Some(true));
        assert_eq!(x.verdict_scope, Some(VerdictScope::Node));
        assert_eq!(x.transfer, ["pull", "push"]);
    }

    /// A legacy capability (`verdict` only) and one without `x-update` parse as before
    /// and re-serialize without the members they lack.
    #[test]
    fn legacy_capability_parses_and_round_trips() {
        let caps: ComponentCapabilities =
            serde_json::from_str(r#"{"x-update":{"verdict":false}}"#).unwrap();
        let x = caps.x_update.clone().unwrap();
        assert_eq!((x.verdict, x.verdict_scope), (Some(false), None));
        assert!(x.transfer.is_empty());
        let json = serde_json::to_value(&caps).unwrap();
        assert_eq!(json["x-update"], serde_json::json!({"verdict": false}));

        let none: ComponentCapabilities = serde_json::from_str(r#"{"read_data":true}"#).unwrap();
        assert!(none.x_update.is_none());
        assert!(serde_json::to_value(&none)
            .unwrap()
            .get("x-update")
            .is_none());
    }

    /// A scope this client does not know keeps the answer parseable.
    #[test]
    fn unknown_verdict_scope_is_kept() {
        let x: XUpdateCapability =
            serde_json::from_str(r#"{"verdict":true,"verdict_scope":"fleet"}"#).unwrap();
        let scope = x.verdict_scope.unwrap();
        assert_eq!(scope, VerdictScope::Other("fleet".into()));
        assert_eq!(scope.to_string(), "fleet");
        assert_eq!(VerdictScope::Node.to_string(), "node");
        assert_eq!(
            serde_json::to_value(VerdictScope::Update).unwrap(),
            serde_json::json!("update")
        );
    }
}
