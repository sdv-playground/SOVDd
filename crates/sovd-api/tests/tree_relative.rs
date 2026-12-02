//! Tree-relative contributions: capability paths an embedder contributes
//! relative to the tree (`CapabilityExtensions::tree_paths`) and update
//! descriptor references without a base (`/components/...`) are rendered on
//! every served tree exactly as the same input spelled under a base is.
//!
//! Covers: a server fed the relative forms answers `/docs` (global and
//! entity-scoped) and the node-level `data`/`operations` collections with the
//! same bytes as one fed the based spellings, on every tree, with and without
//! a node; descriptor references in every spelling render alike per tree;
//! without the `legacy-tree` feature a `paths` key under `/vehicle/v1` is
//! under no base. Same in-process `TestServer` pattern as `node_topology.rs`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::*;
use serde_json::Value;
use sovd_api::{
    create_router, with_node_topology, AppState, CapabilityExtensions, NodeTopology, Tree,
};
use sovd_client::testing::TestServer;
use sovd_core::{
    BackendResult, Capabilities, DataValue, DiagnosticBackend, EntityInfo, FaultFilter,
    FaultsResult, OperationExecution, OperationInfo, ParameterInfo, UpdatePackageContext,
    UpdatePackageDescriptor,
};

/// Contributed items, keyed relative to the tree: a node-level data item and
/// operation, a component-scoped path, paths with a `{param}`.
fn relative_items() -> serde_json::Map<String, Value> {
    serde_json::json!({
        "/data/x-state": { "get": { "summary": "Node state" } },
        "/operations/x-commit": { "get": { "summary": "Commit" } },
        "/operations/x-commit/executions": { "post": { "summary": "Run a commit" } },
        "/operations/x-commit/executions/{execution_id}": { "get": { "summary": "A commit" } },
        "/components/vm1/data/x-local": { "get": { "summary": "Local" } },
        "/components/{component_id}/data/x-member": { "get": { "summary": "Member" } },
    })
    .as_object()
    .unwrap()
    .clone()
}

/// A schema contributed beside the paths.
fn schemas() -> Value {
    serde_json::json!({ "XState": { "type": "object" } })
}

/// The items as `paths` spelled under `base`.
fn based(base: &str) -> CapabilityExtensions {
    let paths: serde_json::Map<String, Value> = relative_items()
        .into_iter()
        .map(|(rest, item)| (format!("{base}{rest}"), item))
        .collect();
    CapabilityExtensions::from_openapi(&serde_json::json!({
        "paths": paths,
        "components": { "schemas": schemas() },
    }))
}

/// The items as `tree_paths`.
fn tree_relative() -> CapabilityExtensions {
    CapabilityExtensions::from_tree_openapi(&serde_json::json!({
        "paths": relative_items(),
        "components": { "schemas": schemas() },
    }))
}

/// Every way of contributing the items that must answer alike: under `/v1`,
/// under the legacy base (only with the feature), tree-relative.
fn spellings() -> Vec<(&'static str, CapabilityExtensions)> {
    vec![
        ("/v1", based("/v1")),
        #[cfg(feature = "legacy-tree")]
        ("/vehicle/v1", based("/vehicle/v1")),
        ("tree-relative", tree_relative()),
    ]
}

fn members(ids: &[&str]) -> HashMap<String, Arc<dyn DiagnosticBackend>> {
    ids.iter()
        .map(|id| {
            (
                id.to_string(),
                Arc::new(MockBackend::new(id)) as Arc<dyn DiagnosticBackend>,
            )
        })
        .collect()
}

async fn flat_server(state: AppState) -> TestServer {
    TestServer::start(create_router(state))
        .await
        .expect("test server")
}

async fn node_server(state: AppState) -> TestServer {
    let state = state
        .with_node(NodeTopology::new("hpc", "High-performance computer"))
        .expect("valid node");
    TestServer::start(with_node_topology(create_router(state.clone()), &state))
        .await
        .expect("test server")
}

/// The paths compared on a server without a node.
fn flat_paths() -> Vec<String> {
    Tree::ALL
        .into_iter()
        .flat_map(|tree| {
            let base = tree.base();
            [
                format!("{base}/docs"),
                format!("{base}/components/vm1/docs"),
                format!("{base}/components/vm2/docs"),
            ]
        })
        .collect()
}

/// The paths compared on a server with a node.
fn node_paths() -> Vec<String> {
    [
        "/v1/docs",
        "/v1/components/hpc/docs",
        "/v1/components/hpc/subcomponents/vm1/docs",
        "/v1/components/hpc/data",
        "/v1/components/hpc/operations",
        #[cfg(feature = "legacy-tree")]
        "/vehicle/v1/docs",
        #[cfg(feature = "legacy-tree")]
        "/vehicle/v1/components/vm1/docs",
    ]
    .map(String::from)
    .to_vec()
}

#[tokio::test]
async fn tree_relative_paths_answer_as_based_ones_on_every_tree() {
    for (node, paths) in [(false, flat_paths()), (true, node_paths())] {
        // Each spelling's answers to `paths`, compared with the first's.
        let mut answers = Vec::new();
        for (spelling, extensions) in spellings() {
            let state =
                AppState::new(members(&["vm1", "vm2"])).with_capability_extensions(extensions);
            let server = match node {
                false => flat_server(state).await,
                true => node_server(state).await,
            };
            let mut got = Vec::new();
            for path in &paths {
                got.push(get(&server, path, None).await);
            }
            answers.push((spelling, got));
        }
        let (first, expected) = &answers[0];
        for (spelling, got) in &answers[1..] {
            for ((path, got), want) in paths.iter().zip(got).zip(expected) {
                assert_eq!(
                    got,
                    want,
                    "node={node} {path}: {spelling} vs {first}: {} vs {}",
                    String::from_utf8_lossy(&got.1),
                    String::from_utf8_lossy(&want.1)
                );
            }
        }
    }
}

#[tokio::test]
async fn tree_relative_paths_are_rendered_under_each_tree() {
    let state = AppState::new(members(&["vm1", "vm2"])).with_capability_extensions(tree_relative());
    let flat = flat_server(state.clone()).await;
    for tree in Tree::ALL {
        let base = tree.base();
        let (status, body) = get(&flat, &format!("{base}/docs"), None).await;
        assert_eq!(status, 200);
        let doc = json(&body);
        assert_eq!(
            doc["paths"][format!("{base}/data/x-state")]["get"]["summary"],
            "Node state"
        );
        assert_eq!(
            doc["paths"][format!("{base}/components/{{component_id}}/data/x-member")]["get"]
                ["summary"],
            "Member"
        );
        assert_eq!(doc["components"]["schemas"]["XState"], schemas()["XState"]);
        // Scoped: the member's paths with its id substituted.
        let (_, body) = get(&flat, &format!("{base}/components/vm2/docs"), None).await;
        let paths = json(&body)["paths"].clone();
        assert!(
            paths
                .get(format!("{base}/components/vm2/data/x-member"))
                .is_some(),
            "{paths}"
        );
        assert!(
            paths
                .get(format!("{base}/components/vm1/data/x-local"))
                .is_none(),
            "{paths}"
        );
    }

    let node = node_server(state).await;
    let (_, body) = get(&node, "/v1/docs", None).await;
    let paths = json(&body)["paths"].clone();
    assert!(
        paths.get("/v1/components/hpc/data/x-state").is_some(),
        "{paths}"
    );
    assert!(paths.get("/v1/data/x-state").is_none(), "{paths}");
    let (status, body) = get(&node, "/v1/components/hpc/data", None).await;
    assert_eq!(status, 200);
    assert_eq!(
        json(&body),
        serde_json::json!({ "items": [{
            "id": "x-state", "name": "Node state", "href": "/v1/components/hpc/data/x-state",
        }] })
    );
    let (status, body) = get(&node, "/v1/components/hpc/operations", None).await;
    assert_eq!(status, 200);
    assert_eq!(
        json(&body),
        serde_json::json!({ "items": [{
            "id": "x-commit", "name": "Commit", "href": "/v1/components/hpc/operations/x-commit",
        }] })
    );
}

#[cfg(not(feature = "legacy-tree"))]
#[tokio::test]
async fn without_the_legacy_tree_a_legacy_spelled_path_is_under_no_base() {
    let extensions = based("/vehicle/v1").with_tree_paths(
        serde_json::json!({ "/data/x-relative": { "get": { "summary": "Relative" } } })
            .as_object()
            .unwrap()
            .clone(),
    );
    let state = AppState::new(members(&["vm1"])).with_capability_extensions(extensions);

    // Listed verbatim in the docs, not rebased onto `/v1`.
    let (_, body) = get(&flat_server(state.clone()).await, "/v1/docs", None).await;
    let paths = json(&body)["paths"].clone();
    assert_eq!(
        paths["/vehicle/v1/data/x-state"]["get"]["summary"],
        "Node state"
    );
    assert!(paths.get("/v1/data/x-state").is_none(), "{paths}");
    assert_eq!(paths["/v1/data/x-relative"]["get"]["summary"], "Relative");

    // Absent from the node-level collections; the tree-relative item is listed.
    let node = node_server(state).await;
    for (collection, expected) in [("data", vec!["x-relative"]), ("operations", vec![])] {
        let (status, body) = get(&node, &format!("/v1/components/hpc/{collection}"), None).await;
        assert_eq!(status, 200);
        let body = json(&body);
        let ids: Vec<&str> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected, "{collection}");
    }
}

/// A backend describing every update with fixed entity references.
struct Described {
    inner: MockBackend,
    refs: Vec<String>,
}

#[async_trait::async_trait]
impl DiagnosticBackend for Described {
    fn entity_info(&self) -> &EntityInfo {
        self.inner.entity_info()
    }
    fn capabilities(&self) -> &Capabilities {
        self.inner.capabilities()
    }
    async fn list_parameters(&self) -> BackendResult<Vec<ParameterInfo>> {
        self.inner.list_parameters().await
    }
    async fn read_data(&self, ids: &[String]) -> BackendResult<Vec<DataValue>> {
        self.inner.read_data(ids).await
    }
    async fn get_faults(&self, filter: Option<&FaultFilter>) -> BackendResult<FaultsResult> {
        self.inner.get_faults(filter).await
    }
    async fn list_operations(&self) -> BackendResult<Vec<OperationInfo>> {
        self.inner.list_operations().await
    }
    async fn start_operation(&self, op: &str, params: &[u8]) -> BackendResult<OperationExecution> {
        self.inner.start_operation(op, params).await
    }
    async fn describe_update_package(
        &self,
        ctx: &UpdatePackageContext<'_>,
    ) -> BackendResult<UpdatePackageDescriptor> {
        let mut descriptor = sovd_core::default_descriptor_from_context(ctx);
        descriptor.affected_components = self.refs.clone();
        descriptor.added_components = self.refs.clone();
        Ok(descriptor)
    }
}

/// `vm1`, describing its updates with `refs`.
fn described(refs: &[&str]) -> AppState {
    let backend = Described {
        inner: MockBackend::new("vm1"),
        refs: refs.iter().map(|r| r.to_string()).collect(),
    };
    AppState::new(HashMap::from([(
        "vm1".to_string(),
        Arc::new(backend) as Arc<dyn DiagnosticBackend>,
    )]))
}

/// Register update `u1` on `vm1` through `component` (the component URL under
/// some tree) and return its detail body under the same tree.
async fn detail(server: &TestServer, component: &str) -> Value {
    let resp = request(
        server,
        reqwest::Method::POST,
        &format!("{component}/updates"),
        Some(serde_json::json!({ "id": "u1" })),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 201, "{component}");
    let (status, body) = get(server, &format!("{component}/updates/u1"), None).await;
    assert_eq!(
        status,
        200,
        "{component}: {}",
        String::from_utf8_lossy(&body)
    );
    json(&body)
}

#[tokio::test]
async fn descriptor_references_render_alike_in_every_spelling() {
    let refs = [
        "/components/vm1",
        "/v1/components/vm1",
        #[cfg(feature = "legacy-tree")]
        "/vehicle/v1/components/vm1",
    ];
    for tree in Tree::ALL {
        let base = tree.base();
        let component = format!("{base}/components/vm1");
        let body = detail(&flat_server(described(&refs)).await, &component).await;
        let expected = serde_json::json!(vec![component.clone(); refs.len()]);
        assert_eq!(body["affected_components"], expected, "{tree:?}: {body}");
        assert_eq!(body["added_components"], expected, "{tree:?}: {body}");

        // On a node server: the node form on `/v1`, the flat form elsewhere.
        let (at, expected) = match tree {
            Tree::V1 => (
                "/v1/components/hpc/subcomponents/vm1".to_string(),
                "/v1/components/hpc/subcomponents/vm1".to_string(),
            ),
            #[cfg(feature = "legacy-tree")]
            Tree::Legacy => (component.clone(), component.clone()),
        };
        let body = detail(&node_server(described(&refs)).await, &at).await;
        let expected = serde_json::json!(vec![expected; refs.len()]);
        assert_eq!(
            body["affected_components"], expected,
            "{tree:?} node: {body}"
        );
        assert_eq!(body["added_components"], expected, "{tree:?} node: {body}");
    }
}

#[tokio::test]
async fn the_default_descriptor_names_the_component_on_each_tree() {
    for tree in Tree::ALL {
        let component = format!("{}/components/vm1", tree.base());
        let server = flat_server(AppState::new(members(&["vm1"]))).await;
        let body = detail(&server, &component).await;
        assert_eq!(
            body["affected_components"],
            serde_json::json!([component]),
            "{body}"
        );
    }
    let body = detail(
        &node_server(AppState::new(members(&["vm1"]))).await,
        "/v1/components/hpc/subcomponents/vm1",
    )
    .await;
    assert_eq!(
        body["affected_components"],
        serde_json::json!(["/v1/components/hpc/subcomponents/vm1"])
    );
}

#[test]
fn tree_paths_make_the_extensions_non_empty() {
    assert!(CapabilityExtensions::default().is_empty());
    let extensions = CapabilityExtensions::default().with_tree_paths(relative_items());
    assert!(!extensions.is_empty());
    assert_eq!(tree_relative().tree_paths, relative_items());
    assert!(tree_relative().paths.is_empty());
}
