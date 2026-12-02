//! Path dialects: the one place that knows the SOVD tree prefixes.
//!
//! A server speaks one or both of two trees, and a client picks one with a [`Dialect`]:
//!
//! - `Dialect::Legacy` (the default): `/vehicle/v1`, flat. Every component is
//!   `/vehicle/v1/components/{id}`, the node-level resources are `/vehicle/v1/{status|updates|..}`.
//!   This is the tree every client spoke before dialects existed; its requests are unchanged.
//! - `Dialect::V1`: the ISO 17978-3 tree `/v1`. A server that presents a node (a node server,
//!   see SOVDd `ARCHITECTURE.md` §7.1) serves `/v1` hierarchically only, and the client then uses
//!   the node form for everything: a member is `/v1/components/{node}/subcomponents/{id}`, a
//!   node-level resource `/v1/components/{node}/{status|updates|operations|data}...`. A server
//!   without a node serves `/v1` flat: `/v1/components/{id}` and `/v1/{status|...}`. A client never
//!   uses the flat member paths on a node server.
//!
//! Which of the two `/v1` shapes applies is not a setting: [`SovdClient::with_dialect`] and
//! [`FlashClient::with_dialect`] discover the node once (`GET /v1/components`, then
//! `GET {item}/subcomponents`, see `SovdClient::discover_node`) and keep the result in the
//! client's [`Paths`]. A resolved `Paths` can be handed to further clients
//! ([`SovdClient::with_paths`], [`FlashConfigBuilder::paths`]) without discovering again.
//!
//! # Build features
//!
//! Each dialect is a Cargo feature, `dialect-legacy` and `dialect-v1`; both are in `default`.
//!
//! - Both (the default): everything above.
//! - `dialect-v1` only (`default-features = false, features = ["dialect-v1"]`): there is no
//!   `Dialect::Legacy` and no `Paths::legacy` (code naming them does not compile), the
//!   `/vehicle/v1` base is not in the binary, and no legacy-only behaviour (the legacy
//!   `ecu_reset` body) is left. [`Dialect::default`] and [`Paths::default`] are `/v1` flat, with no
//!   node resolved.
//! - `dialect-legacy` only: there is no `Dialect::V1`, no `Paths::v1`, no node form and no
//!   discovery: such a client cannot send a `/v1` request.
//! - Neither: the crate does not compile.
//!
//! Construction never sends a request. Every constructor (`SovdClient::new*`,
//! `SovdClient::with_bearer_token*`, `FlashConfig::builder`, the `FlashClient::for_sovd*`
//! shortcuts) starts from [`Paths::default`]: legacy when the build has it, else `/v1` flat. On a
//! node server a `/v1` client must resolve the node with `with_dialect(Dialect::V1)` (or be
//! handed resolved `Paths`), in a `dialect-v1`-only build exactly as in the default one.
//!
//! Cargo unifies features across a build: one dependent that keeps `sovd-client`'s default
//! features turns both dialects back on for the whole binary.
//!
//! [`SovdClient::with_dialect`]: crate::SovdClient::with_dialect
//! [`SovdClient::with_paths`]: crate::SovdClient::with_paths
//! [`FlashClient::with_dialect`]: crate::FlashClient::with_dialect
//! [`FlashConfigBuilder::paths`]: crate::flash::FlashConfigBuilder::paths

#[cfg(not(any(feature = "dialect-legacy", feature = "dialect-v1")))]
compile_error!(
    "sovd-client needs at least one dialect: enable `dialect-legacy` and/or `dialect-v1`"
);

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
#[cfg(feature = "dialect-v1")]
use url::Url;

#[cfg(feature = "dialect-v1")]
use crate::types::ComponentList;

/// Base of the legacy tree.
#[cfg(feature = "dialect-legacy")]
const LEGACY_BASE: &str = "/vehicle/v1";
/// Base of the ISO 17978-3 tree.
#[cfg(feature = "dialect-v1")]
const V1_BASE: &str = "/v1";

/// The dialect names this build accepts, for parse errors.
#[cfg(all(feature = "dialect-legacy", feature = "dialect-v1"))]
const EXPECTED: &str = "'legacy' or 'v1'";
#[cfg(all(feature = "dialect-legacy", not(feature = "dialect-v1")))]
const EXPECTED: &str = "'legacy'";
#[cfg(all(not(feature = "dialect-legacy"), feature = "dialect-v1"))]
const EXPECTED: &str = "'v1'";

/// The SOVD tree a client speaks (see the [module docs](self)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    /// `/vehicle/v1`, flat — the default. Only with the `dialect-legacy` feature.
    #[cfg(feature = "dialect-legacy")]
    #[default]
    Legacy,
    /// `/v1`, in the node form on a node server, flat otherwise. Only with the `dialect-v1`
    /// feature; the default in a build without `dialect-legacy`.
    #[cfg(feature = "dialect-v1")]
    #[cfg_attr(not(feature = "dialect-legacy"), default)]
    V1,
}

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            #[cfg(feature = "dialect-legacy")]
            Dialect::Legacy => "legacy",
            #[cfg(feature = "dialect-v1")]
            Dialect::V1 => "v1",
        })
    }
}

impl FromStr for Dialect {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            #[cfg(feature = "dialect-legacy")]
            "legacy" => Ok(Dialect::Legacy),
            #[cfg(feature = "dialect-v1")]
            "v1" => Ok(Dialect::V1),
            #[cfg(not(feature = "dialect-legacy"))]
            "legacy" => Err(format!(
                "this client is built without the 'legacy' dialect (expected {EXPECTED})"
            )),
            #[cfg(not(feature = "dialect-v1"))]
            "v1" => Err(format!(
                "this client is built without the 'v1' dialect (expected {EXPECTED})"
            )),
            other => Err(format!(
                "unknown SOVD dialect '{other}' (expected {EXPECTED})"
            )),
        }
    }
}

/// The resolved path map of one connection: a [`Dialect`] and, on `/v1`, the node the server
/// presents (if any). Every request path a client of this crate sends comes from here.
///
/// `rest` arguments are paths relative to the entity, starting with `/` (`"/status/restart"`,
/// `"/data/x-update-state"`, `"/operations/x-update-commit/executions"`), or empty.
///
/// [`Paths::default`] is the [`Dialect::default`] map: legacy, or `/v1` flat (no node) in a build
/// without `dialect-legacy`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paths {
    #[serde(default)]
    dialect: Dialect,
    #[cfg(feature = "dialect-v1")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<String>,
}

impl Paths {
    /// The legacy map (`/vehicle/v1`, flat) — the default. Only with `dialect-legacy`.
    #[cfg(feature = "dialect-legacy")]
    pub fn legacy() -> Self {
        Self::default()
    }

    /// The `/v1` map: `node` is the node the server presents (node form), `None` for a server
    /// without one (flat). Normally obtained by discovery (see the [module docs](self)). Only
    /// with `dialect-v1`.
    #[cfg(feature = "dialect-v1")]
    pub fn v1(node: Option<String>) -> Self {
        Self {
            dialect: Dialect::V1,
            node,
        }
    }

    /// The dialect of this map.
    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// The node on `/v1`, if the server presents one. Only with `dialect-v1`.
    #[cfg(feature = "dialect-v1")]
    pub fn node(&self) -> Option<&str> {
        self.node.as_deref()
    }

    /// Whether this map speaks `/v1`. The behaviour differences of the `/v1` tree are keyed on it.
    /// In a single-dialect build it is constant.
    pub fn is_v1(&self) -> bool {
        match self.dialect {
            #[cfg(feature = "dialect-legacy")]
            Dialect::Legacy => false,
            #[cfg(feature = "dialect-v1")]
            Dialect::V1 => true,
        }
    }

    /// The tree's base: `/vehicle/v1` or `/v1`.
    pub fn base(&self) -> &'static str {
        match self.dialect {
            #[cfg(feature = "dialect-legacy")]
            Dialect::Legacy => LEGACY_BASE,
            #[cfg(feature = "dialect-v1")]
            Dialect::V1 => V1_BASE,
        }
    }

    /// The listing of the server's components: `{base}/components`; on a node server the
    /// node's members, `/v1/components/{node}/subcomponents`.
    pub fn components(&self) -> String {
        #[cfg(feature = "dialect-v1")]
        if let Some(node) = &self.node {
            return format!("{V1_BASE}/components/{node}/subcomponents");
        }
        format!("{}/components", self.base())
    }

    /// Component `id`: `{base}/components/{id}`; on a node server
    /// `/v1/components/{node}/subcomponents/{id}`.
    pub fn member(&self, id: &str) -> String {
        format!("{}/{id}", self.components())
    }

    /// `rest` under component `id` (see [`member`](Self::member)).
    pub fn member_res(&self, id: &str, rest: &str) -> String {
        format!("{}{rest}", self.member(id))
    }

    /// A node-level resource: `{base}{rest}`; on a node server `/v1/components/{node}{rest}`.
    /// The node form serves `/status...` (e.g. `/status/restart`, `/status/x-boot-id`),
    /// `/updates...`, `/operations...` and `/data...` only.
    pub fn node_level(&self, rest: &str) -> String {
        #[cfg(feature = "dialect-v1")]
        if let Some(node) = &self.node {
            return format!("{V1_BASE}/components/{node}{rest}");
        }
        format!("{}{rest}", self.base())
    }

    /// Sub-entity `app` behind gateway `component`: `{member(component)}/apps/{app}`.
    pub fn app(&self, component: &str, app: &str) -> String {
        format!("{}/apps/{app}", self.member(component))
    }

    /// Whether this is the default (legacy) map, for `skip_serializing_if`.
    #[cfg(feature = "dialect-legacy")]
    pub(crate) fn is_legacy(&self) -> bool {
        *self == Self::legacy()
    }

    /// Whether this is the legacy map: never, in a build without `dialect-legacy` (so a
    /// serialized `/v1` map always names its dialect).
    #[cfg(not(feature = "dialect-legacy"))]
    pub(crate) fn is_legacy(&self) -> bool {
        false
    }
}

/// Why node discovery failed, before each client maps it into its own error type.
#[cfg(feature = "dialect-v1")]
#[derive(Debug)]
pub(crate) enum DiscoveryError {
    Http(reqwest::Error),
    Url(url::ParseError),
    Status { status: u16, message: String },
    Parse(String),
}

/// Discover the node a `/v1` server presents: `GET /v1/components`, then
///
/// - zero or several top-level components: a server without a node (flat), with no further
///   request — a node server lists exactly its node;
/// - exactly one component: it is the node only if its subcomponents resource exists, so
///   `GET {item.href}/subcomponents` decides: 2xx is the node (the body is not read: the
///   resource exists), 404 or 405 is flat (the resource does not exist). Any other status
///   (401, 403, 429, 5xx, ...) or a transport error decides nothing and is an error, as is a
///   failing listing: an undecided server is never taken for a flat one.
///
/// Independent of the item's `type`. `get` builds an authenticated GET for a URL.
#[cfg(feature = "dialect-v1")]
pub(crate) async fn discover_node(
    base_url: &Url,
    get: impl Fn(Url) -> reqwest::RequestBuilder,
) -> Result<Option<String>, DiscoveryError> {
    let listing = base_url
        .join(&format!("{V1_BASE}/components"))
        .map_err(DiscoveryError::Url)?;
    let response = get(listing).send().await.map_err(DiscoveryError::Http)?;
    let status = response.status();
    if !status.is_success() {
        return Err(DiscoveryError::Status {
            status: status.as_u16(),
            message: response.text().await.unwrap_or_default(),
        });
    }
    let list: ComponentList = response
        .json()
        .await
        .map_err(|e| DiscoveryError::Parse(e.to_string()))?;
    let [item] = list.items.as_slice() else {
        return Ok(None);
    };
    let href = item
        .href
        .clone()
        .unwrap_or_else(|| format!("{V1_BASE}/components/{}", item.id));
    let subcomponents = base_url
        .join(&format!("{}/subcomponents", href.trim_end_matches('/')))
        .map_err(DiscoveryError::Url)?;
    let response = get(subcomponents)
        .send()
        .await
        .map_err(DiscoveryError::Http)?;
    let status = response.status();
    if status.is_success() {
        return Ok(Some(item.id.clone()));
    }
    if matches!(status.as_u16(), 404 | 405) {
        return Ok(None);
    }
    Err(DiscoveryError::Status {
        status: status.as_u16(),
        message: response.text().await.unwrap_or_default(),
    })
}

#[cfg(feature = "dialect-v1")]
impl From<DiscoveryError> for crate::SovdClientError {
    fn from(e: DiscoveryError) -> Self {
        match e {
            DiscoveryError::Http(e) => Self::HttpError(e),
            DiscoveryError::Url(e) => Self::InvalidUrl(e),
            DiscoveryError::Status { status, message } => Self::server_error(status, message),
            DiscoveryError::Parse(m) => Self::ParseError(m),
        }
    }
}

#[cfg(feature = "dialect-v1")]
impl From<DiscoveryError> for crate::FlashError {
    fn from(e: DiscoveryError) -> Self {
        match e {
            DiscoveryError::Http(e) => Self::Http(e),
            DiscoveryError::Url(e) => Self::Url(e),
            DiscoveryError::Status { status, message } => Self::Server { status, message },
            DiscoveryError::Parse(m) => Self::Parse(m),
        }
    }
}

#[cfg(all(test, feature = "dialect-legacy", feature = "dialect-v1"))]
mod tests {
    use super::*;

    fn shapes() -> [Paths; 3] {
        [
            Paths::legacy(),
            Paths::v1(None),
            Paths::v1(Some("hpc".into())),
        ]
    }

    /// A path built from a map, and its legacy, v1-flat and v1-node result.
    type Row<'a> = (&'a dyn Fn(&Paths) -> String, [&'a str; 3]);

    fn check(rows: &[Row]) {
        for (build, expected) in rows {
            for (paths, want) in shapes().iter().zip(expected) {
                assert_eq!(build(paths), *want, "{paths:?}");
            }
        }
    }

    #[test]
    fn base_and_listing() {
        check(&[
            (&|p| p.base().to_string(), ["/vehicle/v1", "/v1", "/v1"]),
            (
                &|p| p.components(),
                [
                    "/vehicle/v1/components",
                    "/v1/components",
                    "/v1/components/hpc/subcomponents",
                ],
            ),
        ]);
    }

    #[test]
    fn member_resources() {
        check(&[
            (
                &|p| p.member("vm1"),
                [
                    "/vehicle/v1/components/vm1",
                    "/v1/components/vm1",
                    "/v1/components/hpc/subcomponents/vm1",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/status"),
                [
                    "/vehicle/v1/components/vm1/status",
                    "/v1/components/vm1/status",
                    "/v1/components/hpc/subcomponents/vm1/status",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/status/restart"),
                [
                    "/vehicle/v1/components/vm1/status/restart",
                    "/v1/components/vm1/status/restart",
                    "/v1/components/hpc/subcomponents/vm1/status/restart",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/data/x-ota-update-mode"),
                [
                    "/vehicle/v1/components/vm1/data/x-ota-update-mode",
                    "/v1/components/vm1/data/x-ota-update-mode",
                    "/v1/components/hpc/subcomponents/vm1/data/x-ota-update-mode",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/updates/u1/bulk-data/p1"),
                [
                    "/vehicle/v1/components/vm1/updates/u1/bulk-data/p1",
                    "/v1/components/vm1/updates/u1/bulk-data/p1",
                    "/v1/components/hpc/subcomponents/vm1/updates/u1/bulk-data/p1",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/updates/u1/execute"),
                [
                    "/vehicle/v1/components/vm1/updates/u1/execute",
                    "/v1/components/vm1/updates/u1/execute",
                    "/v1/components/hpc/subcomponents/vm1/updates/u1/execute",
                ],
            ),
            (
                &|p| p.member_res("vm1", "/x-ota-force-rollback"),
                [
                    "/vehicle/v1/components/vm1/x-ota-force-rollback",
                    "/v1/components/vm1/x-ota-force-rollback",
                    "/v1/components/hpc/subcomponents/vm1/x-ota-force-rollback",
                ],
            ),
            (
                &|p| p.member_res("hsm", "/x-ecu-id"),
                [
                    "/vehicle/v1/components/hsm/x-ecu-id",
                    "/v1/components/hsm/x-ecu-id",
                    "/v1/components/hpc/subcomponents/hsm/x-ecu-id",
                ],
            ),
            (
                &|p| p.member_res("hsm", "/operations/x-csr/executions"),
                [
                    "/vehicle/v1/components/hsm/operations/x-csr/executions",
                    "/v1/components/hsm/operations/x-csr/executions",
                    "/v1/components/hpc/subcomponents/hsm/operations/x-csr/executions",
                ],
            ),
            (
                &|p| p.member_res("ecu", "/cyclic-subscriptions/s1"),
                [
                    "/vehicle/v1/components/ecu/cyclic-subscriptions/s1",
                    "/v1/components/ecu/cyclic-subscriptions/s1",
                    "/v1/components/hpc/subcomponents/ecu/cyclic-subscriptions/s1",
                ],
            ),
        ]);
    }

    #[test]
    fn gateway_apps() {
        check(&[
            (
                &|p| p.app("uds_gw", "engine_ecu"),
                [
                    "/vehicle/v1/components/uds_gw/apps/engine_ecu",
                    "/v1/components/uds_gw/apps/engine_ecu",
                    "/v1/components/hpc/subcomponents/uds_gw/apps/engine_ecu",
                ],
            ),
            (
                &|p| format!("{}/updates", p.app("uds_gw", "engine_ecu")),
                [
                    "/vehicle/v1/components/uds_gw/apps/engine_ecu/updates",
                    "/v1/components/uds_gw/apps/engine_ecu/updates",
                    "/v1/components/hpc/subcomponents/uds_gw/apps/engine_ecu/updates",
                ],
            ),
        ]);
    }

    #[test]
    fn node_level_resources() {
        check(&[
            (
                &|p| p.node_level("/status"),
                [
                    "/vehicle/v1/status",
                    "/v1/status",
                    "/v1/components/hpc/status",
                ],
            ),
            (
                &|p| p.node_level("/status/restart"),
                [
                    "/vehicle/v1/status/restart",
                    "/v1/status/restart",
                    "/v1/components/hpc/status/restart",
                ],
            ),
            (
                &|p| p.node_level("/status/x-boot-id"),
                [
                    "/vehicle/v1/status/x-boot-id",
                    "/v1/status/x-boot-id",
                    // SOVDd's node form routes it to the embedder's `/v1/status/x-boot-id`.
                    "/v1/components/hpc/status/x-boot-id",
                ],
            ),
            (
                &|p| p.node_level("/updates"),
                [
                    "/vehicle/v1/updates",
                    "/v1/updates",
                    "/v1/components/hpc/updates",
                ],
            ),
            (
                &|p| p.node_level("/data/x-update-state"),
                [
                    "/vehicle/v1/data/x-update-state",
                    "/v1/data/x-update-state",
                    "/v1/components/hpc/data/x-update-state",
                ],
            ),
            (
                &|p| p.node_level("/operations/x-update-commit/executions"),
                [
                    "/vehicle/v1/operations/x-update-commit/executions",
                    "/v1/operations/x-update-commit/executions",
                    "/v1/components/hpc/operations/x-update-commit/executions",
                ],
            ),
            (
                &|p| p.node_level("/operations/factory-reset/executions"),
                [
                    "/vehicle/v1/operations/factory-reset/executions",
                    "/v1/operations/factory-reset/executions",
                    "/v1/components/hpc/operations/factory-reset/executions",
                ],
            ),
        ]);
    }

    #[test]
    fn dialect_names_round_trip() {
        assert_eq!(Dialect::default(), Dialect::Legacy);
        for d in [Dialect::Legacy, Dialect::V1] {
            assert_eq!(d.to_string().parse::<Dialect>().unwrap(), d);
        }
        assert_eq!("legacy".parse::<Dialect>().unwrap(), Dialect::Legacy);
        assert_eq!("v1".parse::<Dialect>().unwrap(), Dialect::V1);
        assert!("V1".parse::<Dialect>().is_err());
        assert!("auto".parse::<Dialect>().is_err());
    }

    #[test]
    fn accessors() {
        assert!(!Paths::legacy().is_v1());
        assert!(Paths::legacy().is_legacy());
        assert_eq!(Paths::legacy().dialect(), Dialect::Legacy);
        let node = Paths::v1(Some("hpc".into()));
        assert!(node.is_v1() && !node.is_legacy());
        assert_eq!(node.node(), Some("hpc"));
        assert_eq!(Paths::v1(None).node(), None);
    }
}
