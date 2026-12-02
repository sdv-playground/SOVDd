//! Fixture of the single-dialect test builds (`v1_only.rs`, `legacy_only.rs`): the real router
//! over one mock component `vm1`, optionally under node `hpc`, recording every request it
//! receives before any rewrite.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::Router;
use sovd_api::{create_router, with_node_topology, AppState, NodeTopology};
use sovd_client::testing::TestServer;
use sovd_core::{
    BackendError, BackendResult, Capabilities, DataValue, DiagnosticBackend, EntityInfo,
    FaultFilter, FaultsResult, OperationExecution, OperationInfo, ParameterInfo,
};

struct Mock {
    info: EntityInfo,
    capabilities: Capabilities,
}

#[async_trait]
impl DiagnosticBackend for Mock {
    fn entity_info(&self) -> &EntityInfo {
        &self.info
    }
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    async fn list_parameters(&self) -> BackendResult<Vec<ParameterInfo>> {
        Ok(Vec::new())
    }
    async fn read_data(&self, _: &[String]) -> BackendResult<Vec<DataValue>> {
        Ok(Vec::new())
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
}

pub struct Server {
    server: TestServer,
    log: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// The real router over `vm1`, with node `hpc` when `node`.
    pub async fn start(node: bool) -> Self {
        let mock = Mock {
            info: EntityInfo {
                id: "vm1".into(),
                name: "vm1 mock".into(),
                entity_type: "ecu".into(),
                description: None,
                href: "/v1/components/vm1".into(),
                status: Some("online".into()),
            },
            capabilities: Capabilities {
                software_update: true,
                ..Default::default()
            },
        };
        let backends = [(
            "vm1".to_string(),
            Arc::new(mock) as Arc<dyn DiagnosticBackend>,
        )]
        .into_iter()
        .collect();
        let mut state = AppState::new(backends);
        if node {
            state = state.with_node(NodeTopology::new("hpc", "HPC")).unwrap();
        }
        let router = with_node_topology(create_router(state.clone()), &state);
        let log = Arc::new(Mutex::new(Vec::new()));
        let recorder = log.clone();
        let router = Router::new()
            .fallback_service(router)
            .layer(middleware::from_fn(move |req: Request, next: Next| {
                let recorder = recorder.clone();
                async move {
                    let path = req.uri().path_and_query().map(|p| p.as_str().to_string());
                    let line = format!("{} {}", req.method(), path.unwrap_or_default());
                    recorder.lock().unwrap().push(line);
                    next.run(req).await
                }
            }));
        let server = TestServer::start(router).await.expect("test server");
        Self { server, log }
    }

    pub fn base(&self) -> String {
        self.server.base_url()
    }

    /// The requests recorded since the last call.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}
