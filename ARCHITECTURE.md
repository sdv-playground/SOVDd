# SOVDd Architecture

**Status:** verified against the source tree on 2026-06-10.
**Scope of this document:** SOVDd as a freestanding project. It describes what this repository
provides and the extension points it exposes; it deliberately does **not** describe any particular
deployment or consumer of SOVDd. Integration-level architecture lives with the integrating system.
**Keeping this current:** when you add/retire a route, a `DiagnosticBackend` method, a crate, or a
`FlashState`, update the matching section here. Sections cite `crate/path` (and function names,
which are stabler than line numbers) so drift is easy to spot.
For build/run/test commands see `README.md`; for contributor conventions see `CLAUDE.md`.

---

## 1. Overview & scope

SOVDd is a Rust implementation of an **ASAM / ISO 17978-3 SOVD** (Service-Oriented Vehicle
Diagnostics) server. It exposes a REST API under `/vehicle/v1/` and translates SOVD requests into
**UDS** (ISO 14229) commands over CAN/ISO-TP or DoIP — or federates them across child SOVD servers.

**What SOVDd is:**
- A **spec-first** SOVD/UDS gateway daemon (axum + tokio).
- **Backend-agnostic**: one REST layer over a single trait (`DiagnosticBackend`) with several
  implementations (real UDS, gateway federation, HTTP proxy, reference app-entity). Any external
  system can provide additional backends by implementing the trait.
- **Composable**: gateways nest arbitrarily; an app-entity can curate/own a downstream ECU; a proxy
  backend lets one SOVDd front another.
- **Authenticated when configured**: optional JWT-bearer auth (OIDC/JWKS or a pinned offline
  workshop CA) with per-component scopes, plus in-process TLS termination (rustls). See §13.

**What SOVDd is *not* (by design):**
- **No campaign/fleet orchestration, no SUIT/HSM awareness.** SOVDd is meant to be replaceable and
  *gateway-frontable*; vendor- and hardware-specific concerns sit above/below it, not inside it.
- **No UDS security secrets.** Session and SecurityAccess for downstream ECUs are the caller's
  responsibility (§13) — SOVDd authenticates *clients*, it does not unlock *ECUs*.

### One disclosed deviation from spec-purity (conformance item C-026)

SOVDd aims for zero vendor routes, but **today it is not vendor-free**: the `/updates` collection
carries three vendor orchestration verbs — `x-ota-commit`, `x-ota-rollback`, and the
component-root `x-ota-force-rollback` (`crates/sovd-api/src/lib.rs`, end of the `/updates` block) —
used to drive trial-mode commit/rollback for banked components. They are **explicitly disclosed** at
`GET /.well-known/sovd-extensions` (`crates/sovd-api/src/handlers/meta.rs`) so conformance scanners
enumerate them rather than flag them as unknown surface. Whether these verbs stay in SOVDd (with an
amended policy) or move down into a backend-side vendor surface is the open decision tracked as
**C-026**. This document describes *reality*: spec-first **with one disclosed vendor surface**.

---

## 2. Spec posture

- **Base path / version:** `/vehicle/v1`; `version-info` is served at the version-*independent* path
  `/version-info` (C-005) and reports `x-sovd-version: "1.1"` (`handlers/meta.rs`).
- **Capability description (§7.5):** `GET /vehicle/v1/docs` returns a curated OpenAPI 3.1.0 document
  built from a hand-maintained `PATHS` table in `handlers/meta.rs` (axum 0.8 doesn't expose its route
  table, so this is maintained alongside the router — keep them in sync). Per-path scoped `{path}/docs`
  is served via the `not_found_fallback`.
- **Status codes:** the spec subset (200/201/202/204/400/401/404/405/406/409/415/500/501/503/504)
  plus the RFC 9110-justified NRC mappings 403 (security-denied NRCs) and 502 (ECU-failure NRCs) —
  never 429/412 (`crates/sovd-core/src/error.rs::nrc_to_status` is the single source; see §11).
- **Section references in code:** the router and handlers are annotated with ISO `§` and `C-NNN`
  conformance IDs — these are the authoritative in-code pointers to which spec clause a route serves.
- **No conformance rubric is checked into this repo**; the machine-readable C-001…C-142 checklist and
  ISO prose live outside it.

---

## 3. Workspace layout

A 12-crate Cargo workspace (`Cargo.toml`): 7 libraries, 4 binaries, 1 test crate.

| Crate | Kind | Responsibility |
|---|---|---|
| **sovd-core** | lib | Foundation: the `DiagnosticBackend` trait + all shared models & error types. Everything depends on it. |
| **sovd-conv** | lib | DID encode/decode engine; `DidStore` (DashMap) driven by YAML/TOML definitions. |
| **sovd-uds** | lib | The real backend: `UdsBackend` over UDS/CAN/ISO-TP/DoIP/Mock. |
| **sovd-gateway** | lib | `GatewayBackend` — federates N child backends; itself a `DiagnosticBackend`. |
| **sovd-proxy** | lib | `SovdProxyBackend` — a `DiagnosticBackend` that forwards over HTTP to a remote SOVD server. |
| **sovd-client** | lib | Typed HTTP client (`SovdClient`, `FlashClient`, SSE `Subscription`, `testing::TestServer`). |
| **sovd-api** | lib | Backend-agnostic axum REST layer: router, `AppState`, handlers, auth middleware, error mapping. |
| **sovdd** | **bin** | The server daemon: parse TOML config → build backends → serve axum (plain or TLS). |
| **sovd-cli** | **bin** | clap CLI diagnostic tool (talks to a server via sovd-client). |
| **example-ecu** | **bin** | UDS ECU simulator on vcan (A/B-bank flash sim). |
| **example-app** | **bin** | Reference SOVD **app-entity**: synthetic params + a `ManagedEcuBackend` that owns/OTAs an upstream ECU. |
| **sovd-tests** | test | E2E integration tests (real `example-ecu` on vcan). |

### Crate dependency graph

```mermaid
graph TD
    core[sovd-core]
    conv[sovd-conv] --> core
    uds[sovd-uds] --> core
    gw[sovd-gateway] --> core
    client[sovd-client] --> core
    client -. "feature: conversion" .-> conv
    proxy[sovd-proxy] --> core
    proxy --> client
    api[sovd-api] --> core
    api --> conv
    api --> uds
    api --> client
    sovdd[sovdd bin] --> api
    sovdd --> uds
    sovdd --> gw
    sovdd --> conv
    sovdd --> proxy
    cli[sovd-cli bin] --> client
    eecu[example-ecu bin] --> uds
    eapp[example-app bin] --> api
    eapp --> proxy
    eapp --> client
    eapp --> uds
```

Notable edges: `sovd-api` depends on both `sovd-uds` **and** `sovd-client`; `example-app` does **not**
link `example-ecu` — it proxies an upstream SOVD server over HTTP (in the e2e stack that server is a
`sovdd` fronting `example-ecu` as a separate process).

---

## 4. The `DiagnosticBackend` trait — the central abstraction

Defined in `crates/sovd-core/src/backend.rs` (`#[async_trait] trait DiagnosticBackend: Send + Sync`).
~45 async methods grouped by domain. **Almost every method has a default body returning
`BackendError::NotSupported`**, so a backend implements only what it can do; the API layer treats
"not supported" as a clean 501/empty rather than a special case.

Method groups (see `backend.rs` for the full list):

| Group | Methods (representative) |
|---|---|
| Entity | `entity_info`, `capabilities` |
| Data | `list_parameters`, `read_data`, `list_v1_parameters`, `read_v1_data`, `write_data`, `read_raw_did`, `write_raw_did`, `define_data_identifier`, `clear_data_identifier`, `subscribe_data` (→ `broadcast::Receiver<DataPoint>`), `ecu_reset` |
| Faults | `get_faults`, `get_fault_detail`, `clear_faults` |
| Logs | `get_logs`, `get_log`, `get_log_content`, `delete_log`, `stream_logs` |
| Configurations | `list_configurations`, `read_configuration`, `write_configuration`, `read_bulk_configuration`, `write_bulk_configuration`, `reset_configuration`, `reset_all_configurations` (§7.12 — a configuration is always read/written as a whole) |
| Operations | `list_operations`, `start_operation`, `get_operation_status`, `stop_operation` |
| I/O control | `list_outputs`, `get_output`, `control_output` |
| Sub-entities | `list_sub_entities`, `get_sub_entity` (→ `Arc<dyn DiagnosticBackend>`) |
| Software / packages | `get_software_info`, `receive_package`, `receive_package_stream` (chunked), `list_packages`, `get_package`, `verify_package`, `verify_part`, `delete_package` |
| Async flash | `start_flash`, `update_shape`, `get_flash_status`, `list_flash_transfers`, `abort_flash`, `finalize_flash`, `validate`, `invalidate`, `activate`, `commit_flash`, `rollback_flash`, `get_activation_state`, `describe_update_package` |
| Modes | `get/set_session_mode`, `get/set_security_mode`, `get/set_communication_control`, `get/set_dtc_setting`, `get/set_link_mode` (trait method kept; the `modes/link` route was dropped per C-025/C-130) |

### Trait and implementations (composition)

```mermaid
classDiagram
    class DiagnosticBackend {
        <<trait, ~45 async methods>>
        +entity_info() EntityInfo
        +capabilities() Capabilities
        +read_data(param) DataValue
        +get_faults(filter) FaultsResult
        +start_operation(op, opts)
        +start_flash() / commit_flash() / rollback_flash()
        +get_sub_entity(id) Arc~dyn DiagnosticBackend~
        +default_impls() NotSupported
    }
    class UdsBackend {
        real UDS over CAN/ISO-TP/DoIP
        SessionManager (0x3E keepalive)
        StreamManager (0x2A emulation)
    }
    class GatewayBackend {
        federates N children
        routes child_id/local_id
        children = sub-entities
    }
    class SovdProxyBackend {
        forwards over HTTP
        via embedded SovdClient
        caches upstream identity
    }
    class ManagedEcuBackend {
        reference app-entity
        two-level sessions
        internal seed-key secret
    }
    DiagnosticBackend <|.. UdsBackend
    DiagnosticBackend <|.. GatewayBackend
    DiagnosticBackend <|.. SovdProxyBackend
    DiagnosticBackend <|.. ManagedEcuBackend
    GatewayBackend o-- "N" DiagnosticBackend : children
    SovdProxyBackend --> SovdClient : HTTP
    ManagedEcuBackend --> SovdProxyBackend : inner ECU
```

> The trait is an open integration seam: external systems implement it to expose their own
> components (e.g. an HPC node or container runtime) — the in-repo implementations are the three
> named above.

---

## 5. Backends (implementations of the trait)

### 5.1 `UdsBackend` (`sovd-uds`) — the real diagnostic backend

Talks UDS to ECUs over CAN/ISO-TP or DoIP. This is where UDS pass-through happens (`read_raw_did` →
0x22, `write_raw_did` → 0x2E, `control_output` → 0x2F, `start_operation` → 0x31, flash → 0x34/0x36/
0x37, modes → 0x10/0x27/0x28/0x85).

```mermaid
graph TD
    subgraph UdsBackend
        EC[EcuConfig<br/>params] --- SM[SessionManager<br/>tester-present, security state]
        SM --- SUB[SubscriptionManager<br/>periodic data]
        SM --> SVC[UdsService<br/>protocol / SIDs]
        SVC --> TA[TransportAdapter]
    end
    TA --> CAN[socketcan<br/>ISO-TP + scanner]
    TA --> DOIP[doip<br/>TCP, ISO 13400]
    TA --> MOCK[mock]
```

- **Transports** (`transport/`): `socketcan/` (ISO-TP framing + a `scanner.rs` for CAN auto-discovery),
  `doip/` (TCP, ISO 13400, incl. `discovery.rs`), `mock.rs`. **All feature-gated:** `default = ["socketcan"]`,
  **DoIP is opt-in**, and **mock is opt-in** (`mock-transport` — enabled by `sovdd` for the demo config
  and by sovd-uds's own tests via a self dev-dependency; without it, `type = "mock"` fails to
  deserialize and `TransportConfig` has no `Mock` variant). Socketcan crates are `cfg(target_os = "linux")`.
- **Sessions** (`session.rs`): auto-sends TesterPresent (0x3E) every ~2 s in non-default sessions;
  `notify_ecu_reset()` records that an ECU reverts to default session + re-locks security after 0x11.
- **Subscriptions** (`subscription.rs`): `StreamManager` polls DIDs periodically to emulate UDS 0x2A.

### 5.2 `GatewayBackend` (`sovd-gateway`) — federation

Wraps N child backends keyed by each child's `entity_info().id`, and is itself a `DiagnosticBackend`.

- **Routing:** child resources are addressed `child_id/local_id`; helpers in
  `crates/sovd-core/src/routing.rs` split/join prefixes. List methods fan out to all children and
  re-prefix ids + rewrite `href`s back to the gateway path.
- **Capabilities:** the gateway advertises **gateway-class** capabilities (notably `sub_entities`);
  a client reads each child's real capabilities from that child's own `GET /components/{gw}/{child}`
  detail — not a naive union.
- **Addressing nuance (C-021):** the *flat* gateway data path was retired. Child-ECU data is addressed
  **only** via the sub-entity path `/apps/{child}/data/{param}` (see §7), giving one canonical
  data-addressing route. Gateways nest arbitrarily (tested to 4 tiers).

### 5.3 `SovdProxyBackend` (`sovd-proxy`) — HTTP pass-through

A `DiagnosticBackend` that forwards every call over HTTP to a *remote* SOVD server via an embedded
`SovdClient`. Caches the remote's `EntityInfo`/`Capabilities` at construction ("upstream is
authoritative") and supports a `sub_entity_prefix` so it can target a child behind a remote gateway.
This is what lets one SOVDd front another (multi-tier supplier topologies).

### 5.4 `ExampleAppBackend` / `ManagedEcuBackend` (`example-app`) — reference app-entity

The reference SOVD **app-entity** (ISO §6.5): it exposes synthetic params and owns a
`ManagedEcuBackend` that proxies/OTAs an upstream ECU. Demonstrates the supplier pattern:
- **Two-level sessions:** an outer app session gates flash; the inner ECU session is driven via
  `SovdProxyBackend` to the upstream server.
- **Internal security:** the app holds the supplier's seed-key secret and authenticates the inner ECU
  itself — external clients never see it (`set_security_mode` → `NotSupported`).
- **Parameter whitelist:** only configured params are exposed, letting a tier-1 curate what the OEM sees.

---

## 6. HTTP API layer (`sovd-api`)

### 6.1 Router assembly & middleware

`create_router(state: AppState) -> Router` in `crates/sovd-api/src/lib.rs` builds one flat router with
`.route(...)` per path, then:
- `.fallback(meta::not_found_fallback)` + `.method_not_allowed_fallback(meta::method_not_allowed_fallback)`
  so **404/405 bodies are spec `GenericError`**, not axum plain text. (The 404 fallback also serves the
  per-path `{path}/docs` capability scoping, since axum can't express a non-final wildcard.)
- Middleware (outermost first: cors → trace → **auth** → body-limit): `DefaultBodyLimit::disable()`
  (for ASAM SOVD chunked uploads), the **`auth::require_auth` JWT-bearer middleware** (§13 — a no-op
  when `[server.auth]` is absent/disabled), `TraceLayer::new_for_http()`, and a **fully permissive
  `CorsLayer`** (`Any` origin/method/header).
- `.with_state(state)`.

**The legacy tree is a build feature.** The entity API is mounted under every `Tree::ALL` base:
`/v1` always, and the frozen legacy `/vehicle/v1` only with the `sovd-api` Cargo feature
`legacy-tree`, which is on by default. A host that must not serve the legacy tree depends on
`sovd-api` with `default-features = false`; that build has no `Tree::Legacy` (a host naming it does
not compile), mounts nothing under `/vehicle/v1` (such a request gets the ordinary 404 of an unknown
path), and lists only `/v1` in `/version-info` and `/.well-known/sovd-extensions`. Every `/v1`
response is the same in both builds for inputs given tree-relative or under `/v1`.

**Contributed paths are best tree-relative.** What an embedder or backend hands SOVDd as a path is
rendered on the tree a request came in on. The tree-relative forms (what follows the base) are
rendered under every served tree: capability rows in `CapabilityExtensions::tree_paths`
(`with_tree_paths(..)`, or `from_tree_openapi(..)` for a document whose `paths` keys are relative),
and update descriptor references (`UpdatePackageDescriptor::{added,removed,updated,affected}_components`)
starting with `/components/`; SOVDd's default descriptor uses that form. A path under `/v1` is
rebased likewise. The legacy input spelling `/vehicle/v1/...` is deprecated: it is read (and
rebased) only with `legacy-tree`; without the feature it is under no base, so a capability row
spelled so is listed verbatim in the docs and not at all in the node-level collections, and a
descriptor reference spelled so is served verbatim. A host built without `legacy-tree` contributes
tree-relative (or `/v1`) paths. Cargo unifies features across a build: one dependent that keeps
`sovd-api`'s default features turns the legacy tree back on for the whole binary. A host that must
not serve it should keep a test that `/vehicle/v1/...` is an unknown path (as
`crates/sovd-api/tests/no_legacy_tree.rs` does for the crate itself).

### 6.2 Route groups (in router order)

health · meta (`/version-info`, `/vehicle/v1/docs`, `/.well-known/sovd-extensions`) · components · data
(+ `?raw=true` for raw DID, + `?categories=` filter) · faults (+ `?active_only=true`, `delete_fault`) ·
data-lists (define-data operation + read/clear) · logs (+ `entries`, `config`, cursor paging — §6.3.1) ·
bulk-data (real §7.20 collection: categories/list/download 200·307·202 — §6.3.1) · configurations
(real §7.12 collection: list/read/write/reset-one/reset-all — no POST, the spec has no create verb) ·
**spec-presence stub collections** (locks, triggers, communication-logs, scripts, data-groups —
present for spec coverage, backend wiring TODO, honest 501s) · data-categories (real, DID-derived) ·
modes/comm-ctrl + modes/dtcsetting (UDS 0x28/0x85, Table-343 names) · clear-data · operations (+ async
`executions`, covering UDS 0x31 **and** 0x2F per C-133) · apps (sub-entity tree, §7) ·
cyclic-subscriptions (SSE content-negotiated on the subscription resource, §9) · status
(`GET /{id}/status` EntityStatus per §7.19.2 + `PUT status/restart` ECU reset) · modes
(session/security = UDS 0x10/0x27) · updates (+ bulk-data, prepare/execute/automated/status, and the
disclosed vendor verbs — §1) · `/admin/definitions` (runtime DID CRUD — note: **outside** `/vehicle/v1`,
gated by an admin scope).

**Retired routes** (do not re-add; see git history): `/flash/*`, `/files/*`, `/outputs/*`, `/dtcs`,
`/data-definitions/{ddid}`, the flat gateway data path, the legacy `/executions{action}` vendor wire,
the inline `/streams` reader + cyclic `streams/{id}` delivery URL (C-025), `POST /discovery` (C-025),
and `modes/link` (LinkControl 0x87 has no standardized mode name, C-130).

### 6.3 Handler organization

One module per domain in `crates/sovd-api/src/handlers/`: `components`, `data`, `data_lists`,
`clear_data`, `faults`, `logs` + `logs_ext`, `bulk_data`, `configurations`, `operations`, `modes`, `reset`,
`subscriptions`, `sub_entity` (the entire `/apps/{app_id}/...` tree), `updates` (the full `/updates`
wire + the vendor verbs), `stubs` (the spec-presence stub collections), `definitions` (`/admin`),
`apps`, `software`, and `meta` (version-info, docs, `.well-known`, the 404/405 fallbacks).

### 6.3.1 Log retrieval — two paths (§7.21 + §7.20)

There are **two** ways to read a component's logs, by design:

1. **Bulk-data download (§7.20, C-121 — the NORMATIVE "get all").** The spec says
   logs are retrieved via bulk-data: `GET /{id}/logs/entries` links to log files
   exposed as a `logs` bulk-data category. `GET /{id}/bulk-data` lists categories;
   `/bulk-data/logs` lists items (one per log file, `created-before/after`
   filterable); `/bulk-data/logs/{item}` downloads the whole file
   (`BulkDataDownload` → 200 inline / 307 redirect / 202 async, gated on
   `capabilities.bulk_data`). This is how you pull an ENTIRE log.
2. **Inline `GET /{id}/logs` with an opaque cursor (vendor extension, the quick
   interactive view).** The SOVD log spec has NO cursor, so the paging surface is
   a vendor extension under the §6.2.7 `x-<ext>-` rule: request `x-log-after=`,
   response carries `x-log-next-cursor` (feed back to page oldest→newest, `null`
   at head), `x-log-oldest-cursor` (gap detection), and `x-log-tip-cursor`
   ("now" — poll `after=<tip>` to FOLLOW only new entries). `since`/`until` accept
   RFC 3339 **or** the position sentinels `BEGIN` / `END` / `END-<N>{s,m,h,d}`
   (resolved server-side; e.g. `since=END-10m` = the last 10 min of this boot).

WHY a cursor and not a timestamp for resume: the device clock is non-monotonic
across reboots (1970 → safe-time floor → reboot → 1970), so an absolute time is an
unreliable resume key; the cursor encodes the backend's monotonic ordering key
(journald `__CURSOR` on Linux guests, a `(boot,gen,offset)` on host files) and is
reboot-safe. `LogFilter.after` / `LogPage {items, next_cursor, oldest_cursor,
tip_cursor}` are the sovd-core carriers; the backend does the real paging
(`get_logs_paged`), the API/CLI just loop until `next_cursor` is `None`. The CLI
exposes both: `logs list --all` (cursor loop), `logs list --follow` (poll the
tip), `bulk-data get-all` (whole-file download).

### 6.4 Request lifecycle (worked example: `GET .../data/{param}`)

```mermaid
sequenceDiagram
    participant C as Client
    participant MW as Middleware<br/>(cors→trace→auth)
    participant H as data::read_parameter
    participant S as AppState
    participant B as dyn DiagnosticBackend
    participant D as DidStore

    C->>MW: GET /vehicle/v1/components/{id}/data/{param}
    MW->>MW: require_auth: validate JWT,<br/>check component:{id} scope
    MW->>H: authorized request (+ClientContext)
    H->>S: get_backend(component_id)
    S-->>H: Arc<dyn DiagnosticBackend> (or 404)
    H->>D: resolve_did(param_id)
    alt resolvable DID
        H->>B: read_raw_did(did)
        B-->>H: raw bytes
        H->>D: decode(did, raw) → physical value
    else proxy/app-style parameter
        H->>B: read_data(param_id)
        B-->>H: DataValue
    end
    H-->>C: ReadValue {id, data} (/v1) · DidResponse {id, value, unit, raw, …} (/vehicle/v1) · §11 error
```

1. **Bind** (`crates/sovdd/src/main.rs`): `TcpListener::bind` + `axum::serve`, or rustls TLS when
   `[server.tls]` is configured (§13).
2. **Route** → `data::read_parameter`.
3. **Resolve component:** `state.get_backend(&component_id)?` (`crates/sovd-api/src/state.rs`) → an
   `&Arc<dyn DiagnosticBackend>` or `ApiError::NotFound` (404). This is the *single* resolution point.
4. **Resolve param:** `did_store.resolve_did(param_id)` (hex DID strings like `F190` resolve the same as
   semantic names); fall back to `backend.read_data` for proxy/app backends, else `backend.read_raw_did`.
5. **Decode:** `did_store.decode(did, raw)` → physical value; non-ECU entities can synthesize from
   `entity_info()`.
6. **Respond** (`data::data_read_body`), per tree, or an error funneled through §11:
   - `/v1`: an ISO 17978-3 `ReadValue` (Table 85): `id` and `data`, the value read. The raw bytes
     are read with `?raw=true`: `data` is then their hex string.
   - `/vehicle/v1` (frozen): a `DidResponse`: `id`, `did`, `value`, `unit` (when known), `raw`,
     `length`, `converted`, `timestamp` (RFC 3339 read time). `did`, `raw`, `length`, `converted`
     and `timestamp` are members of the legacy tree only.

   Known gaps on `/v1`: `include-schema` is not supported on the data read (Tables 83/85), so a
   `/v1` read carries no unit; a failed conversion answers the raw hex string as `data`, without
   `errors` (Table 85 C1).

### 6.5 Vendor data parameters (`x-<ext>-…`)

Backends may expose vendor-specific parameters over the generic `/data` wire: `list_parameters`
advertises them with custom `x-<ext>-` ids (ISO 17978-3 §5.4.5) and `read_data` serves them. SOVDd
routes these with **zero** special-casing — no vendor name is baked into the server, so it stays
spec-pure (cf. §2). The value may be a structured object, not just a scalar.

Typical uses (implemented by backends, not by this repo): a signed installed-software inventory the
client can independently verify, or a component's update-shape descriptor (banked vs write-through,
rollback support) readable before any flash. Each parameter additionally carries a spec
`category` (Table 70: identData/currentData/storedData/sysInfo), letting clients filter
`GET /data?categories=identData` for "what is installed".

A backend serves items on the `/v1` tree only through a surface of their own: `list_v1_parameters`
lists them, `read_v1_data(id)` reads one (`None` for an id that is not one of them; both default to
none). On `/v1` the component's and a sub-entity's `/data` listing (and the component's
`data-categories`) add them to the items listed otherwise, an id already listed keeping its entry;
a read of an id the DID store does not resolve asks `read_v1_data` first: its value is the
`ReadValue`, its error the answer (§11), and `None` goes on to `read_data` as before. The frozen
`/vehicle/v1` never calls either method, so it answers exactly as the backend without those items.

---

## 7. Multi-component, gateways & sub-entities

- A component maps to a backend through `AppState.backends: HashMap<component_id, Arc<dyn DiagnosticBackend>>`.
- Children behind a gateway/app are addressed through the **sub-entity tree**: `sub_entity::resolve`
  walks each `/`-separated segment via `get_sub_entity()`, so `/apps/{a}/apps/{b}/...` supports
  **arbitrarily nested** gateways and proxy chains.

```mermaid
graph LR
    C[Client] --> G["SOVDd (gateway)"]
    G --> E1["UdsBackend: ecu1<br/>/components/gw/apps/ecu1"]
    G --> P["SovdProxyBackend<br/>/components/gw/apps/sup"]
    P -->|HTTP| S2["remote SOVDd (supplier)"]
    S2 --> A["app-entity"]
    A --> E2["managed ECU"]
```

- The canonical multi-tier exercise is `crates/sovd-tests/tests/multilayer_e2e_test.rs`: client →
  Vehicle-Gateway SOVDd (no CAN) → {proxy → SOVDd; proxy → example-app → proxy → SOVDd} →
  `example-ecu` on vcan. `gateway_e2e_test.rs` covers the single-gateway-over-real-vcan case.

### 7.1 Node topology (`sovd-api::topology`)

By default every backend is a top-level component, on both trees. A server configured with a node
(`AppState::with_node(NodeTopology::new(id, name))`, `[server.node]` in `sovdd`) has two styles: the
frozen legacy tree `/vehicle/v1` stays flat (old clients), and `/v1` is hierarchical only — one
vehicle node, its backends the node's subcomponents, one path per resource (ISO 17978-3 §5.4.1).
Opt-in: a server without a node serves `/v1` flat, as before.

| Path (`/v1`, node configured) | Serves |
|---|---|
| `/v1/components` | the node alone (type `node`), shown to a client that may access the node or any subcomponent |
| `/v1/components/{node}` | the node's document: `id`, `name`, `type`, `x-identification` (when set), links to `status`, `updates` (when a backend supports update, as on the root document), `operations`, `data` and `subcomponents` |
| `/v1/components/{node}/subcomponents` | the backends with node-form hrefs, scope-filtered |
| `/v1/components/{node}/subcomponents/{id}/...` | backend `id`'s entity API: everything a node-less `/v1/components/{id}/...` serves, embedder routes included |
| `/v1/components/{node}/status[/...]`, `.../updates[/...]`, `.../operations[/...]`, `.../data[/...]` | the node-level resources: whatever serves the root form (`/v1/updates/...`, an embedder's `/v1/status`, `/v1/status/restart` or `/v1/status/x-boot-id`, node verdict operations, node-level data items such as `/v1/data/x-update-state` from an embedder route or SOVDd's node-level data provider (below), ...), query kept |
| `GET /v1/components/{node}/data`, `GET .../operations` | the node-level collections: an embedder's `GET /v1/data` / `GET /v1/operations` route when it has one, else SOVDd's listing of the items the embedder contributes to the capability description and, for `data`, of its node-level data provider (below); `{"items": []}` when there are none |
| any other `/v1/components/{node}/...` | 404 (`GenericError`) |
| `/v1/components/{id}/...` of any other id (the flat form) | 404 `incomplete-request`, naming the node form: `No resource at /v1/components/vm1/data: on /v1 this server is node 'hpc', whose path for it is /v1/components/hpc/subcomponents/vm1/data` |
| root forms `/v1/status[/...]`, `/v1/updates[/...]`, `/v1/operations[/...]`, `/v1/data[/...]` | 404 alike, naming the node form |
| `/v1`, `/v1/`, `/v1/components`, `/v1/docs` | served: what a client reads before it knows the node (the root document's `updates` link is the node's) |

The server-root resources (`/version-info`, `/health`, `/.well-known/sovd-extensions`, `/admin/...`)
are outside `/v1` and unaffected. The flat and root forms answer the same 404 for every id, a
backend's or not, before authentication: they tell nothing of the members.

The node does not alias any backend's resources: it carries node-level resources only. The node id
must be a path segment no backend has as its id (`with_node` refuses it otherwise).
`NodeTopology::with_identification(..)` (`[server.node] identification` in `sovdd`, optional) sets
the unit's own name, its mDNS/TLS identity (e.g. `hpc-host-f88a13a329a72db1`), carried on the
node's document as `x-identification` and absent when not set. It is distinct from the node id, the
logical component id (`hpc`). An embedder that learns the identity at runtime (from its HSM) sets it
on the `NodeTopology` before building the state; there is no runtime setter. `x-` rather than
`x-sovd-`: that prefix is reserved for spec-defined names (§5.4.5). `/vehicle/v1` is
frozen: no node, and its responses are byte-identical to a server without one.

The routes stay the flat ones: `with_node_topology(router, &state)` rewrites a node-form path onto
its flat (or root-form) route before routing, so handlers, authorization (a subcomponent needs
`component:{id}`, as the component does; a node-level resource what its root form needs) and any
routes an embedder merged in serve the node form unchanged. A request that arrives in a flat or root
form is answered 404 by the same middleware before routing; the rewritten request goes on to the
router and never passes it again, so the root-form routes (SOVDd's and the embedder's) are reachable
only as the target of the node form. It must therefore wrap the embedder's **final** router, after
its own routes are merged. Every `/v1` URL a response renders is the node form: `Tree::component`
renders backends' URLs as `/v1/components/{node}/subcomponents/{id}`, `Tree::server` renders the
node-level root as `/v1/components/{node}`, and a flat or root-form `Location` (an embedder handler's
hard-coded one included) is rewritten to the node form. An embedder whose handlers render URLs in a
body renders them through those two. The node's document and subcomponents listing are scope-checked
in their handlers (visible to a client that may access the node or any subcomponent), and so are
SOVDd's node-level collections. `/v1/docs` lists the served forms only (the node's paths, its `data`
and `operations` collections, and the node form of every flat and root-form path,
embedder-contributed ones included; a member's scoped `.../docs` likewise); `/vehicle/v1/docs` is
unchanged.

The node-level collections are built from what SOVDd knows of the embedder's items: the capability
rows it contributes (`AppState::with_capability_extensions`, `CapabilityExtensions::paths` and
`tree_paths`). Every contributed `GET {base}/data/{item}` (a base SOVDd reads, §6.1, or
tree-relative `/data/{item}`; a concrete `{item}`) is an item of `.../data`, and every contributed
`{base}/operations/{op}` or `{base}/operations/{op}/executions` one of `.../operations`: `{ "id", "name", "href" }`, `name` the path's `summary` (an operation's
`{op}` `get` before its `executions` `post`) or else the id, `href` the node form
(`/v1/components/{node}/data/{item}`, `/v1/components/{node}/operations/{op}`), sorted by id. An
embedder makes an item appear by contributing its row, as it does for `/docs`; an item it serves
but does not describe is not listed. SOVDd registers no route for the collections: the rewritten
`GET /v1/data` / `GET /v1/operations` reaches the router's fallback when no embedder route serves
it, and the fallback answers the listing (on a node server, and for `data` on a server with a
node-level data provider; otherwise a node-less server's `/v1/data` stays 404). So an embedder
route for the root collection, merged in like any other, wins without a conflict.

**Node-level data provider.** An embedder serves its node-level data items either on routes of its
own (as above) or through SOVDd: it implements `sovd_core::NodeData` (`list_data`, `read_data(id)`)
and sets it with `AppState::with_node_data(..)`. SOVDd then serves, on `/v1` only and only with a
provider set:

- `GET /v1/data/{data_id}`: the item as an ISO 17978-3 `ReadValue` (Tables 82–85), built as a
  component's read is (§6.4): `{"id", "data"}`, and with `?raw=true` the item's raw bytes as hex
  when it has any. An id the provider does not serve (`BackendError::ParameterNotFound`) is 404,
  any other failure its mapped error (§11), never a value.
- `GET /v1/data`: the provider's items (`{ "id", "name", "category", "href" }`, `name` and
  `category`, ISO 17978-3 Table 81, the provider's) merged into the listing above; an id that is
  both a provider item and a contributed row is listed once, as the provider's, the source of its
  read. A contributed row's item has no `category`.

On a node server both are reached in the node form (`/v1/components/{node}/data[/{data_id}]`) through
the rewrite, the root forms answering 404 as every root form does. The read is a route, so an
embedder's literal `/v1/data/{item}` route merged beside it still wins for its own item; the listing
stays the fallback's. Their capability is that of a component's data read (`DataRead`); on a node
server both are also scope-checked as the node's collections are. SOVDd adds no paths for them to
`/v1/docs`: the embedder describes its node-level items through its capability rows, as before.
`/vehicle/v1/data...` is not affected by a provider: it answers as without one.

A contributed row is listed on both trees: a tree-relative row (`tree_paths`) is rendered under
the tree documented, a path under a base (§6.1) is rebased onto it, and any other path is copied
into both. A route the embedder serves on `/v1` only
(e.g. its `GET /v1/status`, the node status) is contributed through
`CapabilityExtensions::with_v1_paths(..)` (the `v1_paths` field) instead: those rows are listed in
`/v1/docs` (in the node form on a node server, like every other row) and never in
`/vehicle/v1/docs`, and they feed the node-level collections like the ordinary rows. Unlike gateway children (`/apps/...`, above), subcomponents are the server's own
backends, not entities behind one of them.

---

## 8. Software update / flash

The async flash lifecycle is modeled by **`FlashState`** (13 variants) in `crates/sovd-core/src/backend.rs`,
driven by the trait's flash methods and surfaced over the `/updates` wire. Backends branch on
`supports_rollback`.

**Dual-bank (`supports_rollback = true`)** — activation reboots, then the component runs its own
post-reset health check before the commit/rollback decision:

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Preparing
    Preparing --> Transferring
    Transferring --> AwaitingActivation
    AwaitingActivation --> Validated : validate() (opt-in)
    AwaitingActivation --> AwaitingReboot : finalize_flash()
    Validated --> AwaitingReboot : activate()
    AwaitingReboot --> AwaitingActivation : invalidate() (demote)
    AwaitingReboot --> Verifying : ecu_reset()
    Verifying --> Activated : post-reset health check (component-driven)
    Activated --> Committed : commit_flash()
    Activated --> RolledBack : rollback_flash()
    Committed --> [*]
    RolledBack --> [*]
```

**Single-bank (`supports_rollback = false`)** — the artifact write *is* the activation; no reboot,
no trial: `… → Activated → commit_flash() → Complete`.

- `Initial` = factory-fresh (never OTA-flashed). `validate()`/`Validated` are opt-in (re-runnable crypto
  checks for fleet campaigns); the classic `finalize_flash()` path skips them. `Failed` is the terminal
  error/abort state.
- **Abortable:** `Queued`, `Preparing`, `Transferring`, `AwaitingActivation`, `Validated`. Everything
  after `AwaitingReboot` is not abortable — revert via `rollback_flash()` once `Activated`.
- `ActivationState.reset_kind` (`None`/`Local`/`RequiresEcuReset`) lets an orchestrating client
  coalesce resets: most components self-cycle (`Local`); some images need a parent-ECU reboot
  (`RequiresEcuReset`).
- **Wire (`/updates`, handlers/updates.rs):** `POST /updates` registers (client-declared stable
  package ids, Table 257/261 catalog shape; `describe_update_package` lets a backend enrich the
  detail view; its entity references are best tree-relative, `/components/{id}`, §6.1); `PUT prepare`/`execute` spawn tracked async tasks (`202` + `Location`); `GET status`;
  `DELETE` aborts via a stored `AbortHandle`. **Orchestrated mode** (`PUT execute?x-ota-control=orchestrated`)
  pauses at `substate=awaiting-verdict` on a `watch` channel until `x-ota-commit`/`x-ota-rollback`
  (no time limit: only a verdict, or deleting the update, ends the wait). See the C-026 note in §1 for the vendor-verb status.
- **x-update aliases** ([docs/x-update.md](docs/x-update.md)) are served beside the x-ota names.
  The `x-update` status member (`state`, `reset_kind`) is derived from the update entry and the
  backend's `ActivationState`, not stored separately; `reset_kind` maps `None`/`Local`/
  `RequiresEcuReset` to `none`/`component`/`node`. `PUT …/x-update-commit`/`-rollback` reuse the x-ota
  verdict plumbing (the same `watch` channel and precondition checks as `x-ota-commit`/
  `x-ota-rollback`). The node-level verdict operations are served by the embedding machine
  manager, not by this crate; it hands each member's waiting update its verdict with
  `AppState::deliver_verdict`, which claims the same `watch` sender and returns once the execute
  task has settled the update (it awaits the sender's `closed()`: the task holds the only
  receiver until it returns); it refuses while an update of the component is still in its execute
  task before `awaiting-verdict`. A node-level data item such as `data/x-update-state` is the
  embedder's too, served on its own route or through its node-level data provider (§7.1). `GET /updates`, the detail, `status` and
  `bulk-data` also serve the updates the backend reports from `held_updates` but this server never
  registered (e.g. after a restart), read-only; bulk-data items carry `present`, matched by part name.

---

## 9. Streaming & async execution

- **Cyclic subscriptions** (`handlers/subscriptions.rs`): `SubscriptionManager` =
  `RwLock<HashMap<id, CyclicSubscription>>`. Create → `201` + `Location`. Cadence is a coarse enum
  (Fast/Normal/Slow → 20/5/2 Hz). One `resource` per subscription, validated same-entity + readable
  at create time (C-073). **Ephemeral** — lost on restart.
- **SSE delivery is content-negotiated on the subscription resource itself** (ISO §7.10.3):
  `GET .../cyclic-subscriptions/{id}` with `Accept: text/event-stream` streams events; without it,
  returns the subscription details as JSON. There is no separate `streams` resource (C-025). The
  stream resolves the subscription's resource to a DID, calls `backend.subscribe_data(...)` →
  `broadcast::Receiver<DataPoint>`, and maps it to SSE. Each event is an ISO §5.6 `EventEnvelope`
  `{timestamp, payload?, error?}`; broadcast **lag** is surfaced as an `error` envelope rather than
  silently dropped.
- **Async operations** (`handlers/operations.rs`): `POST .../operations/{op}/executions` → `202` +
  `Location`, runs in a tokio task, client polls `GET .../executions/{id}` (served from a bounded
  per-component `OperationExecutionCache`); `DELETE` → RoutineControl stop.

---

## 10. DID conversion (`sovd-conv`)

Raw ECU bytes ↔ physical values. `DidStore` (lock-free `DashMap`) is populated from four sources:
YAML/JSON files (via `sovdd -d <path>`), inline TOML `[[ecu.x.params]]`, ISO-14229 Annex-C standard DIDs
(auto-registered), and the `/admin/definitions` runtime API. Supported shapes: scalar, array, map,
histogram, bitfield, enum — with scale/offset and byte-order. Shared via `AppState.did_store`.
`DidDefinition::has_conversion()` distinguishes scaled/structured definitions (physical-value writes)
from bare byte blobs (raw passthrough) on the write path.

---

## 11. Error model

A two-stage funnel is the spine of every response:

```mermaid
flowchart LR
    NRC["UDS NRC<br/>(7F xx nn)"] --> BE
    BE["BackendError<br/>(sovd-core)"] -- From --> AE["ApiError<br/>(sovd-api)"]
    AE -- IntoResponse --> R["(StatusCode, Json&lt;GenericError&gt;)"]
    NS["nrc_to_status<br/>(single source)"] -.-> BE
    NS -.-> AE
```

`GenericError` (`crates/sovd-core/src/models/error.rs`): `{error_code, vendor_code?, message,
translation_id?, parameters: map<string, string[]>}`. UDS NRCs surface as `error_code=error-response`
with `parameters:{service, nrc, http_code}` (ISO Table 18); the HTTP status comes from the **single**
`nrc_to_status` mapping in `sovd-core` (400 for request-shape NRCs, 403 for security NRCs, 502 for
ECU-failure NRCs, 503 busy, else 409) — there is deliberately no second mapping layer. `error_code`
tokens follow ISO Table-18; the `vendor()` constructor stamps `error_code = "vendor-specific"`.
`ApiError::into_response` also splits server-error vs client-error logging.

---

## 12. Configuration & bootstrap (`sovdd`)

`main.rs` parses one positional TOML config path + repeatable `-d/--did-definitions <path>`. With **no
config** it falls back to the shipped demo config `config/sovd.toml` (mock transport, port **9080**,
resolved relative to the current directory) with a warning, and errors out if that file is missing;
the gateway/test configs use 18082-18092.

Recognized TOML sections: `[server]` (`port`); `[server.tls]` (certificate + private key → in-process
rustls termination); `[server.auth]` (§13); `[server.node]` (`id`, `name`, `identification`: on `/v1`, serve the
components as the subcomponents of one node only, §7.1); `[transport]` (`socketcan`|`mock` + isotp);
`[session]`/`[session.security]`/`[session.keepalive]`; `[service_overrides]` (OEM SID remaps);
`[ecu.<id>]` (transport, params, operations, outputs, flash, session/security, overrides);
`[proxy.<id>]` (`url`, `component_id`, `auth_token`); `[gateway]` (`enabled`, `id`, `scan`).
When `[gateway].enabled`, configured ECUs/proxies are drained into a `GatewayBackend`; `[gateway.scan]`
(Linux) auto-discovers unconfigured ECUs on the CAN bus.

---

## 13. Security model

Two distinct layers — do not conflate them:

### 13.1 Client→SOVDd authentication & authorization (implemented)

`crates/sovd-api/src/auth.rs` + `workshop_ca.rs`, enforced by the `require_auth` middleware
(`lib.rs`, attached in §6.1). ISO 17978-3 C-030/031/032.

```mermaid
flowchart TD
    REQ[Incoming request] --> OPEN{auth disabled<br/>or OPTIONS<br/>or public path?}
    OPEN -- yes --> PASS[pass through]
    OPEN -- no --> VAL[validate Bearer JWT]
    VAL -- Static --> CMP[verbatim token compare<br/>dev/CI only]
    VAL -- Oidc --> JWKS[JWKS by kid; iss/aud/exp/nbf;<br/>asymmetric algs only — no HS*]
    VAL -- WorkshopCa --> X5C[x5c chain → pinned CA<br/>ES256 only, chain-length cap]
    CMP & JWKS & X5C --> SCOPE{path scope check}
    SCOPE -- "/components/{id}/…" --> CS["requires component:{id} scope"]
    SCOPE -- "/admin/*" --> AS[requires admin scope]
    CS & AS --> CTX[ClientContext into request extensions]
    CTX --> PASS2[handler]
    VAL -- invalid --> E401[401 GenericError]
    SCOPE -- denied --> E401
```

- **`AuthMode`**: `Disabled` (default — open surface, so dev/sim and the no-config demo work
  unchanged), `Static` (shared bearer token, dev/CI), `Oidc` (JWT against one or more OIDC issuers'
  JWKS), `WorkshopCa` (offline path: `x5c`-chain JWTs validated against a **pinned** workshop CA —
  per-link signature verify, CA:TRUE, validity, `aud`/`exp`/`nbf`, ES256 pinned, bounded chain length).
- **Public resources** (per ISO §5.4.4): `/health`, `/version-info`, capability `…/docs`,
  `/.well-known/*`, and CORS preflight pass through unauthenticated.
- **Enumeration filtering** (C-031): `GET /components` is scope-filtered in the handler so clients
  cannot enumerate components they have no scope for.
- **Transport guard**: when auth is enabled and `[server.tls]` is not configured, the server **refuses
  to start** unless `allow_insecure_transport = true` is set explicitly (loopback dev/CI) — bearer
  tokens never cross plaintext silently. TLS is in-process rustls (ring provider).
- **Residual, by design**: `AuthMode::Disabled` is the no-config default (fail-open for dev). The
  CORS layer is fully permissive.
- **Time dependency**: `exp`/`nbf` and certificate-validity checks read the system clock and are
  only as strong as it is. Deployments doing offline validation should pair SOVDd with a
  monotonic clock floor at the platform level (e.g. ratcheted from signed-update timestamps
  and/or Roughtime), so expired credentials cannot be revived by winding the clock back. SOVDd
  itself takes no position on how the clock is secured.

### 13.2 Downstream UDS session/security (caller's responsibility)

SOVDd does **not** hold UDS security secrets:
- **Direct UDS access:** the external tester sets session and performs SecurityAccess (0x27) before
  privileged calls (`start_flash`, `commit_flash`, …).
- **App-entity access:** `ManagedEcuBackend` holds the supplier secret internally and manages the inner
  ECU's session/security — transparent to clients.
- **Simulations:** an external helper service can hold seed-key secrets; SOVDd itself never does.

---

## 14. Client & CLI

- **`sovd-client`** — typed async HTTP client: `SovdClient` (read/write/faults/ops/modes/status,
  optional bearer auth), `FlashClient` (routes through `/updates` internally; streaming `upload_part`),
  SSE `Subscription`, and `testing::TestServer` for in-process tests (feature `test-util`, which is
  what pulls in axum). An optional `conversion` feature pulls in `sovd-conv`.

**The client's dialects are build features.** A client speaks the legacy tree `/vehicle/v1` or the
ISO tree `/v1` (`sovd_client::Dialect`, module `paths`); each is a `sovd-client` Cargo feature,
`dialect-legacy` and `dialect-v1`, both in `default`. With both (the default) every constructor
builds a legacy client and `with_dialect(Dialect::V1)` switches it to `/v1`, discovering the node
once (§7.1). A dependent that wants one tree only uses `default-features = false` with one of the
two: without `dialect-legacy` there is no `Dialect::Legacy`/`Paths::legacy` (code naming them does
not compile), the `/vehicle/v1` base is not in the binary, no legacy-only behaviour (the legacy
`ecu_reset` body) remains, and the constructors build a `/v1` client in the flat form; without
`dialect-v1` there is no `Dialect::V1`, no `Paths::v1`, no node form and no discovery request. A build
with neither does not compile. Construction never sends a request in any build: on a node server a
`/v1` client resolves the node with `with_dialect(Dialect::V1)` (or is handed resolved `Paths`),
exactly as in the default build. Cargo unifies features across a build: one dependent that keeps
`sovd-client`'s default features turns both dialects back on for the whole binary
(`crates/sovd-client/tests/v1_only.rs` and `legacy_only.rs` cover the single-dialect builds).
- **`sovd-cli`** — clap CLI over `sovd-client` for manual diagnostics.

---

## 15. Testing & simulations

- **E2E (`crates/sovd-tests`)**: real `example-ecu` on `vcan0` (serial — shared bus). `gateway_e2e_test.rs`
  and `multilayer_e2e_test.rs` exercise federation/nesting. See `run-e2e-tests.sh`.
- **Auth tests**: JWT validation, scope separation, `/admin` deny/allow, discovery/enumeration
  filtering, workshop-CA chain validation incl. rogue-chain and overlong-chain rejection.
- **Simulations (`simulations/`)**: `basic_uds` (3 ECUs + gateway) and `supplier_ota` (4-tier OTA), each
  with `start.sh`/`stop.sh`/`view-logs.sh` and a `config/` dir; binaries auto-build on start. Shared
  process management in `simulations/lib/common.sh`.

---

## 16. Cross-cutting

- **Logging/tracing:** `tracing` + `tracing-subscriber` env-filter (default per-crate levels in `main.rs`);
  `TraceLayer` on every request.
- **Concurrency:** `parking_lot` mutexes for `AppState` caches; `tokio::sync::RwLock` for the subscription
  registry; `DashMap` inside `DidStore`; `tokio::sync::broadcast` for data subscriptions/SSE.
- **`AppState`** (`crates/sovd-api/src/state.rs`, `Clone` via `Arc` fields): `backends`, `did_store`,
  `subscription_manager`, `output_configs`, `operation_executions` (bounded cache), `log_config`,
  `clear_data_status`, `updates` (per-update tracking; in-memory), `updates_config`, auth context.
- **`.well-known` / admin:** `/.well-known/sovd-extensions` (vendor-extension disclosure),
  `/admin/definitions` (runtime DID CRUD, outside `/vehicle/v1`, admin-scope gated).
- **Versioning:** SOVD API edition `v1`; `x-sovd-version "1.1"`; crate version surfaced in software-info.
