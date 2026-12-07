//! Client→SOVDd authentication — JWT-bearer validation.
//!
//! SOVDd validates an incoming `Authorization: Bearer <JWT>` against a
//! configured set of trusted issuers (OIDC), or a static dev token, or
//! nothing (disabled). It **never issues tokens** and never talks to an
//! HSM — "online (cloud IdP)" vs "offline (workshop)" is purely *which
//! issuers* sit in the trusted set, not a code difference here.
//!
//! Conformance: ISO 17978-3 C-030 / C-032 (authentication). Per-client
//! authorization / resource filtering (C-031) builds on the
//! [`ClientContext`] injected here and lands in a follow-up increment.
//!
//! See `ARCHITECTURE.md` §13 and `tasks/sovdd-auth-slice.md`.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::http::{
    header::{AUTHORIZATION, WWW_AUTHENTICATE},
    HeaderValue, Method,
};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::error::{ApiError, INVALID_TOKEN_CHALLENGE};
use crate::state::AppState;
use crate::Tree;

// ---------------------------------------------------------------------------
// Configuration — deserialized from the `[server.auth]` TOML section.
// ---------------------------------------------------------------------------

/// Authentication configuration (`[server.auth]`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    /// Required when `mode = "static"`. Dev/CI only.
    #[serde(default)]
    pub static_token: Option<String>,
    /// Trusted OIDC issuers (`mode = "oidc"`). Multi-issuer from day one so
    /// the offline workshop-token issuer is purely additive later.
    #[serde(default)]
    pub issuers: Vec<IssuerConfig>,
    /// Permit serving authenticated requests over plain HTTP (no `[server.tls]`).
    /// Default false: the server refuses to start so bearer tokens never cross
    /// the wire in cleartext by accident. Set true only for loopback dev/CI.
    #[serde(default)]
    pub allow_insecure_transport: bool,
    /// `mode = "workshop-ca"`: path to the pinned workshop-CA cert bundle (PEM).
    #[serde(default)]
    pub ca_cert: Option<String>,
    /// `mode = "workshop-ca"`: this device's id — the expected token `aud`.
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// No authentication — the surface is open. Default, so dev/sim and the
    /// no-config demo (sovdd falling back to the repo's demo config,
    /// `config/sovd.toml`) keep working unchanged.
    #[default]
    Disabled,
    /// Single shared bearer token compared verbatim. Dev/CI only.
    Static,
    /// Validate JWTs against one or more OIDC issuers' JWKS.
    Oidc,
    /// Validate delegated-cert (`x5c`) JWTs against a pinned workshop CA — the
    /// offline/workshop path. Requires `ca_cert` + `device_id`.
    #[serde(rename = "workshop-ca")]
    WorkshopCa,
}

/// A trusted OIDC issuer.
#[derive(Clone, Debug, Deserialize)]
pub struct IssuerConfig {
    /// Issuer URL; its `/.well-known/openid-configuration` is fetched to
    /// discover the JWKS endpoint.
    pub issuer: String,
    /// Expected `aud` claim for tokens minted by this issuer.
    pub audience: String,
}

// ---------------------------------------------------------------------------
// Per-request identity — injected into request extensions, consumed by the
// C-031 scope-enforcement increment.
// ---------------------------------------------------------------------------

/// Validated caller identity attached to each authenticated request.
#[derive(Clone, Debug)]
pub struct ClientContext {
    pub subject: String,
    pub scopes: Vec<String>,
}

impl ClientContext {
    fn anonymous() -> Self {
        Self {
            subject: "anonymous".to_string(),
            scopes: Vec::new(),
        }
    }

    /// Per-component coarse authorization (C-031): the caller may access
    /// `component_id` iff a scope of `component:<id>` or `component:*` is
    /// present. Scope is at the top-level component granularity — sub-entities
    /// inherit their parent component's grant.
    pub fn can_access_component(&self, component_id: &str) -> bool {
        self.scopes.iter().any(|s| {
            s == "component:*"
                || s.strip_prefix("component:")
                    .is_some_and(|c| c == component_id)
        })
    }

    /// Server-admin authorization (`/admin/*` — mutates the shared DidStore,
    /// which changes how every component's data is parsed). Requires an explicit
    /// `admin:*` / `admin` scope; ordinary `component:*` access does NOT grant it.
    pub fn can_admin(&self) -> bool {
        self.scopes.iter().any(|s| s == "admin:*" || s == "admin")
    }
}

// ---------------------------------------------------------------------------
// The authorization seam — the injection point.
//
// SOVDd computes the capability a route requires and asks an injected
// `Authorizer` whether the bearer grants it. It ships this trait plus the
// built-in modes (the default `AuthContext` impl below) and nothing else: a
// deployment needing HSM-backed verification, issuer tiers, or token freshness
// injects its own `Authorizer` from the machine-manager layer. SOVDd never
// mints, never reaches an HSM, and verifies only via the built-in modes.
// See `docs/design/authorization.md` §4.
// ---------------------------------------------------------------------------

/// The capability a route requires — a small, code-canonical vocabulary. The
/// orchestrated-update verbs are included because that extension lives in this
/// API. Tokens carry capabilities as opaque scope strings; this enum is only
/// SOVDd's view of what its *own* routes need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    DataRead,
    DataWrite,
    OperationsExecute,
    ModesSet,
    UpdateTransfer,
    UpdateExecute,
    UpdateVerdict,
    ResetExecute,
    FactoryReset,
    /// Per-component administrative state (disable/enable) — enforced at the
    /// Operational tier downstream. The op itself is a vendor route in the
    /// machine-manager layer, so no SOVDd route maps here and
    /// [`route_capability`] never returns it; SOVDd owns only the vocabulary.
    /// Scope verb: `component-admin` — bare-hyphenated deliberately, because
    /// `component:admin` would collide with the `component:<id>` scope
    /// namespace that [`ClientContext::can_access_component`] treats as
    /// component access.
    ComponentAdmin,
    Admin,
    /// Read-only metadata / listings with no specific verb — component scope only.
    Read,
}

/// What the API knows about an incoming request, in spec/extension-generic
/// terms — handed to the injected [`Authorizer`].
pub struct AccessRequest<'a> {
    /// The full `Authorization` header value (`Bearer <token>`), if present.
    /// The authorizer parses it; the built-in one strips `Bearer ` internally.
    pub bearer: Option<&'a str>,
    pub method: &'a Method,
    pub path: &'a str,
    /// Top-level component the route addresses, if any.
    pub component: Option<&'a str>,
    /// The capability this route requires.
    pub capability: Capability,
}

/// Why an [`Authorizer`] denied a request (ISO 17978-3 §5.4.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// No bearer, or one that does not verify — surfaced as 401.
    Unauthenticated(String),
    /// A valid bearer whose scopes do not cover the addressed component or the
    /// required capability — surfaced as 403 on `/v1`, 401 on the legacy tree.
    Forbidden(String),
}

/// A bare reason is an authentication failure, so `?` on the `String`/`&str`
/// errors of token parsing and verification keeps working in authorizers.
impl From<String> for AuthError {
    fn from(reason: String) -> Self {
        AuthError::Unauthenticated(reason)
    }
}

impl From<&str> for AuthError {
    fn from(reason: &str) -> Self {
        AuthError::Unauthenticated(reason.to_string())
    }
}

/// The injected authorization decision point. SOVDd calls this once per
/// protected request; the implementation verifies the bearer and decides
/// whether it may perform `req.capability`, returning the caller identity or a
/// denial reason ([`AuthError`]).
#[async_trait]
pub trait Authorizer: Send + Sync {
    async fn authorize(&self, req: &AccessRequest<'_>) -> Result<ClientContext, AuthError>;

    /// True when the surface is unauthenticated — the middleware short-circuits
    /// before building an [`AccessRequest`]. Defaults to closed.
    fn is_open(&self) -> bool {
        false
    }
}

/// The capability a route requires. Coarse today: the built-in authorizer
/// enforces component/admin scope, not the verb — but the vocabulary is real so
/// an injected authorizer can enforce verb-level tiers (`docs/design/authorization.md` §5).
pub fn route_capability(method: &Method, path: &str) -> Capability {
    let is_get = method == Method::GET;
    // `/admin/*` is rooted (off every base); the rest is decided on the
    // base-relative path so `/v1` and `/vehicle/v1` resolve identically.
    let admin = path.starts_with("/admin/");
    let v1 = Tree::split_path(path).is_some_and(|(tree, _)| tree == Tree::V1);
    let path = api_relative(path);
    if admin {
        Capability::Admin
    } else if path.contains("/x-ota-commit")
        || path.contains("/x-ota-rollback")
        || path.contains("/x-update-commit")
        || path.contains("/x-update-rollback")
        || path.contains("/x-update-verdict")
    {
        Capability::UpdateVerdict
    } else if path.contains("/operations/x-ota-commit-trials")
        || path.contains("/operations/x-ota-rollback-trials")
    {
        // The INTEGRATOR's `x-ota-{commit,rollback}-trials` operations (the
        // embedder's node-verdict routes) ride this middleware in the merged
        // router, so their capability is decided here even though SOVDd serves
        // no such route.  Now that they share the `x-ota-` family, the arm
        // above already catches them on the shared prefix; this arm is kept
        // explicit so the integrator contract is stated, not inferred — and so
        // narrowing that prefix later can't silently downgrade these routes.
        Capability::UpdateVerdict
    } else if path.contains("/operations/x-update-execute") {
        // The embedder's node execute (docs/x-update.md, "Per node
        // (operations)") arms what a per-update `execute` arms, so it needs
        // what that needs, not the generic operations capability.
        Capability::UpdateExecute
    } else if path.contains("/operations/factory-reset") {
        Capability::FactoryReset
    } else if path.ends_with("/status/restart") || path.contains("/reset") {
        Capability::ResetExecute
    } else if path.contains("/updates") {
        // Reading an uploaded part back (`/v1` only) needs what uploading it
        // needs; the legacy tree has no such GET and decides as before.
        if is_get && !(v1 && path.contains("/bulk-data/")) {
            Capability::Read
        } else if path.ends_with("/execute") || path.ends_with("/automated") {
            Capability::UpdateExecute
        } else {
            Capability::UpdateTransfer
        }
    } else if path.contains("/operations") {
        if is_get {
            Capability::Read
        } else {
            Capability::OperationsExecute
        }
    } else if path.contains("/modes") {
        if is_get {
            Capability::Read
        } else {
            Capability::ModesSet
        }
    } else if path.contains("/data") {
        if is_get {
            Capability::DataRead
        } else {
            Capability::DataWrite
        }
    } else {
        Capability::Read
    }
}

// ---------------------------------------------------------------------------
// Runtime validator — built once at startup, shared via `AppState`.
// ---------------------------------------------------------------------------

/// Built once from [`AuthConfig`] and shared via [`AppState`].
pub struct AuthContext {
    validator: Validator,
}

enum Validator {
    Disabled,
    Static {
        token: String,
    },
    Oidc {
        manager: Arc<JwksManager>,
    },
    WorkshopCa {
        validator: crate::workshop_ca::WorkshopCaValidator,
    },
    /// Test-only: always authenticates, with a fixed scope set.
    #[cfg(test)]
    TestScoped {
        scopes: Vec<String>,
    },
}

impl Default for AuthContext {
    fn default() -> Self {
        Self {
            validator: Validator::Disabled,
        }
    }
}

impl AuthContext {
    /// A disabled context (open surface).
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Test-only: a context that authenticates any request with fixed scopes.
    #[cfg(test)]
    pub(crate) fn test_scoped(scopes: Vec<&str>) -> Self {
        Self {
            validator: Validator::TestScoped {
                scopes: scopes.into_iter().map(String::from).collect(),
            },
        }
    }

    /// True when the surface is unauthenticated.
    pub fn is_open(&self) -> bool {
        matches!(self.validator, Validator::Disabled)
    }

    /// Build from config. For OIDC this performs JWKS discovery for every
    /// issuer (network I/O) and spawns a background refresh task. `Err`
    /// carries a human-readable misconfiguration / unreachable-issuer reason.
    pub async fn from_config(cfg: AuthConfig) -> Result<Self, String> {
        let validator = match cfg.mode {
            AuthMode::Disabled => Validator::Disabled,
            AuthMode::Static => {
                let token = cfg
                    .static_token
                    .filter(|t| !t.is_empty())
                    .ok_or("auth.mode = \"static\" requires a non-empty auth.static_token")?;
                Validator::Static { token }
            }
            AuthMode::Oidc => {
                if cfg.issuers.is_empty() {
                    return Err(
                        "auth.mode = \"oidc\" requires at least one [[server.auth.issuers]]"
                            .to_string(),
                    );
                }
                let client = reqwest::Client::new();
                let mut providers = Vec::with_capacity(cfg.issuers.len());
                for issuer in cfg.issuers {
                    let (jwks_uri, jwks) = discover_jwks(&client, &issuer.issuer).await?;
                    tracing::info!(
                        issuer = %issuer.issuer,
                        keys = jwks.keys.len(),
                        "Loaded JWKS for trusted issuer"
                    );
                    providers.push(ProviderState {
                        issuer: issuer.issuer,
                        audience: issuer.audience,
                        jwks: RwLock::new(jwks),
                        jwks_uri,
                        client: client.clone(),
                    });
                }
                let manager = Arc::new(JwksManager { providers });
                spawn_jwks_refresh(manager.clone());
                Validator::Oidc { manager }
            }
            AuthMode::WorkshopCa => {
                let ca_path = cfg
                    .ca_cert
                    .filter(|p| !p.is_empty())
                    .ok_or("auth.mode = \"workshop-ca\" requires auth.ca_cert (PEM path)")?;
                let device_id = cfg
                    .device_id
                    .filter(|d| !d.is_empty())
                    .ok_or("auth.mode = \"workshop-ca\" requires auth.device_id")?;
                let ca_pem = std::fs::read_to_string(&ca_path)
                    .map_err(|e| format!("read auth.ca_cert {ca_path}: {e}"))?;
                let validator =
                    crate::workshop_ca::WorkshopCaValidator::from_pem(&ca_pem, &device_id)?;
                Validator::WorkshopCa { validator }
            }
        };
        Ok(Self { validator })
    }

    /// Validate the `Authorization` header value, returning the caller
    /// identity. `Err` carries a human-readable reason (surfaced as 401).
    pub async fn authenticate(&self, header: Option<&str>) -> Result<ClientContext, String> {
        match &self.validator {
            Validator::Disabled => Ok(ClientContext::anonymous()),
            Validator::Static { token } => {
                let raw = bearer(header)?;
                if raw == token {
                    Ok(ClientContext {
                        subject: "static".to_string(),
                        // A static dev token is full-access (components + admin) —
                        // there is no scope info to narrow it.
                        scopes: vec!["component:*".to_string(), "admin:*".to_string()],
                    })
                } else {
                    Err("invalid bearer token".to_string())
                }
            }
            Validator::Oidc { manager } => {
                let raw = bearer(header)?;
                let claims = manager.validate_token(raw).await?;
                Ok(ClientContext {
                    subject: claims.sub.clone(),
                    scopes: claims.into_scopes(),
                })
            }
            Validator::WorkshopCa { validator } => {
                let raw = bearer(header)?;
                let (subject, scopes) = validator.validate(raw)?;
                Ok(ClientContext { subject, scopes })
            }
            #[cfg(test)]
            Validator::TestScoped { scopes } => Ok(ClientContext {
                subject: "test".to_string(),
                scopes: scopes.clone(),
            }),
        }
    }
}

/// The built-in authorizer: the four configured modes
/// (disabled/static/oidc/workshop-ca) plus SOVDd's spec-level component/admin
/// scope check. This is what a standalone SOVDd uses with no HSM; embedders
/// inject their own [`Authorizer`].
#[async_trait]
impl Authorizer for AuthContext {
    async fn authorize(&self, req: &AccessRequest<'_>) -> Result<ClientContext, AuthError> {
        let ctx = self.authenticate(req.bearer).await?;
        // Spec-level authorization (C-030 / C-031): a component-addressed route
        // needs the matching `component:<id>` scope; the server-admin surface
        // needs an `admin` scope. Verb-level tiers are an injected-authorizer
        // concern, not the built-in one.
        if let Some(component_id) = req.component {
            if !ctx.can_access_component(component_id) {
                return Err(AuthError::Forbidden(format!(
                    "client not authorized for component '{component_id}'"
                )));
            }
        } else if req.capability == Capability::Admin && !ctx.can_admin() {
            return Err(AuthError::Forbidden(
                "client not authorized for /admin (requires an admin scope)".to_string(),
            ));
        }
        Ok(ctx)
    }

    fn is_open(&self) -> bool {
        matches!(self.validator, Validator::Disabled)
    }
}

/// Extract the raw token from an `Authorization: Bearer <token>` header value.
fn bearer(header: Option<&str>) -> Result<&str, String> {
    header
        .ok_or("missing Authorization header")?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "malformed Authorization header (expected \"Bearer <token>\")".to_string())
}

// ---------------------------------------------------------------------------
// JWKS management (OIDC) — lifted from SOVD-security-helper.
// ---------------------------------------------------------------------------

struct ProviderState {
    issuer: String,
    audience: String,
    jwks: RwLock<JwkSet>,
    jwks_uri: String,
    client: reqwest::Client,
}

struct JwksManager {
    providers: Vec<ProviderState>,
}

/// Claims SOVDd extracts. `aud`/`exp`/`iss` are *validated* by jsonwebtoken
/// (see [`JwksManager::validate_token`]); `sub` and the scope claim are read.
#[derive(Debug, Deserialize)]
struct Claims {
    sub: String,
    /// OAuth-style space-delimited scopes.
    #[serde(default)]
    scope: Option<String>,
    /// Alternative array form.
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

impl Claims {
    fn into_scopes(self) -> Vec<String> {
        if let Some(arr) = self.scopes {
            arr
        } else if let Some(s) = self.scope {
            s.split_whitespace().map(str::to_string).collect()
        } else {
            Vec::new()
        }
    }
}

/// Accepted JWT signature algorithms — asymmetric only (no symmetric `HS*`, so a
/// public verification key can never be misused as an HMAC secret). Pinned at the
/// app layer rather than trusting the token header's `alg` (alg-confusion defence).
const ASYMMETRIC_ALGS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

impl JwksManager {
    /// Validate a JWT against all trusted issuers: match `kid`, then verify
    /// signature, expiry, audience, and issuer.
    async fn validate_token(&self, raw: &str) -> Result<Claims, String> {
        let header = decode_header(raw).map_err(|e| format!("invalid JWT header: {e}"))?;
        let kid = header
            .kid
            .as_deref()
            .ok_or("JWT missing 'kid' header claim")?;

        for provider in &self.providers {
            let jwks = provider.jwks.read().await;
            let Some(jwk) = jwks.find(kid) else { continue };

            let key = DecodingKey::from_jwk(jwk)
                .map_err(|e| format!("failed to build decoding key from JWK: {e}"))?;
            // Pin accepted algorithms (asymmetric only) at the app layer instead
            // of trusting the token header's `alg` — defence-in-depth against
            // algorithm-confusion. Also enforce nbf (not-before).
            let mut validation = Validation::new(Algorithm::ES256);
            validation.algorithms = ASYMMETRIC_ALGS.to_vec();
            validation.set_audience(&[&provider.audience]);
            validation.set_issuer(&[&provider.issuer]);
            validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
            validation.validate_nbf = true;

            let data = decode::<Claims>(raw, &key, &validation)
                .map_err(|e| format!("JWT validation failed: {e}"))?;
            return Ok(data.claims);
        }

        Err(format!("no trusted issuer has a key for kid '{kid}'"))
    }
}

/// OIDC discovery document (only the field we need).
#[derive(Deserialize)]
struct OidcDiscovery {
    jwks_uri: String,
}

/// Fetch a provider's OIDC discovery document and its JWKS.
async fn discover_jwks(client: &reqwest::Client, issuer: &str) -> Result<(String, JwkSet), String> {
    let discovery_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let discovery: OidcDiscovery = client
        .get(&discovery_url)
        .send()
        .await
        .map_err(|e| format!("failed to fetch OIDC discovery from {discovery_url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("OIDC discovery {discovery_url} returned an error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("failed to parse OIDC discovery from {discovery_url}: {e}"))?;

    let jwks: JwkSet = client
        .get(&discovery.jwks_uri)
        .send()
        .await
        .map_err(|e| format!("failed to fetch JWKS from {}: {e}", discovery.jwks_uri))?
        .error_for_status()
        .map_err(|e| {
            format!(
                "JWKS endpoint {} returned an error: {e}",
                discovery.jwks_uri
            )
        })?
        .json()
        .await
        .map_err(|e| format!("failed to parse JWKS from {}: {e}", discovery.jwks_uri))?;

    Ok((discovery.jwks_uri, jwks))
}

/// Refresh every provider's JWKS hourly so issuer key rotation is picked up.
fn spawn_jwks_refresh(manager: Arc<JwksManager>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
        interval.tick().await; // skip the immediate first tick (fetched at startup)
        loop {
            interval.tick().await;
            for provider in &manager.providers {
                match provider.client.get(&provider.jwks_uri).send().await {
                    Ok(resp) => match resp.json::<JwkSet>().await {
                        Ok(new_jwks) => {
                            let count = new_jwks.keys.len();
                            *provider.jwks.write().await = new_jwks;
                            tracing::debug!(issuer = %provider.issuer, keys = count, "refreshed JWKS");
                        }
                        Err(e) => tracing::warn!(
                            issuer = %provider.issuer, error = %e,
                            "failed to parse refreshed JWKS"
                        ),
                    },
                    Err(e) => tracing::warn!(
                        issuer = %provider.issuer, error = %e,
                        "failed to fetch refreshed JWKS"
                    ),
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Middleware.
// ---------------------------------------------------------------------------

/// Axum middleware that enforces JWT-bearer auth on protected routes.
///
/// CORS preflight and public resources (health, version-info, capability
/// docs, `.well-known/*`) pass through unauthenticated, per ISO 17978-3
/// §5.4.4. On success the validated [`ClientContext`] is inserted into the
/// request extensions for downstream handlers (C-031). A no-op when auth is
/// disabled.
pub async fn require_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let auth = state.auth();
    if auth.is_open() || req.method() == Method::OPTIONS || is_public_path(req.uri().path()) {
        return Ok(next.run(req).await);
    }

    // Own header/path/method so the immutable borrow of `req` ends before we
    // mutate its extensions below.
    let header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let path = req.uri().path().to_owned();
    let method = req.method().clone();

    // SOVDd contributes the spec-level facts — the component the route addresses
    // and the capability it requires — and the injected authorizer decides. The
    // built-in authorizer enforces component/admin scope (C-030/C-031); verb-level
    // tiers are an injected-authorizer concern. See `docs/design/authorization.md` §4.
    let access = AccessRequest {
        bearer: header.as_deref(),
        method: &method,
        path: &path,
        // The node's document and subcomponents listing are scope-checked in
        // their handlers, like the components collection (see `crate::topology`).
        component: component_in_path(&path)
            .filter(|_| !state.node().is_some_and(|node| node.is_own_path(&path))),
        capability: route_capability(&method, &path),
    };
    // §5.4.4: a valid token lacking the scope is 403 on `/v1`; the legacy
    // tree keeps its historical 401.
    let ctx = match auth.authorize(&access).await {
        Ok(ctx) => ctx,
        Err(AuthError::Forbidden(msg))
            if matches!(Tree::split_path(&path), Some((Tree::V1, _))) =>
        {
            return Err(ApiError::Forbidden(msg))
        }
        Err(AuthError::Forbidden(msg)) => return Err(ApiError::Unauthorized(msg)),
        // RFC 6750 §3.1: a presented token that failed verification is
        // `invalid_token`; the plain challenge comes with every 401.
        Err(AuthError::Unauthenticated(msg)) if header.is_some() => {
            let mut resp = ApiError::Unauthorized(msg).into_response();
            resp.headers_mut().insert(
                WWW_AUTHENTICATE,
                HeaderValue::from_static(INVALID_TOKEN_CHALLENGE),
            );
            return Ok(resp);
        }
        Err(AuthError::Unauthenticated(msg)) => return Err(ApiError::Unauthorized(msg)),
    };

    req.extensions_mut().insert(ctx);
    Ok(next.run(req).await)
}

/// `path` relative to its API base (`/v1` or `/vehicle/v1`, see
/// [`Tree::split_path`]); paths under neither base are returned unchanged.
/// Every auth decision is made on this, so it is identical under both bases.
fn api_relative(path: &str) -> &str {
    Tree::split_path(path).map_or(path, |(_, rest)| rest)
}

/// Resources reachable without authentication (ISO 17978-3 §5.4.4): health,
/// version-info, `.well-known/*`, and the global + scoped capability docs
/// (`{base}/docs`, `{base}/{entity}/docs`).
fn is_public_path(path: &str) -> bool {
    matches!(path, "/health" | "/version-info")
        || path.starts_with("/.well-known/")
        || api_relative(path).ends_with("/docs")
}

/// The top-level component id addressed by `path`, if any
/// (`{base}/components/{id}[/...]`). `None` for the collection itself
/// (`{base}/components`) and non-component paths — the collection is
/// scope-filtered in its handler instead (C-031 non-leakage).
fn component_in_path(path: &str) -> Option<&str> {
    let (_, rest) = Tree::split_path(path)?;
    let rest = rest.strip_prefix("/components/")?;
    let id = rest.split('/').next().unwrap_or("");
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_allows_without_token() {
        let ctx = AuthContext::disabled();
        assert!(ctx.is_open());
        assert!(ctx.authenticate(None).await.is_ok());
    }

    #[tokio::test]
    async fn static_token_accept_and_reject() {
        let ctx = AuthContext::from_config(AuthConfig {
            mode: AuthMode::Static,
            static_token: Some("s3cret".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!ctx.is_open());
        let granted = ctx.authenticate(Some("Bearer s3cret")).await.unwrap();
        assert!(granted.can_access_component("any_component")); // static = full access
        assert!(granted.can_admin()); // ...including the /admin surface
        assert!(ctx.authenticate(Some("Bearer nope")).await.is_err());
        assert!(ctx.authenticate(None).await.is_err());
        assert!(ctx.authenticate(Some("Basic s3cret")).await.is_err());
    }

    #[tokio::test]
    async fn static_mode_requires_a_token() {
        let err = AuthContext::from_config(AuthConfig {
            mode: AuthMode::Static,
            static_token: None,
            ..Default::default()
        })
        .await
        .err()
        .unwrap();
        assert!(err.contains("static_token"), "got: {err}");
    }

    #[tokio::test]
    async fn oidc_mode_requires_an_issuer() {
        let err = AuthContext::from_config(AuthConfig {
            mode: AuthMode::Oidc,
            static_token: None,
            ..Default::default()
        })
        .await
        .err()
        .unwrap();
        assert!(err.contains("issuers"), "got: {err}");
    }

    #[test]
    fn public_paths_recognized() {
        assert!(is_public_path("/health"));
        assert!(is_public_path("/version-info"));
        assert!(is_public_path("/.well-known/sovd-extensions"));
        for tree in Tree::ALL {
            let b = tree.base();
            assert!(is_public_path(&format!("{b}/docs")), "{b}");
            assert!(
                is_public_path(&format!("{b}/components/engine_ecu/docs")),
                "{b}"
            );
            assert!(
                !is_public_path(&format!("{b}/components/engine_ecu/data/rpm")),
                "{b}"
            );
            assert!(!is_public_path(&format!("{b}/components")), "{b}");
        }
    }

    #[test]
    fn component_in_path_under_every_base() {
        for tree in Tree::ALL {
            let b = tree.base();
            assert_eq!(component_in_path(&format!("{b}/components/x")), Some("x"));
            assert_eq!(
                component_in_path(&format!("{b}/components/x/data/y")),
                Some("x"),
                "{b}"
            );
            assert_eq!(component_in_path(&format!("{b}/components")), None, "{b}");
            assert_eq!(component_in_path(&format!("{b}/components/")), None, "{b}");
            assert_eq!(component_in_path(&format!("{b}/docs")), None, "{b}");
        }
        // Paths under neither base address no component.
        assert_eq!(component_in_path("/components/x"), None);
        assert_eq!(component_in_path("/v1components/x"), None);
        assert_eq!(component_in_path("/admin/definitions"), None);
    }

    #[test]
    fn split_path_matches_the_v1_base_segment() {
        assert_eq!(
            Tree::split_path("/v1/components"),
            Some((Tree::V1, "/components"))
        );
        assert_eq!(Tree::split_path("/v1"), None);
        assert_eq!(Tree::split_path("/v1x/components"), None);
        assert_eq!(Tree::split_path("/vehicle/v2/components"), None);
        assert_eq!(Tree::split_path("/health"), None);
    }

    #[cfg(feature = "legacy-tree")]
    #[test]
    fn split_path_matches_whole_base_segments() {
        assert_eq!(
            Tree::split_path("/v1/components"),
            Some((Tree::V1, "/components"))
        );
        assert_eq!(
            Tree::split_path("/vehicle/v1/components"),
            Some((Tree::Legacy, "/components"))
        );
        assert_eq!(Tree::split_path("/v1"), None);
        assert_eq!(Tree::split_path("/v1x/components"), None);
        assert_eq!(Tree::split_path("/vehicle/v2/components"), None);
        assert_eq!(Tree::split_path("/health"), None);
    }

    #[test]
    fn destructive_trial_verdicts_map_to_update_verdict() {
        // Security-load-bearing: an embedder (the node manager) enforces the entity-root
        // x-ota-{commit,rollback}-trials routes by applying require_auth, which
        // gates on this capability. They must resolve to UpdateVerdict — NOT Read
        // (the `/operations` GET case) and NOT ResetExecute (no `/reset` substring).
        let post = Method::POST;
        for tree in Tree::ALL {
            let b = tree.base();
            assert_eq!(
                route_capability(
                    &post,
                    &format!("{b}/operations/x-ota-commit-trials/executions")
                ),
                Capability::UpdateVerdict
            );
            assert_eq!(
                route_capability(
                    &post,
                    &format!("{b}/operations/x-ota-rollback-trials/executions")
                ),
                Capability::UpdateVerdict
            );
            // The x-update aliases of the node verdicts (served by the embedder).
            for op in ["x-update-commit", "x-update-rollback"] {
                assert_eq!(
                    route_capability(&post, &format!("{b}/operations/{op}/executions")),
                    Capability::UpdateVerdict
                );
            }
            // The node execute (served by the embedder) needs what a per-update
            // execute needs.
            assert_eq!(
                route_capability(
                    &post,
                    &format!("{b}/operations/x-update-execute/executions")
                ),
                Capability::UpdateExecute
            );
            // The retired single verdict verb, still served by machine managers
            // during the alias period.
            assert_eq!(
                route_capability(
                    &post,
                    &format!("{b}/operations/x-update-verdict/executions")
                ),
                Capability::UpdateVerdict
            );
            // The trials branch wins over the generic /operations branch even on GET.
            assert_eq!(
                route_capability(
                    &Method::GET,
                    &format!("{b}/operations/x-ota-commit-trials/executions")
                ),
                Capability::UpdateVerdict
            );
        }
    }

    #[test]
    fn orchestrated_verdict_verbs_map_to_update_verdict() {
        // The `/updates` orchestration verbs (`x-ota-` family, C-026) must
        // resolve to UpdateVerdict, not the generic `/updates` capabilities.
        let put = Method::PUT;
        for tree in Tree::ALL {
            let b = tree.base();
            assert_eq!(
                route_capability(
                    &put,
                    &format!("{b}/components/dev1/updates/u1/x-ota-commit")
                ),
                Capability::UpdateVerdict
            );
            assert_eq!(
                route_capability(
                    &put,
                    &format!("{b}/components/dev1/updates/u1/x-ota-rollback")
                ),
                Capability::UpdateVerdict
            );
            for verb in ["x-update-commit", "x-update-rollback"] {
                assert_eq!(
                    route_capability(&put, &format!("{b}/components/dev1/updates/u1/{verb}")),
                    Capability::UpdateVerdict,
                    "{verb}"
                );
            }
            // force-rollback is deliberately absent from the verdict branch and
            // falls through to the catch-all — unchanged by the rename.
            assert_eq!(
                route_capability(&put, &format!("{b}/components/dev1/x-ota-force-rollback")),
                Capability::Read
            );
        }
    }

    /// A node-level data read or listing needs what a component's does, and
    /// addresses no component (its handler scope-checks it as the node).
    #[test]
    fn node_level_data_maps_to_data_read() {
        let get = Method::GET;
        assert_eq!(
            route_capability(&get, "/v1/components/a/data/x"),
            Capability::DataRead
        );
        for path in ["/v1/data", "/v1/data/x"] {
            assert_eq!(route_capability(&get, path), Capability::DataRead, "{path}");
            assert_eq!(component_in_path(path), None, "{path}");
            assert!(!is_public_path(path), "{path}");
        }
    }

    /// The security property: for every base-relative path, the auth decision
    /// (public / capability / component) is the same under both bases.
    #[cfg(feature = "legacy-tree")]
    #[test]
    fn auth_decision_identical_under_both_bases() {
        let rels = [
            "/docs",
            "/components",
            "/components/a",
            "/components/a/docs",
            "/components/a/data/rpm",
            "/components/a/faults",
            "/components/a/operations/op/executions",
            "/components/a/modes/session",
            "/components/a/updates/u1/execute",
            "/components/a/updates/u1/bulk-data/p1",
            "/components/a/status/restart",
            "/components/a/apps/b/data/x",
            "/admin/definitions",
        ];
        let methods = [Method::GET, Method::PUT, Method::POST, Method::DELETE];
        for rel in rels {
            let [v1, legacy] = Tree::ALL.map(|t| format!("{}{rel}", t.base()));
            assert_eq!(is_public_path(&v1), is_public_path(&legacy), "{rel}");
            assert_eq!(component_in_path(&v1), component_in_path(&legacy), "{rel}");
            for m in &methods {
                // The part read-back is served on `/v1` only (UpdateTransfer);
                // the legacy tree has no such route and keeps its old decision.
                if m == Method::GET && rel.contains("/bulk-data/") {
                    assert_eq!(route_capability(m, &v1), Capability::UpdateTransfer);
                    assert_eq!(route_capability(m, &legacy), Capability::Read);
                    continue;
                }
                assert_eq!(
                    route_capability(m, &v1),
                    route_capability(m, &legacy),
                    "{m} {rel}"
                );
            }
        }
    }

    #[test]
    fn bearer_parsing() {
        assert_eq!(bearer(Some("Bearer abc")).unwrap(), "abc");
        assert_eq!(bearer(Some("Bearer  abc  ")).unwrap(), "abc");
        assert!(bearer(None).is_err());
        assert!(bearer(Some("abc")).is_err());
        assert!(bearer(Some("Bearer ")).is_err());
    }

    #[test]
    fn scopes_from_claims() {
        let c = Claims {
            sub: "s".into(),
            scope: Some("read write admin".into()),
            scopes: None,
        };
        assert_eq!(c.into_scopes(), vec!["read", "write", "admin"]);

        let c = Claims {
            sub: "s".into(),
            scope: None,
            scopes: Some(vec!["x".into()]),
        };
        assert_eq!(c.into_scopes(), vec!["x"]);

        let c = Claims {
            sub: "s".into(),
            scope: None,
            scopes: None,
        };
        assert!(c.into_scopes().is_empty());
    }

    #[test]
    fn component_scope_checks() {
        let ctx = ClientContext {
            subject: "x".into(),
            scopes: vec!["component:engine_ecu".into(), "component:trans".into()],
        };
        assert!(ctx.can_access_component("engine_ecu"));
        assert!(ctx.can_access_component("trans"));
        assert!(!ctx.can_access_component("body"));

        let all = ClientContext {
            subject: "x".into(),
            scopes: vec!["component:*".into()],
        };
        assert!(all.can_access_component("anything"));

        let none = ClientContext {
            subject: "x".into(),
            scopes: Vec::new(),
        };
        assert!(!none.can_access_component("engine_ecu"));
    }

    #[test]
    fn admin_scope_required_and_distinct_from_component() {
        let comp = ClientContext {
            subject: "x".into(),
            scopes: vec!["component:*".into()],
        };
        assert!(!comp.can_admin(), "component:* must NOT grant admin");

        let adm = ClientContext {
            subject: "x".into(),
            scopes: vec!["admin:*".into()],
        };
        assert!(adm.can_admin());
        assert!(
            !adm.can_access_component("engine_ecu"),
            "admin:* is not component access"
        );
    }

    #[test]
    fn component_admin_verb_is_not_a_component_scope() {
        // Security-load-bearing namespace pin: `ComponentAdmin`'s scope verb is
        // bare-hyphenated (`component-admin`) deliberately — a colon form
        // (`component:admin`) would fall into the `component:<id>` namespace
        // and read as access to a component named "admin".
        let verb = ClientContext {
            subject: "x".into(),
            scopes: vec!["component-admin".into()],
        };
        assert!(
            !verb.can_access_component("admin"),
            "`component-admin` is a capability verb, not component access"
        );
        assert!(
            !verb.can_admin(),
            "`component-admin` is not the server-admin scope either"
        );

        // The collision the hyphen avoids: `component:admin` IS component
        // access — to a component whose id is "admin".
        let colliding = ClientContext {
            subject: "x".into(),
            scopes: vec!["component:admin".into()],
        };
        assert!(colliding.can_access_component("admin"));
    }

    #[test]
    fn component_in_path_extraction() {
        for tree in Tree::ALL {
            let b = tree.base();
            assert_eq!(
                component_in_path(&format!("{b}/components/engine_ecu")),
                Some("engine_ecu"),
                "{b}"
            );
            assert_eq!(
                component_in_path(&format!("{b}/components/engine_ecu/data/rpm")),
                Some("engine_ecu"),
                "{b}"
            );
            assert_eq!(
                component_in_path(&format!("{b}/components/gw/apps/child/data")),
                Some("gw"),
                "{b}"
            );
            assert_eq!(component_in_path(&format!("{b}/components")), None, "{b}");
            assert_eq!(component_in_path(&format!("{b}/components/")), None, "{b}");
        }
        assert_eq!(component_in_path("/admin/definitions"), None);
        assert_eq!(component_in_path("/health"), None);
    }

    // --- router-level enforcement + enumeration filtering (C-031) ---

    struct MockBackend {
        info: sovd_core::EntityInfo,
        caps: sovd_core::Capabilities,
    }

    #[async_trait::async_trait]
    impl sovd_core::DiagnosticBackend for MockBackend {
        fn entity_info(&self) -> &sovd_core::EntityInfo {
            &self.info
        }
        fn capabilities(&self) -> &sovd_core::Capabilities {
            &self.caps
        }
        // The remaining required methods are never exercised by these tests
        // (only entity_info/capabilities are touched by list/get handlers).
        async fn list_parameters(&self) -> sovd_core::BackendResult<Vec<sovd_core::ParameterInfo>> {
            Err(sovd_core::BackendError::NotSupported("mock".to_string()))
        }
        async fn read_data(
            &self,
            _param_ids: &[String],
        ) -> sovd_core::BackendResult<Vec<sovd_core::DataValue>> {
            Err(sovd_core::BackendError::NotSupported("mock".to_string()))
        }
        async fn get_faults(
            &self,
            _filter: Option<&sovd_core::FaultFilter>,
        ) -> sovd_core::BackendResult<sovd_core::FaultsResult> {
            Err(sovd_core::BackendError::NotSupported("mock".to_string()))
        }
        async fn list_operations(&self) -> sovd_core::BackendResult<Vec<sovd_core::OperationInfo>> {
            Err(sovd_core::BackendError::NotSupported("mock".to_string()))
        }
        async fn start_operation(
            &self,
            _op_id: &str,
            _params: &[u8],
        ) -> sovd_core::BackendResult<sovd_core::OperationExecution> {
            Err(sovd_core::BackendError::NotSupported("mock".to_string()))
        }
    }

    fn mock(id: &str) -> std::sync::Arc<dyn sovd_core::DiagnosticBackend> {
        std::sync::Arc::new(MockBackend {
            info: sovd_core::EntityInfo {
                id: id.to_string(),
                name: id.to_string(),
                entity_type: "ecu".to_string(),
                description: None,
                href: format!("/vehicle/v1/components/{id}"),
                status: None,
            },
            caps: sovd_core::Capabilities::uds_ecu(),
        })
    }

    #[tokio::test]
    async fn scope_enforcement_and_filtering_e2e() {
        use crate::AppState;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use std::sync::Arc;
        use tower::ServiceExt;

        let mut backends = std::collections::HashMap::new();
        backends.insert("engine_ecu".to_string(), mock("engine_ecu"));
        backends.insert("body_ecu".to_string(), mock("body_ecu"));

        let auth = Arc::new(AuthContext::test_scoped(vec!["component:engine_ecu"]));
        let app = crate::create_router(AppState::new(backends).with_auth(auth));

        for tree in Tree::ALL {
            eprintln!("tree: {tree:?}");
            // in-scope component → 200
            let r = app
                .clone()
                .oneshot(
                    Request::get(format!("{}/components/engine_ecu", tree.base()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "in-scope component reachable");

            // out-of-scope component → 403 on `/v1`, 401 on the legacy tree
            let r = app
                .clone()
                .oneshot(
                    Request::get(format!("{}/components/body_ecu", tree.base()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                match tree {
                    Tree::V1 => StatusCode::FORBIDDEN,
                    #[cfg(feature = "legacy-tree")]
                    Tree::Legacy => StatusCode::UNAUTHORIZED,
                },
                "{tree:?}: out-of-scope component denied"
            );

            // enumeration filtered to in-scope only (C-031 non-leakage)
            let r = app
                .clone()
                .oneshot(
                    Request::get(format!("{}/components", tree.base()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let items = json["items"].as_array().unwrap();
            assert_eq!(
                items.len(),
                1,
                "listing must not leak out-of-scope components"
            );
            assert_eq!(items[0]["id"], "engine_ecu");
        }

        // public path → 200 without auth
        let r = app
            .clone()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // (The bus-discovery `POST /vehicle/v1/discovery` endpoint was
        // removed for C-025 — it was not a SOVD entity resource. C-031
        // non-leakage is now exercised solely through the `/components`
        // enumeration filter asserted above.)

        // P0 fix: /admin requires an admin scope — a component-only token is denied.
        let r = app
            .oneshot(
                Request::get("/admin/definitions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::UNAUTHORIZED,
            "/admin needs an admin scope"
        );

        // ...and an admin-scoped token reaches it.
        let mut admin_backends = std::collections::HashMap::new();
        admin_backends.insert("engine_ecu".to_string(), mock("engine_ecu"));
        let admin_app = crate::create_router(
            AppState::new(admin_backends)
                .with_auth(Arc::new(AuthContext::test_scoped(vec!["admin:*"]))),
        );
        let r = admin_app
            .oneshot(
                Request::get("/admin/definitions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "admin scope reaches /admin");
    }
}
