//! sovdd - SOVD Server Daemon
//!
//! REST API gateway for vehicle diagnostics (UDS/CAN, DoIP, etc.)
//!
//! Usage:
//!   sovdd [OPTIONS] [config.toml]
//!
//! Options:
//!   --did-definitions <path>  Load DID definitions from file or directory
//!                             Supports .yaml/.json files (sovd-conv format)
//!
//! If no config file is provided, falls back to the repo's demo config
//! (`config/sovd.toml`, mock transport) — resolved relative to the current
//! directory, exactly like a config path given on the command line.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use sovd_api::{
    create_router, with_node_topology, AppState, AuthConfig, AuthContext, NodeTopology,
};
use sovd_conv::DidStore;
use sovd_gateway::GatewayBackend;
use sovd_proxy::SovdProxyBackend;
use sovd_uds::{
    config::{
        FlashCommitConfig, IsoTpConfig, MockConfig, OperationConfig, OutputConfig,
        ServiceOverrides, SessionConfig, SocketCanConfig, TransportConfig, UdsBackendConfig,
    },
    DiagnosticBackend, UdsBackend,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Demo config served when no config file is given on the command line.
/// Resolved relative to the current directory (like any config path argument),
/// so a bare `sovdd` from the repo root serves the mock demo ECU.
const DEMO_CONFIG_PATH: &str = "config/sovd.toml";

/// Parsed command-line arguments
struct Args {
    /// Server config file (TOML)
    config_path: Option<String>,
    /// DID definition files/directories (sovd-conv format)
    did_definitions: Vec<String>,
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut result = Args {
        config_path: None,
        did_definitions: Vec::new(),
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--did-definitions" | "-d" => {
                if i + 1 < args.len() {
                    result.did_definitions.push(args[i + 1].clone());
                    i += 2;
                } else {
                    tracing::error!("Missing argument for --did-definitions");
                    i += 1;
                }
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            arg if !arg.starts_with('-') => {
                // Positional argument = config file
                result.config_path = Some(arg.to_string());
                i += 1;
            }
            _ => {
                tracing::warn!("Unknown argument: {}", args[i]);
                i += 1;
            }
        }
    }

    result
}

fn print_help() {
    eprintln!(
        r#"sovdd - SOVD Server Daemon

Usage: sovdd [OPTIONS] [config.toml]

Options:
  -d, --did-definitions <path>  Load DID definitions from file or directory
                                Supports .yaml/.json files (sovd-conv format)
                                Can be specified multiple times
  -h, --help                    Print this help message

Examples:
  # No config: serve the demo config (config/sovd.toml, mock transport).
  # Run from the repo root so the demo config file resolves.
  sovdd

  # Run with config file
  sovdd config.toml

  # Run with DID definitions
  sovdd --did-definitions examples/config/did-definitions/ config.toml

  # Multiple definition files
  sovdd -d engine.did.yaml -d transmission.did.yaml config.toml
"#
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize logging
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "sovdd=info,sovd_api=info,sovd_uds=debug,sovd_gateway=info".into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    tracing::info!("Starting sovdd (SOVD Server Daemon)");

    // Install the rustls crypto provider (ring) for in-process TLS. Harmless
    // when TLS is unused; required before building any rustls server config.
    // rustls 0.23.48 deprecates the ring provider for its lack of post-quantum
    // algorithms; which provider this daemon ships is a decision of its own.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Parse command-line arguments
    let args = parse_args();

    // Load DID definitions from files
    let did_store = load_did_definitions(&args)?;
    let did_count = did_store.len();
    if did_count > 0 {
        tracing::info!("Loaded {} DID definitions from files", did_count);
    }

    // Resolve the effective config path. With no argument, fall back to the
    // repo's demo config (mock transport) so a bare `sovdd` keeps serving the
    // demo ECU.
    let config_path = match args.config_path {
        Some(path) => {
            tracing::info!("Loading config from: {}", path);
            path
        }
        None => {
            if !Path::new(DEMO_CONFIG_PATH).is_file() {
                anyhow::bail!(
                    "no config file given, and the demo config '{}' was not found in the \
                     current directory. Run from the repo root to serve the demo, or pass a \
                     config file: sovdd <config.toml> (see --help)",
                    DEMO_CONFIG_PATH
                );
            }
            tracing::warn!(
                "no config given — serving demo config from {}",
                DEMO_CONFIG_PATH
            );
            DEMO_CONFIG_PATH.to_string()
        }
    };

    // Load backend configuration (also registers inline params in DidStore)
    let (backends, port, output_configs) = load_config_file(&config_path, &did_store).await?;

    let final_count = did_store.len();
    if final_count > did_count {
        tracing::info!(
            "Registered {} additional DIDs from config",
            final_count - did_count
        );
    }

    // Register standard identification DIDs as global (available to all components).
    // These are spec-defined strings (ISO 14229-1 Annex C) — no YAML entry needed.
    // Per-component YAML entries take precedence if present.
    register_standard_dids(&did_store);

    // Build the client-authentication context (JWT-bearer slice, ISO
    // 17978-3 C-030/C-032). `[server.auth]` selects disabled (default —
    // open surface for dev/mock) / static (dev token) / oidc (validate
    // JWTs against trusted issuers' JWKS). See tasks/sovdd-auth-slice.md.
    let auth_config = load_auth_config(&config_path)?;
    let allow_insecure_transport = auth_config.allow_insecure_transport;
    let auth = AuthContext::from_config(auth_config)
        .await
        .map_err(|e| anyhow::anyhow!("auth config: {}", e))?;
    let auth_enabled = !auth.is_open();
    if auth_enabled {
        tracing::info!("Client authentication enabled");
    } else {
        tracing::warn!(
            "Client authentication DISABLED (open surface) — set [server.auth] to enable"
        );
    }

    // Create the app state with DID store, output configs, and auth context
    let mut state = AppState::with_output_configs(backends, Arc::new(did_store), output_configs)
        .with_auth(Arc::new(auth));
    // `[server.node]`: on `/v1`, serve the components as the subcomponents of
    // one node only.
    if let Some(node) = load_node_config(&config_path)? {
        let id = node.id().to_owned();
        state = state
            .with_node(node)
            .map_err(|e| anyhow::anyhow!("[server.node] {e}"))?;
        tracing::info!(
            node = id,
            "serving the components on /v1 as the subcomponents of node"
        );
    }

    // Create the router; the node topology wraps it last.
    let app = with_node_topology(create_router(state.clone()), &state);

    // Bind to address
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    // Serve over TLS when `[server.tls]` is configured (rustls/ring), else
    // plain HTTP (dev/sim, or when TLS is terminated by a fronting proxy).
    let tls_config = load_tls_config(&config_path)?;
    // Don't serve authenticated traffic over plaintext by accident — bearer
    // tokens must not cross the wire in cleartext.
    if auth_enabled && tls_config.is_none() {
        if !allow_insecure_transport {
            anyhow::bail!(
                "[server.auth] is enabled but [server.tls] is not configured — bearer tokens \
                 would cross the wire in cleartext. Configure [server.tls], or set \
                 [server.auth] allow_insecure_transport = true for loopback dev/CI."
            );
        }
        tracing::warn!(
            "Serving authenticated traffic over PLAIN HTTP (allow_insecure_transport=true) — \
             tokens are NOT encrypted in transit"
        );
    }
    // Self-advertise this SOVD endpoint over mDNS / DNS-SD (ISO 17978-3 §5.11,
    // C-010/011) on both transports; the `accessurl` scheme tells the client
    // which one to dial. Hostname from the TLS leaf (https arm), else
    // `[server] identification`, else the OS hostname; TXT identification is
    // `[server] identification` when set (stable across enrolment). The rule
    // lives in `SovdAdvertiser::new`.
    let identification = load_server_identification(&config_path)?;
    let mut identities: Vec<sovd_mdns::Identity<'_>> = identification
        .as_deref()
        .map(sovd_mdns::Identity::Configured)
        .into_iter()
        .collect();
    match tls_config {
        Some(tls) => {
            tracing::info!("Listening on https://{} (TLS, rustls)", addr);
            let rustls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&tls.cert, &tls.key)
                .await
                .map_err(|e| anyhow::anyhow!("failed to load TLS cert/key: {}", e))?;
            let leaf_der: Option<Vec<u8>> = std::fs::File::open(&tls.cert)
                .ok()
                .and_then(|f| {
                    rustls_pemfile::certs(&mut std::io::BufReader::new(f))
                        .filter_map(Result::ok)
                        .next()
                })
                .map(|c| c.to_vec());
            identities.extend(leaf_der.as_deref().map(sovd_mdns::Identity::Leaf));
            identities.push(sovd_mdns::Identity::Hostname);
            // `_mdns` holds the guard until `serve` returns — on SIGTERM /
            // ctrl-c too, via graceful shutdown — and dropping it sends DNS-SD
            // goodbye packets.
            let _mdns = start_mdns(&identities, sovd_mdns::Scheme::Https, addr);
            let handle = axum_server::Handle::new();
            tokio::spawn({
                let handle = handle.clone();
                async move {
                    shutdown_signal().await;
                    handle.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
                }
            });
            axum_server::bind_rustls(addr, rustls)
                .handle(handle)
                .serve(app.into_make_service())
                .await?;
        }
        None => {
            tracing::info!("Listening on http://{}", addr);
            let listener = tokio::net::TcpListener::bind(addr).await?;
            identities.push(sovd_mdns::Identity::Hostname);
            let _mdns = start_mdns(&identities, sovd_mdns::Scheme::Http, addr);
            // One signal task drives both the graceful shutdown and its 5 s cap,
            // so a long-lived (SSE / subscription) client can't hold SIGTERM open
            // and block the goodbye.
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(());
            tokio::spawn(async move {
                shutdown_signal().await;
                let _ = stop_tx.send(());
            });
            let mut graceful_rx = stop_rx.clone();
            let mut cap_rx = stop_rx;
            let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = graceful_rx.changed().await;
            });
            tokio::select! {
                result = serve => result?,
                _ = async {
                    let _ = cap_rx.changed().await;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                } => tracing::warn!("graceful shutdown timed out after 5 s; closing"),
            }
        }
    }

    Ok(())
}

/// Resolves on ctrl-c or (on unix) SIGTERM — the trigger for graceful
/// shutdown, so `serve` returns and the mDNS guard sends its goodbye.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received; stopping server");
}

/// Start the mDNS / DNS-SD advertiser. Best-effort: a failure to advertise
/// must never stop serving, so it is logged and `None` returned.
fn start_mdns(
    identities: &[sovd_mdns::Identity<'_>],
    scheme: sovd_mdns::Scheme,
    addr: SocketAddr,
) -> Option<sovd_mdns::AdvertiserGuard> {
    let Some(adv) = sovd_mdns::SovdAdvertiser::new(identities, scheme, &addr.to_string()) else {
        tracing::warn!(
            "SOVD mDNS advertise skipped: no usable instance name (identification, TLS leaf or hostname)"
        );
        return None;
    };
    match adv.start() {
        Ok(guard) => Some(guard),
        Err(e) => {
            tracing::warn!(error = %e, "SOVD mDNS advertise failed; serving without discovery");
            None
        }
    }
}

/// Load DID definitions from CLI arguments
fn load_did_definitions(args: &Args) -> anyhow::Result<DidStore> {
    let mut store = DidStore::new();

    for path_str in &args.did_definitions {
        let path = Path::new(path_str);
        if path.is_dir() {
            load_did_definitions_from_directory(&mut store, path)?;
        } else if path.is_file() {
            load_did_definition_file(&mut store, path)?;
        } else {
            tracing::warn!("DID definitions path not found: {}", path_str);
        }
    }

    Ok(store)
}

/// Load DID definitions from a directory
fn load_did_definitions_from_directory(store: &mut DidStore, dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_file() {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "yaml" || ext == "yml" || ext == "json" {
                if let Err(e) = load_did_definition_file(store, &path) {
                    tracing::warn!("Failed to load {}: {}", path.display(), e);
                }
            }
        }
    }
    Ok(())
}

/// Load a single DID definition file (sovd-conv format)
fn load_did_definition_file(store: &mut DidStore, path: &Path) -> anyhow::Result<()> {
    let content = std::fs::read_to_string(path)?;
    let loaded = DidStore::from_yaml(&content)?;

    let count = loaded.len();
    tracing::info!("Loaded {} DIDs from {}", count, path.display());

    // Merge into main store
    for did in loaded.list() {
        if let Some(def) = loaded.get(did) {
            store.register(did, def);
        }
    }

    // Update metadata if present
    let meta = loaded.meta();
    if meta.name.is_some() || meta.version.is_some() {
        store.set_meta(meta);
    }

    Ok(())
}

/// Parse the `[server.auth]` section for the JWT-bearer auth slice.
/// Re-reads the config file (cheap; keeps `load_config_file` untouched).
fn load_auth_config(path: &str) -> anyhow::Result<AuthConfig> {
    let content = std::fs::read_to_string(path)?;
    let config: toml::Value = toml::from_str(&content)?;
    match config.get("server").and_then(|s| s.get("auth")) {
        Some(auth) => Ok(auth.clone().try_into()?),
        None => Ok(AuthConfig::default()),
    }
}

/// Parse the optional `[server.node]` section: `id` (required, the node's
/// component id), `name` (default: the id) and `identification` (optional,
/// the unit's own name on the node's document, distinct from its id).
fn load_node_config(path: &str) -> anyhow::Result<Option<NodeTopology>> {
    let content = std::fs::read_to_string(path)?;
    let config: toml::Value = toml::from_str(&content)?;
    let Some(node) = config.get("server").and_then(|s| s.get("node")) else {
        return Ok(None);
    };
    let id = node
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("[server.node] missing 'id' (the node's component id)"))?;
    let name = node.get("name").and_then(|v| v.as_str()).unwrap_or(id);
    let topology = NodeTopology::new(id, name);
    Ok(Some(
        match node.get("identification").and_then(|v| v.as_str()) {
            Some(identification) => topology.with_identification(identification),
            None => topology,
        },
    ))
}

/// In-process TLS settings parsed from `[server.tls]`.
struct TlsConfig {
    cert: String,
    key: String,
}

/// Parse the optional `[server.tls]` section (PEM cert + key paths).
/// `Ok(None)` ⇒ serve plain HTTP (dev/sim, or TLS terminated by a front).
fn load_tls_config(path: &str) -> anyhow::Result<Option<TlsConfig>> {
    let content = std::fs::read_to_string(path)?;
    let config: toml::Value = toml::from_str(&content)?;
    let Some(tls) = config.get("server").and_then(|s| s.get("tls")) else {
        return Ok(None);
    };
    let cert = tls
        .get("cert")
        .and_then(|c| c.as_str())
        .ok_or_else(|| anyhow::anyhow!("[server.tls] missing 'cert' (path to PEM certificate)"))?;
    let key = tls
        .get("key")
        .and_then(|k| k.as_str())
        .ok_or_else(|| anyhow::anyhow!("[server.tls] missing 'key' (path to PEM private key)"))?;
    Ok(Some(TlsConfig {
        cert: cert.to_string(),
        key: key.to_string(),
    }))
}

/// Parse the optional `[server] identification` — the SOVD server id used as
/// the mDNS instance / `<id>.local` hostname. `Ok(None)` ⇒ fall back to the TLS
/// leaf, then the OS hostname.
fn load_server_identification(path: &str) -> anyhow::Result<Option<String>> {
    let content = std::fs::read_to_string(path)?;
    let config: toml::Value = toml::from_str(&content)?;
    Ok(config
        .get("server")
        .and_then(|s| s.get("identification"))
        .and_then(|i| i.as_str())
        .map(str::to_string))
}

/// Load configuration from TOML file
async fn load_config_file(
    path: &str,
    did_store: &DidStore,
) -> anyhow::Result<(
    HashMap<String, Arc<dyn DiagnosticBackend>>,
    u16,
    HashMap<String, Vec<OutputConfig>>,
)> {
    let content = std::fs::read_to_string(path)?;
    let config: toml::Value = toml::from_str(&content)?;

    let port = config
        .get("server")
        .and_then(|s| s.get("port"))
        .and_then(|p| p.as_integer())
        .unwrap_or(18081) as u16;

    let mut backends: HashMap<String, Arc<dyn DiagnosticBackend>> = HashMap::new();
    let mut output_configs: HashMap<String, Vec<OutputConfig>> = HashMap::new();

    // Check if gateway mode is enabled
    let gateway_enabled = config
        .get("gateway")
        .and_then(|g| g.get("enabled"))
        .and_then(|e| e.as_bool())
        .unwrap_or(false);

    // Load ECU configs
    tracing::info!(keys = ?config.as_table().map(|t| t.keys().collect::<Vec<_>>()), "Config root keys");
    if let Some(ecus) = config.get("ecu").and_then(|e| e.as_table()) {
        tracing::info!(ecu_count = ecus.len(), "Loading ECU configs");
        for (ecu_id, ecu_config) in ecus {
            tracing::info!(ecu_id = %ecu_id, "Processing ECU config");
            // Register inline params from config into DidStore
            register_inline_params(ecu_id, ecu_config, did_store)?;

            // Collect output configs for this ECU
            let outputs = load_outputs(ecu_config)?;
            if !outputs.is_empty() {
                output_configs.insert(ecu_id.clone(), outputs);
            }

            let backend = create_ecu_backend(ecu_id, ecu_config, &config).await?;
            let backend: Arc<dyn DiagnosticBackend> = Arc::new(backend);

            if gateway_enabled {
                // Will be added to gateway below
            } else {
                backends.insert(ecu_id.clone(), backend.clone());
            }

            // Store for gateway if needed
            if gateway_enabled {
                backends.insert(format!("_ecu_{}", ecu_id), backend);
            }
        }
    }

    // Load proxy configs (SOVD-over-HTTP backends)
    if let Some(proxies) = config.get("proxy").and_then(|p| p.as_table()) {
        tracing::info!(proxy_count = proxies.len(), "Loading proxy configs");
        for (proxy_id, proxy_config) in proxies {
            let name = proxy_config
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or(proxy_id);
            let url = proxy_config
                .get("url")
                .and_then(|u| u.as_str())
                .ok_or_else(|| anyhow::anyhow!("Proxy '{}' missing 'url' field", proxy_id))?;
            let component_id = proxy_config
                .get("component_id")
                .and_then(|c| c.as_str())
                .ok_or_else(|| {
                    anyhow::anyhow!("Proxy '{}' missing 'component_id' field", proxy_id)
                })?;

            let auth_token = proxy_config.get("auth_token").and_then(|t| t.as_str());

            tracing::info!(
                proxy_id = %proxy_id,
                name = %name,
                url = %url,
                component_id = %component_id,
                auth = auth_token.is_some(),
                "Creating proxy backend"
            );

            let backend = SovdProxyBackend::with_auth(proxy_id, url, component_id, auth_token)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to create proxy '{}': {}", proxy_id, e))?;
            let backend: Arc<dyn DiagnosticBackend> = Arc::new(backend);

            if gateway_enabled {
                backends.insert(format!("_proxy_{}", proxy_id), backend);
            } else {
                backends.insert(proxy_id.clone(), backend);
            }
        }
    }

    // Create gateway if enabled
    if gateway_enabled {
        let gw_section = config.get("gateway");
        let gw_id_val = gw_section.and_then(|g| g.get("id"));
        tracing::info!(?gw_section, ?gw_id_val, "Gateway config debug");

        let gateway_id = gw_id_val
            .and_then(|i| i.as_str())
            .unwrap_or("vehicle_gateway");

        let gateway_name = gw_section
            .and_then(|g| g.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("Vehicle Gateway");

        tracing::info!(gateway_id = %gateway_id, gateway_name = %gateway_name, "Creating gateway");

        let mut gateway = GatewayBackend::new(gateway_id, gateway_name, None);

        // Register all ECU backends with gateway
        let ecu_keys: Vec<String> = backends
            .keys()
            .filter(|k| k.starts_with("_ecu_"))
            .cloned()
            .collect();

        for key in &ecu_keys {
            if let Some(backend) = backends.remove(key) {
                gateway.register_backend(backend);
            }
        }

        // Register proxy backends with gateway
        let proxy_keys: Vec<String> = backends
            .keys()
            .filter(|k| k.starts_with("_proxy_"))
            .cloned()
            .collect();

        for key in &proxy_keys {
            if let Some(backend) = backends.remove(key) {
                gateway.register_backend(backend);
            }
        }

        // CAN bus auto-discovery: scan for ECUs not explicitly configured
        #[cfg(target_os = "linux")]
        if let Some(scan_config) = gw_section.and_then(|g| g.get("scan")) {
            let scan_interface = scan_config
                .get("interface")
                .and_then(|i| i.as_str())
                .unwrap_or("can0")
                .to_string();
            let scan_timeout = scan_config
                .get("timeout_ms")
                .and_then(|t| t.as_integer())
                .unwrap_or(2000) as u64;

            // Collect CAN ID pairs of already-configured ECUs to avoid duplicates
            let configured_ids: std::collections::HashSet<(u32, u32)> =
                collect_configured_can_ids(&config);

            tracing::info!(
                interface = %scan_interface,
                timeout_ms = scan_timeout,
                configured_ecus = configured_ids.len(),
                "Running CAN bus ECU auto-discovery"
            );

            let cfg = sovd_uds::scanner::ScanConfig {
                interface: scan_interface,
                timeout_ms: scan_timeout,
            };

            match sovd_uds::scanner::scan_can_bus(&cfg).await {
                Ok(discovered) => {
                    let session_config = if let Some(s) = config.get("session") {
                        parse_session_config(s).unwrap_or_default()
                    } else {
                        SessionConfig::default()
                    };

                    // Parse default flash config for discovered ECUs from [gateway.scan.flash]
                    let scan_flash_config =
                        load_flash_commit_config(scan_config).unwrap_or_default();

                    for ecu in discovered {
                        // Skip if this ECU's CAN IDs are already explicitly configured
                        if configured_ids.contains(&(ecu.tx_can_id, ecu.rx_can_id)) {
                            tracing::info!(
                                address = format!("0x{:02X}", ecu.address),
                                "Skipping discovered ECU (already configured)"
                            );
                            continue;
                        }

                        let ecu_id = format!("ecu_0x{:02x}", ecu.address);
                        let ecu_name = ecu
                            .part_number
                            .as_deref()
                            .map(|pn| format!("Discovered ECU {} (0x{:02X})", pn, ecu.address))
                            .unwrap_or_else(|| format!("Discovered ECU 0x{:02X}", ecu.address));

                        let backend_config = UdsBackendConfig {
                            id: ecu_id.clone(),
                            name: ecu_name.clone(),
                            description: Some(format!(
                                "Auto-discovered on {} at address 0x{:02X}",
                                ecu.interface, ecu.address
                            )),
                            transport: TransportConfig::SocketCan(SocketCanConfig {
                                interface: ecu.interface.clone(),
                                bitrate: 500000,
                                isotp: IsoTpConfig {
                                    tx_id: format!("0x{:08X}", ecu.tx_can_id),
                                    rx_id: format!("0x{:08X}", ecu.rx_can_id),
                                    tx_padding: 0xCC,
                                    rx_padding: 0xCC,
                                    block_size: 0,
                                    st_min_us: 0,
                                    tx_dl: 8,
                                },
                            }),
                            operations: vec![],
                            outputs: vec![],
                            service_overrides: Default::default(),
                            sessions: session_config.clone(),
                            flash_commit: scan_flash_config.clone(),
                            // Auto-discovered ECUs have no per-ECU unlock config.
                            unlock: None,
                        };

                        match UdsBackend::new(backend_config).await {
                            Ok(backend) => {
                                tracing::info!(
                                    ecu_id = %ecu_id,
                                    name = %ecu_name,
                                    address = format!("0x{:02X}", ecu.address),
                                    vin = ?ecu.vin,
                                    "Registered auto-discovered ECU"
                                );

                                // Register identification DIDs for this ECU
                                register_discovered_ecu_dids(&ecu_id, &ecu, did_store);

                                gateway.register_backend(Arc::new(backend));
                            }
                            Err(e) => {
                                tracing::warn!(
                                    address = format!("0x{:02X}", ecu.address),
                                    error = %e,
                                    "Failed to create backend for discovered ECU"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "CAN bus scan failed, continuing without discovery");
                }
            }
        }

        backends.insert(gateway_id.to_string(), Arc::new(gateway));
    }

    let keys: Vec<&String> = backends.keys().collect();
    tracing::info!(?keys, "Final backend keys");

    Ok((backends, port, output_configs))
}

/// Create an ECU backend from config
async fn create_ecu_backend(
    ecu_id: &str,
    ecu_config: &toml::Value,
    root_config: &toml::Value,
) -> anyhow::Result<UdsBackend> {
    let name = ecu_config
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or(ecu_id);

    let description = ecu_config
        .get("description")
        .and_then(|d| d.as_str())
        .map(|s| s.to_string());

    // Get transport config (shared or per-ECU)
    let transport = if let Some(t) = ecu_config.get("transport") {
        parse_transport_config(t)?
    } else if let Some(t) = root_config.get("transport") {
        parse_transport_config(t)?
    } else {
        TransportConfig::Mock(MockConfig { latency_ms: 10 })
    };

    // Load operations
    let operations = load_operations(ecu_config)?;

    // Session config (per-ECU first, then root-level fallback)
    let mut sessions = if let Some(s) = ecu_config.get("session") {
        parse_session_config(s)?
    } else if let Some(s) = root_config.get("session") {
        parse_session_config(s)?
    } else {
        SessionConfig::default()
    };

    // Per-ECU [ecu.*.security] section (gateway config pattern) — merge into session config
    if let Some(sec) = ecu_config.get("security") {
        let level = sec.get("level").and_then(|v| v.as_integer()).unwrap_or(
            sessions
                .security
                .as_ref()
                .map(|s| s.level as i64)
                .unwrap_or(1),
        ) as u8;
        let enabled = sec.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
        sessions.security = Some(sovd_uds::config::SecurityConfig { enabled, level });
    }

    // Parse per-ECU service overrides (for OEM variants like Vortex Motors)
    let service_overrides = if let Some(so) = ecu_config.get("service_overrides") {
        parse_service_overrides(so)?
    } else if let Some(so) = root_config.get("service_overrides") {
        parse_service_overrides(so)?
    } else {
        Default::default()
    };

    let outputs = load_outputs(ecu_config)?;

    // Load flash commit/rollback config
    let flash_commit = load_flash_commit_config(ecu_config)?;

    // Load transparent server-side SecurityAccess (UDS 0x27) config, if any
    let unlock = load_unlock_config(ecu_config)?;

    let config = UdsBackendConfig {
        id: ecu_id.to_string(),
        name: name.to_string(),
        description,
        transport,
        operations,
        outputs,
        service_overrides,
        sessions,
        flash_commit,
        unlock,
    };

    tracing::info!(ecu_id = %ecu_id, "Creating UDS backend");
    UdsBackend::new(config)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e))
}

fn parse_transport_config(config: &toml::Value) -> anyhow::Result<TransportConfig> {
    let transport_type = config
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("mock");

    match transport_type {
        "socketcan" => {
            let interface = config
                .get("interface")
                .and_then(|i| i.as_str())
                .unwrap_or("vcan0")
                .to_string();

            let bitrate = config
                .get("bitrate")
                .and_then(|b| b.as_integer())
                .unwrap_or(500000) as u32;

            let isotp = config.get("isotp").ok_or_else(|| {
                anyhow::anyhow!("SocketCAN transport requires isotp configuration")
            })?;

            let tx_id = isotp
                .get("tx_id")
                .and_then(|t| t.as_str())
                .unwrap_or("0x7E0")
                .to_string();

            let rx_id = isotp
                .get("rx_id")
                .and_then(|r| r.as_str())
                .unwrap_or("0x7E8")
                .to_string();

            let tx_padding = isotp
                .get("tx_padding")
                .and_then(|p| p.as_integer())
                .unwrap_or(0xCC) as u8;

            let rx_padding = isotp
                .get("rx_padding")
                .and_then(|p| p.as_integer())
                .unwrap_or(0xCC) as u8;

            let block_size = isotp
                .get("block_size")
                .and_then(|b| b.as_integer())
                .unwrap_or(0) as u8;

            let st_min_us = isotp
                .get("st_min_us")
                .and_then(|s| s.as_integer())
                .unwrap_or(0) as u32;

            let tx_dl = isotp.get("tx_dl").and_then(|t| t.as_integer()).unwrap_or(8) as u8;

            Ok(TransportConfig::SocketCan(SocketCanConfig {
                interface,
                bitrate,
                isotp: IsoTpConfig {
                    tx_id,
                    rx_id,
                    tx_padding,
                    rx_padding,
                    block_size,
                    st_min_us,
                    tx_dl,
                },
            }))
        }
        _ => Ok(TransportConfig::Mock(MockConfig {
            latency_ms: config
                .get("latency_ms")
                .and_then(|l| l.as_integer())
                .unwrap_or(10) as u64,
        })),
    }
}

fn parse_session_config(config: &toml::Value) -> anyhow::Result<SessionConfig> {
    let default_session = config
        .get("default_session")
        .and_then(|d| d.as_integer())
        .unwrap_or(0x01) as u8;
    let programming_session = config
        .get("programming_session")
        .and_then(|p| p.as_integer())
        .unwrap_or(0x02) as u8;
    let extended_session = config
        .get("extended_session")
        .and_then(|e| e.as_integer())
        .unwrap_or(0x03) as u8;
    let engineering_session = config
        .get("engineering_session")
        .and_then(|e| e.as_integer())
        .unwrap_or(0x60) as u8;
    let transfer_data_block_counter_start = config
        .get("transfer_data_block_counter_start")
        .and_then(|v| v.as_integer())
        .unwrap_or(0) as u8;
    let transfer_data_block_counter_wrap = config
        .get("transfer_data_block_counter_wrap")
        .and_then(|v| v.as_integer())
        .unwrap_or(0) as u8;

    tracing::info!(
        "parse_session_config: default={:#x}, programming={:#x}, extended={:#x}, engineering={:#x}, block_counter_start={}, block_counter_wrap={}",
        default_session, programming_session, extended_session, engineering_session,
        transfer_data_block_counter_start, transfer_data_block_counter_wrap
    );

    // Parse [session.security] sub-table if present
    let security = config.get("security").and_then(|sec| {
        let enabled = sec
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let level = sec.get("level").and_then(|v| v.as_integer()).unwrap_or(1) as u8;
        if enabled {
            Some(sovd_uds::config::SecurityConfig { enabled, level })
        } else {
            None
        }
    });

    Ok(SessionConfig {
        default_session,
        programming_session,
        extended_session,
        engineering_session,
        transfer_data_block_counter_start,
        transfer_data_block_counter_wrap,
        security,
        ..Default::default()
    })
}

fn parse_service_overrides(config: &toml::Value) -> anyhow::Result<ServiceOverrides> {
    Ok(ServiceOverrides {
        diagnostic_session_control: config
            .get("diagnostic_session_control")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        ecu_reset: config
            .get("ecu_reset")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        clear_diagnostic_info: config
            .get("clear_diagnostic_info")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        read_dtc_info: config
            .get("read_dtc_info")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        read_data_by_id: config
            .get("read_data_by_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        security_access: config
            .get("security_access")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        read_data_by_periodic_id: config
            .get("read_data_by_periodic_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        dynamically_define_data_id: config
            .get("dynamically_define_data_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        write_data_by_id: config
            .get("write_data_by_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        io_control_by_id: config
            .get("io_control_by_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        routine_control: config
            .get("routine_control")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        request_download: config
            .get("request_download")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        request_upload: config
            .get("request_upload")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        transfer_data: config
            .get("transfer_data")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        request_transfer_exit: config
            .get("request_transfer_exit")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        tester_present: config
            .get("tester_present")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
        link_control: config
            .get("link_control")
            .and_then(|v| v.as_integer())
            .map(|v| v as u8),
    })
}

fn load_operations(ecu_config: &toml::Value) -> anyhow::Result<Vec<OperationConfig>> {
    let mut operations = Vec::new();

    if let Some(ops) = ecu_config.get("operations").and_then(|o| o.as_array()) {
        for op in ops {
            operations.push(OperationConfig {
                id: op
                    .get("id")
                    .and_then(|i| i.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Operation missing id"))?
                    .to_string(),
                name: op
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string(),
                rid: op
                    .get("rid")
                    .and_then(|r| r.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Operation missing rid"))?
                    .to_string(),
                description: op
                    .get("description")
                    .and_then(|d| d.as_str())
                    .map(|s| s.to_string()),
                security_level: op
                    .get("security_level")
                    .and_then(|s| s.as_integer())
                    .unwrap_or(0) as u8,
            });
        }
    }

    Ok(operations)
}

fn load_flash_commit_config(ecu_config: &toml::Value) -> anyhow::Result<FlashCommitConfig> {
    let flash = match ecu_config.get("flash") {
        Some(f) => f,
        None => return Ok(FlashCommitConfig::default()),
    };

    let supports_rollback = flash
        .get("supports_rollback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let commit_routine = flash
        .get("commit_routine")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let rollback_routine = flash
        .get("rollback_routine")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    if supports_rollback {
        tracing::info!(
            commit_routine = ?commit_routine,
            rollback_routine = ?rollback_routine,
            "Flash commit/rollback enabled"
        );
    }

    Ok(FlashCommitConfig {
        supports_rollback,
        commit_routine,
        rollback_routine,
    })
}

/// Parse the optional per-ECU `[ecu.*.unlock]` section into an
/// [`UnlockConfig`]. Absent ⇒ `None` (no transparent server-side
/// SecurityAccess for this ECU).
fn load_unlock_config(
    ecu_config: &toml::Value,
) -> anyhow::Result<Option<sovd_uds::config::UnlockConfig>> {
    let unlock = match ecu_config.get("unlock") {
        Some(u) => u,
        None => return Ok(None),
    };

    let algorithm = unlock
        .get("algorithm")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("[ecu.*.unlock] requires a string 'algorithm'"))?
        .to_string();

    let secret_hex = unlock
        .get("secret_hex")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("[ecu.*.unlock] requires a string 'secret_hex'"))?
        .to_string();

    let level = unlock
        .get("level")
        .and_then(|v| v.as_integer())
        .map(|v| v as u8);

    tracing::info!(
        algorithm = %algorithm,
        level = ?level,
        "Transparent server-side SecurityAccess configured"
    );

    Ok(Some(sovd_uds::config::UnlockConfig {
        algorithm,
        secret_hex,
        level,
    }))
}

fn load_outputs(ecu_config: &toml::Value) -> anyhow::Result<Vec<OutputConfig>> {
    use sovd_uds::config::DataType;

    let mut outputs = Vec::new();

    if let Some(outs) = ecu_config.get("outputs").and_then(|o| o.as_array()) {
        for out in outs {
            let data_type = out
                .get("data_type")
                .and_then(|t| t.as_str())
                .map(|s| match s {
                    "uint8" => DataType::Uint8,
                    "uint16" => DataType::Uint16,
                    "uint32" => DataType::Uint32,
                    "int8" => DataType::Int8,
                    "int16" => DataType::Int16,
                    "int32" => DataType::Int32,
                    "float" => DataType::Float,
                    "string" => DataType::String,
                    "bytes" => DataType::Bytes,
                    _ => DataType::Uint8,
                });

            let allowed = out
                .get("allowed")
                .and_then(|a| a.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            outputs.push(OutputConfig {
                id: out
                    .get("id")
                    .and_then(|i| i.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Output missing id"))?
                    .to_string(),
                name: out
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string(),
                ioid: out
                    .get("ioid")
                    .and_then(|i| i.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Output missing ioid"))?
                    .to_string(),
                default_value: out
                    .get("default_value")
                    .and_then(|d| d.as_str())
                    .unwrap_or("00")
                    .to_string(),
                description: out
                    .get("description")
                    .and_then(|d| d.as_str())
                    .map(|s| s.to_string()),
                security_level: out
                    .get("security_level")
                    .and_then(|s| s.as_integer())
                    .unwrap_or(0) as u8,
                data_type,
                unit: out
                    .get("unit")
                    .and_then(|u| u.as_str())
                    .map(|s| s.to_string()),
                scale: out.get("scale").and_then(|s| s.as_float()).unwrap_or(1.0),
                offset: out.get("offset").and_then(|o| o.as_float()).unwrap_or(0.0),
                min: out.get("min").and_then(|m| m.as_float()),
                max: out.get("max").and_then(|m| m.as_float()),
                allowed,
            });
        }
    }

    Ok(outputs)
}

/// Register standard UDS identification DIDs as global definitions.
///
/// Standard DIDs (ISO 14229-1 Annex C) are always strings and read-only.
/// Registering them globally means every component can decode them without
/// needing explicit YAML entries. Per-component YAML entries still take
/// precedence for display name, length, etc.
fn register_standard_dids(did_store: &DidStore) {
    use sovd_conv::{DataType, DidDefinition};
    use sovd_uds::uds::standard_did;

    let mut count = 0;
    for &(did, key, label) in standard_did::IDENTIFICATION_DIDS {
        // Skip if a global (non-component-scoped) definition already exists.
        // Component-scoped definitions (from YAML files with component_id) should
        // NOT prevent the global fallback from being registered, since other ECUs
        // still need a definition to decode these standard DIDs.
        if did_store.contains_global(did) {
            continue;
        }

        let def = DidDefinition::scalar(DataType::String)
            .with_id(key)
            .with_name(label);

        did_store.register(did, def);
        count += 1;
    }

    if count > 0 {
        tracing::info!("Registered {} standard identification DIDs", count);
    }
}

/// Register inline params from TOML config into DidStore
fn register_inline_params(
    ecu_id: &str,
    ecu_config: &toml::Value,
    did_store: &DidStore,
) -> anyhow::Result<()> {
    use sovd_conv::types::DataType;
    use sovd_conv::DidDefinition;

    let params = match ecu_config
        .get("params")
        .or_else(|| ecu_config.get("parameters"))
    {
        Some(p) => match p.as_array() {
            Some(arr) => {
                tracing::info!(ecu = %ecu_id, count = arr.len(), "Found inline params");
                arr
            }
            None => {
                tracing::warn!(ecu = %ecu_id, "params is not an array: {:?}", p);
                return Ok(());
            }
        },
        None => {
            tracing::info!(ecu = %ecu_id, keys = ?ecu_config.as_table().map(|t| t.keys().collect::<Vec<_>>()), "No params section found");
            return Ok(());
        }
    };

    for param in params {
        // Parse DID hex value (required)
        let did_str = param
            .get("did")
            .and_then(|d| d.as_str())
            .ok_or_else(|| anyhow::anyhow!("Param missing 'did' field"))?;
        let did_u16 = parse_hex_u16(did_str)?;

        // Parse data type
        let data_type = param
            .get("data_type")
            .and_then(|t| t.as_str())
            .map(|s| match s {
                "uint8" => DataType::Uint8,
                "uint16" => DataType::Uint16,
                "uint32" => DataType::Uint32,
                "int8" => DataType::Int8,
                "int16" => DataType::Int16,
                "int32" => DataType::Int32,
                "float32" => DataType::Float32,
                "float64" => DataType::Float64,
                "string" => DataType::String,
                _ => DataType::Bytes,
            })
            .unwrap_or(DataType::Bytes);

        // Build DidDefinition
        let mut def = DidDefinition::scalar(data_type);

        // Set semantic ID
        if let Some(id) = param.get("id").and_then(|i| i.as_str()) {
            def.id = Some(id.to_string());
        }

        // Set display name
        if let Some(name) = param.get("name").and_then(|n| n.as_str()) {
            def.name = Some(name.to_string());
        }

        // Set unit
        if let Some(unit) = param.get("unit").and_then(|u| u.as_str()) {
            def.unit = Some(unit.to_string());
        }

        // Set scale/offset
        if let Some(scale) = param.get("scale").and_then(|s| s.as_float()) {
            def.scale = scale;
        }
        if let Some(offset) = param.get("offset").and_then(|o| o.as_float()) {
            def.offset = offset;
        }

        // Set byte length for string/bytes types
        if let Some(length) = param.get("byte_length").and_then(|l| l.as_integer()) {
            def.length = Some(length as usize);
        }

        // Set writable flag
        if let Some(writable) = param.get("writable").and_then(|w| w.as_bool()) {
            def.writable = writable;
        }

        // Set component_id so this DID is associated with this ECU
        def.component_id = Some(ecu_id.to_string());

        // Register in DidStore
        let param_id = param
            .get("id")
            .and_then(|i| i.as_str())
            .map(|s| s.to_string());
        tracing::info!(
            ecu = %ecu_id,
            did = format!("{:04X}", did_u16),
            id = ?param_id,
            "Registering inline param"
        );
        did_store.register(did_u16, def);
    }

    Ok(())
}

/// Parse a hex string like "0xF190" or "F190" to u16
fn parse_hex_u16(s: &str) -> anyhow::Result<u16> {
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(s, 16).map_err(|e| anyhow::anyhow!("Invalid hex '{}': {}", s, e))
}

/// Collect (tx_id, rx_id) CAN ID pairs from explicitly configured ECUs.
/// Used to skip already-configured ECUs during auto-discovery.
#[cfg(target_os = "linux")]
fn collect_configured_can_ids(config: &toml::Value) -> std::collections::HashSet<(u32, u32)> {
    let mut ids = std::collections::HashSet::new();

    if let Some(ecus) = config.get("ecu").and_then(|e| e.as_table()) {
        for (_ecu_id, ecu_config) in ecus {
            if let Some(transport) = ecu_config.get("transport") {
                if let Some(isotp) = transport.get("isotp") {
                    let tx = isotp
                        .get("tx_id")
                        .and_then(|t| t.as_str())
                        .and_then(|s| parse_hex_u32(s).ok());
                    let rx = isotp
                        .get("rx_id")
                        .and_then(|r| r.as_str())
                        .and_then(|s| parse_hex_u32(s).ok());

                    if let (Some(tx_id), Some(rx_id)) = (tx, rx) {
                        ids.insert((tx_id, rx_id));
                    }
                }
            }
        }
    }

    ids
}

#[cfg(target_os = "linux")]
fn parse_hex_u32(s: &str) -> anyhow::Result<u32> {
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(s, 16).map_err(|e| anyhow::anyhow!("Invalid hex '{}': {}", s, e))
}

/// Register identification DIDs discovered during CAN bus scan.
#[cfg(target_os = "linux")]
fn register_discovered_ecu_dids(
    ecu_id: &str,
    ecu: &sovd_uds::scanner::DiscoveredEcu,
    did_store: &DidStore,
) {
    use sovd_conv::{DataType, DidDefinition};

    let dids: &[(u16, &str, &str, &Option<String>)] = &[
        (0xF190, "vin", "VIN", &ecu.vin),
        (0xF187, "part_number", "Part Number", &ecu.part_number),
        (0xF18C, "serial_number", "Serial Number", &ecu.serial_number),
        (
            0xF195,
            "sw_version",
            "Software Version",
            &ecu.software_version,
        ),
    ];

    for &(did, key, label, value) in dids {
        if value.is_some() {
            let mut def = DidDefinition::scalar(DataType::String)
                .with_id(key)
                .with_name(label);
            def.component_id = Some(ecu_id.to_string());
            did_store.register(did, def);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_server_identification_present_and_absent() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();

        let present = dir.join(format!("sovdd-ident-present-{pid}.toml"));
        std::fs::write(
            &present,
            "[server]\nport = 9080\nidentification = \"hpc\"\n",
        )
        .unwrap();
        let absent = dir.join(format!("sovdd-ident-absent-{pid}.toml"));
        std::fs::write(&absent, "[server]\nport = 9080\n").unwrap();

        let got_present = load_server_identification(present.to_str().unwrap());
        let got_absent = load_server_identification(absent.to_str().unwrap());
        let _ = std::fs::remove_file(&present);
        let _ = std::fs::remove_file(&absent);

        assert_eq!(got_present.unwrap().as_deref(), Some("hpc"));
        assert_eq!(got_absent.unwrap(), None);
    }

    #[test]
    fn load_node_config_present_defaulted_and_absent() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let load = |name: &str, content: &str| {
            let path = dir.join(format!("sovdd-node-{name}-{pid}.toml"));
            std::fs::write(&path, content).unwrap();
            let got = load_node_config(path.to_str().unwrap());
            let _ = std::fs::remove_file(&path);
            got
        };

        let named = load(
            "named",
            "[server]\nport = 9080\n[server.node]\nid = \"hpc\"\nname = \"HPC\"\n",
        );
        assert_eq!(named.unwrap(), Some(NodeTopology::new("hpc", "HPC")));
        let unnamed = load("unnamed", "[server.node]\nid = \"hpc\"\n");
        assert_eq!(unnamed.unwrap(), Some(NodeTopology::new("hpc", "hpc")));
        let identified = load(
            "identified",
            "[server.node]\nid = \"hpc\"\nidentification = \"hpc-host-f88a13a329a72db1\"\n",
        );
        assert_eq!(
            identified.unwrap(),
            Some(NodeTopology::new("hpc", "hpc").with_identification("hpc-host-f88a13a329a72db1"))
        );
        assert_eq!(load("absent", "[server]\nport = 9080\n").unwrap(), None);
        assert!(load("no-id", "[server.node]\nname = \"HPC\"\n").is_err());
    }
}
