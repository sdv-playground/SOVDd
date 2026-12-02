//! `--dialect` end to end: the option's parsing, and the clients the CLI builds
//! from it against the real router (`sovd_api::create_router`) of a node server
//! (component `vm1` under node `hpc`), recording every request it receives
//! before any rewrite.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::Router;
use clap::Parser;
use sovd_api::{create_router, with_node_topology, AppState, NodeTopology};
use sovd_client::testing::TestServer;
use sovd_client::Dialect;
use sovd_core::{
    BackendError, BackendResult, Capabilities, DataValue, DiagnosticBackend, EntityInfo,
    FaultFilter, FaultsResult, OperationExecution, OperationInfo, ParameterInfo,
};

use super::{create_client, create_flash_client, Cli, ClientAuth};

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

/// The real router over `vm1` under node `hpc`, and the log of the requests it received.
async fn node_server() -> (TestServer, Arc<Mutex<Vec<String>>>) {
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
    let state = AppState::new(backends)
        .with_node(NodeTopology::new("hpc", "HPC"))
        .unwrap();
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
    (server, log)
}

fn take(log: &Mutex<Vec<String>>) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// The dialect `--dialect` / `SOVD_DIALECT` give for `args`, with the server and auth of `server`.
fn parse(server: &str, args: &[&str]) -> (Dialect, ClientAuth) {
    let cli = Cli::try_parse_from(
        ["sovd-cli", "--server", server]
            .iter()
            .chain(args)
            .chain(&["list"]),
    )
    .expect("args parse");
    (cli.dialect, ClientAuth::from_cli(&cli).expect("auth"))
}

/// Without `--dialect` the CLI speaks the build's default dialect.
#[test]
fn dialect_defaults_to_the_build_default() {
    let cli = Cli::try_parse_from(["sovd-cli", "list"]).expect("parse");
    assert_eq!(cli.dialect, Dialect::default());
}

/// An unknown dialect is refused with the client's own parse error.
#[test]
fn unknown_dialect_is_refused() {
    let err = Cli::try_parse_from(["sovd-cli", "--dialect", "v2", "list"])
        .err()
        .expect("refused");
    assert!(
        err.to_string().contains("unknown SOVD dialect 'v2'"),
        "{err}"
    );
}

/// A dialect this build leaves out is refused with the client's error, never mapped to the other.
#[cfg(not(feature = "dialect-legacy"))]
#[test]
fn legacy_is_refused_without_the_legacy_dialect() {
    let err = Cli::try_parse_from(["sovd-cli", "--dialect", "legacy", "list"])
        .err()
        .expect("refused");
    assert!(
        err.to_string()
            .contains("built without the 'legacy' dialect"),
        "{err}"
    );
}

/// A dialect this build leaves out is refused with the client's error, never mapped to the other.
#[cfg(not(feature = "dialect-v1"))]
#[test]
fn v1_is_refused_without_the_v1_dialect() {
    let err = Cli::try_parse_from(["sovd-cli", "--dialect", "v1", "list"])
        .err()
        .expect("refused");
    assert!(
        err.to_string().contains("built without the 'v1' dialect"),
        "{err}"
    );
}

/// The default (legacy) build without `--dialect` sends no discovery and the
/// legacy paths, for both clients.
#[cfg(feature = "dialect-legacy")]
#[tokio::test]
async fn default_speaks_legacy() {
    let (server, log) = node_server().await;
    let (dialect, auth) = parse(&server.base_url(), &[]);

    let client = create_client(&server.base_url(), &auth, dialect)
        .await
        .unwrap();
    let flash = create_flash_client(&server.base_url(), "vm1", &auth, dialect)
        .await
        .unwrap();
    assert!(
        take(&log).is_empty(),
        "the legacy dialect sends nothing to resolve"
    );

    client.get_component("vm1").await.unwrap();
    flash.list_updates().await.unwrap();
    assert_eq!(
        take(&log),
        [
            "GET /vehicle/v1/components/vm1",
            "GET /vehicle/v1/components/vm1/updates",
        ]
    );
}

/// `--dialect v1` discovers the node once per client and then speaks the node
/// form, for both clients.
#[cfg(feature = "dialect-v1")]
#[tokio::test]
async fn v1_speaks_the_node_form() {
    let (server, log) = node_server().await;
    let (dialect, auth) = parse(&server.base_url(), &["--dialect", "v1"]);
    assert_eq!(dialect, Dialect::V1);

    let discovery = ["GET /v1/components", "GET /v1/components/hpc/subcomponents"];
    let client = create_client(&server.base_url(), &auth, dialect)
        .await
        .unwrap();
    assert_eq!(take(&log), discovery);
    let flash = create_flash_client(&server.base_url(), "vm1", &auth, dialect)
        .await
        .unwrap();
    assert_eq!(take(&log), discovery);

    client.get_component("vm1").await.unwrap();
    flash.list_updates().await.unwrap();
    assert_eq!(
        take(&log),
        [
            "GET /v1/components/hpc/subcomponents/vm1",
            "GET /v1/components/hpc/subcomponents/vm1/updates",
        ]
    );
}
