//! In-process operator handlers — used by the CLI subcommands and reused
//! by the loopback HTTP API.
//!
//! These functions are intentionally synchronous (file I/O + lock-protected
//! in-memory state) where possible, with `async` only where they reach into
//! tokio-aware structures.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use portunus_auth::{AuthError, Authenticator, ProvisionedClient};
use portunus_core::{
    ClientId, ClientName, ClientNameError, Hostname, HostnameError, PortRange, PortRangeError,
    RequestId, RuleId, Target, TargetError,
};
use portunus_proto::v1::{
    ActivationOutcome, Protocol as ProtoProto, Rule as ProtoRule, RuleAction, RuleUpdate,
    ServerMessage, server_message,
};
use thiserror::Error;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::operator::ClientView;
use crate::rules::{Protocol, Rule, RuleStoreError};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::enrollment_store::{
    ClientEnrollmentStore, CreateEnrollment, CreateEnrollmentError, EnrollmentTarget,
};

#[derive(Debug, Error)]
pub enum OperatorError {
    #[error("invalid_name: {0}")]
    InvalidName(#[from] ClientNameError),
    #[error("client_already_exists: {0}")]
    ClientAlreadyExists(ClientName),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("auth: {0}")]
    Auth(#[from] AuthError),
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("client_not_connected: {0}")]
    ClientNotConnected(ClientName),
    /// Client mutation invoked with a name that has
    /// no row in `client_tokens`. Maps to HTTP 404 / exit 8 (shares the
    /// generic `not_found` family with `RuleNotFound`).
    #[error("client_not_found: {0}")]
    ClientNotFound(ClientName),
    /// Client mutation addressed by a `client_id` (ULID) that has no row
    /// in `client_tokens` — used by the id-keyed operator surface
    /// (015-client-stable-id, US3). Maps to HTTP 404 / exit 8.
    #[error("client_not_found: {0}")]
    ClientIdNotFound(ClientId),
    /// A client_id path/arg that is not a parseable ULID. Maps to HTTP
    /// 404 (an unknown id is indistinguishable from a malformed one to
    /// the caller) / exit 8.
    #[error("client_not_found: invalid client id")]
    ClientIdInvalid,
    /// `client-delete` invoked against a still-active row. Operators
    /// must `revoke` first so the data-plane disconnect runs before the
    /// name vanishes. Maps to HTTP 409 / exit 5 (conflict family).
    #[error("client_not_revoked: {0}")]
    ClientNotRevoked(ClientName),
    /// Display includes the offending port when known so operator
    /// tooling (and the HTTP `error.message` body) can pinpoint the
    /// collision (US4 / 002-port-range-forward T053). The bare
    /// `port_in_use` form is preserved for v0.1.0 callers that didn't
    /// surface a port.
    #[error("{}", format_port_in_use(*offending_port))]
    PortInUse { offending_port: Option<u16> },
    #[error("activation_failed: {0}")]
    ActivationFailed(String),
    #[error("ack_timeout")]
    AckTimeout,
    #[error("rule_not_found")]
    RuleNotFound,
    #[error("invalid_protocol: {0}")]
    InvalidProtocol(String),
    #[error("invalid_target: {0}")]
    InvalidTarget(String),
    /// `target_host` failed `portunus_core::Target::parse` (FR-001 /
    /// 003-domain-name-forward). The `code` field carries the
    /// `operator-api.md`-frozen subcategory string so the HTTP layer
    /// and CLI exit-mapper can route on it without reparsing the
    /// message.
    #[error("{code}: {message}")]
    InvalidTargetHost { code: &'static str, message: String },
    #[error("invalid_client_address: {0}")]
    InvalidClientAddress(String),
    #[error(
        "invalid_enrollment_ttl: {0} seconds out of range (1..={})",
        MAX_ENROLLMENT_TTL_SECS
    )]
    InvalidEnrollmentTtl(u64),
    /// Range size > server-configured cap (FR-008, 002-port-range-forward).
    #[error("exceeds_cap: requested={requested} cap={cap}")]
    ExceedsCap { requested: u32, cap: u32 },
    /// Range structurally invalid (inverted, length mismatch, etc.).
    /// HTTP maps this to 400 with code `range_inverted` or
    /// `mismatched_range`; CLI maps to exit `3`.
    #[error("range_invalid: {0}")]
    RangeInvalid(String),
    /// 004-udp-forward T017: target client never declared support for
    /// the requested protocol in its `Hello.supported_protocols`.
    /// Maps to HTTP 422 / exit 3 with code `unsupported_protocol`
    /// (see `contracts/operator-api.md`).
    #[error("unsupported_protocol: client {client_name} does not support protocol {protocol}")]
    UnsupportedProtocol {
        client_name: ClientName,
        protocol: &'static str,
    },
    /// 005-multi-user-rbac: authorisation rejection. Maps to HTTP
    /// 401/403/422/etc. per the variant; CLI exit per the table in
    /// `contracts/operator-api.md` § "CLI Exit Codes".
    #[error("rbac: {0}")]
    Rbac(portunus_auth::RbacError),

    // ---- 007-multi-target-failover ----
    //
    /// Operator submitted BOTH `target_host`/`target_port` AND
    /// `targets[]`. Maps to 400 / `rule_shape_conflict` (FR-004).
    #[error(
        "rule_shape_conflict: legacy target_host/target_port and targets[] are mutually exclusive"
    )]
    RuleShapeConflict,
    /// Operator submitted NEITHER shape. Maps to 400 /
    /// `rule_shape_missing` (FR-004).
    #[error("rule_shape_missing: rule must carry target_host/target_port OR targets[]")]
    RuleShapeMissing,
    /// `targets[]` validation failed (V-T1..V-T4 + V-R5). The inner
    /// `RuleTargetError` carries the specific failure; `code()` maps
    /// each variant to its operator-api stable code.
    #[error("{0}")]
    TargetsInvalid(#[from] portunus_core::RuleTargetError),
    /// `health_check_interval_secs` outside `1..=3600` (V-R6).
    #[error("health_check_interval_out_of_range: {value} not in 1..=3600")]
    HealthCheckIntervalOutOfRange { value: u32 },
    /// Operator pushed a multi-target rule (`targets.len() >= 2`) at a
    /// client whose last-known `Hello.client_version` is `< 0.7.0`.
    /// That client cannot decode `Rule.targets` and would activate a
    /// broken single-target rule with empty `target_host`. Maps to
    /// 422 / `multi_target_unsupported_by_client` (R-007).
    #[error(
        "multi_target_unsupported_by_client: client {client_name} (version {client_version}) requires >= 0.7.0"
    )]
    MultiTargetUnsupportedByClient {
        client_name: ClientName,
        client_version: String,
    },

    // ---- 009-tls-sni-routing ----
    //
    /// FR-013: a candidate SNI rule has the same `sni_pattern` as an
    /// existing sibling on `(client, listen_port)`. Maps to HTTP 409 /
    /// `conflict.sni_route_duplicate`.
    #[error(
        "conflict.sni_route_duplicate: client {client_name} listen_port {listen_port} sni_pattern {sni_pattern} already in use"
    )]
    SniRouteDuplicate {
        client_name: ClientName,
        listen_port: u16,
        sni_pattern: String,
    },
    /// FR-014: a candidate fallback rule (`sni_pattern = None`) is
    /// being pushed to a listener that already has a fallback slot.
    /// Maps to HTTP 409 / `conflict.sni_fallback_duplicate`.
    #[error(
        "conflict.sni_fallback_duplicate: client {client_name} listen_port {listen_port} already has a fallback rule"
    )]
    SniFallbackDuplicate {
        client_name: ClientName,
        listen_port: u16,
    },
    /// FR-015: a candidate would flip an active listener's mode (legacy
    /// plain-TCP <-> SNI dispatch). Maps to HTTP 409 /
    /// `conflict.legacy_to_sni_unsupported`. Operator must remove the
    /// existing rule first.
    #[error(
        "conflict.legacy_to_sni_unsupported: client {client_name} listen_port {listen_port} has an active rule in {existing_mode} mode; remove it first before pushing in {candidate_mode} mode"
    )]
    LegacyToSniUnsupported {
        client_name: ClientName,
        listen_port: u16,
        existing_mode: &'static str,
        candidate_mode: &'static str,
    },
    /// FR-018 / T028: operator pushed a rule carrying `sni_pattern` at
    /// a client whose last-known `Hello.client_version` is `< 0.9.0`.
    /// Maps to HTTP 422 / `sni_unsupported_by_client`.
    #[error(
        "sni_unsupported_by_client: client {client_name} (version {client_version}) requires >= 0.9.0"
    )]
    SniUnsupportedByClient {
        client_name: ClientName,
        client_version: String,
    },
    /// FR-009 / T029: `sni_pattern` validation failure. The `code`
    /// carries the operator-api stable subcategory:
    /// - `validation.sni_on_unsupported_rule` — UDP or range rule.
    /// - `validation.sni_pattern_malformed` — grammar reject.
    ///
    /// Maps to HTTP 400 / exit 3.
    #[error("{code}: {message}")]
    SniValidation { code: &'static str, message: String },
    #[error(
        "proxy_protocol_unsupported_by_client: client {client_name} (version {client_version}) requires >= 0.10.0"
    )]
    ProxyProtocolUnsupportedByClient {
        client_name: ClientName,
        client_version: String,
    },
    #[error("{code}: {message}")]
    ProxyProtocolValidation { code: &'static str, message: String },

    /// 011-rate-limiting-qos T008 / FR-006: capability gate. Returned
    /// when the operator pushes a rule with any `rate_limit` field set
    /// — or mutates a `(client, owner)` rate-limit envelope — toward
    /// a portunus-client whose last-known `Hello.client_version` is
    /// `< 0.11.0`. Pre-0.11 clients silently drop the field on decode
    /// and would activate an uncapped rule, violating the operator-
    /// visible contract.
    ///
    /// Maps to HTTP 422 / `rate_limit_unsupported_by_client`.
    #[error(
        "rate_limit_unsupported_by_client: client {client_name} (version {client_version}) requires >= 0.11.0"
    )]
    RateLimitUnsupportedByClient {
        client_name: ClientName,
        client_version: String,
    },
    /// 011-rate-limiting-qos T008 / FR-020: `rate_limit` validation
    /// failure. The `code` carries the operator-api stable
    /// subcategory:
    /// - `validation.rate_limit_cap_zero`
    /// - `validation.rate_limit_burst_without_rate`
    /// - `validation.rate_limit_burst_range`
    /// - `validation.rate_limit_burst_unsupported`
    ///
    /// Maps to HTTP 400 / exit 3.
    #[error("{code}: {message}")]
    RateLimitValidation { code: &'static str, message: String },

    /// Advertised-endpoint resolution failed (malformed/uncovered config
    /// or no SAN-covered candidate). 010-advertised-endpoint.
    #[error("advertised_endpoint: {0}")]
    AdvertisedEndpoint(#[from] crate::advertised::ResolveEndpointError),
}

fn format_port_in_use(offending_port: Option<u16>) -> String {
    match offending_port {
        Some(p) => format!("port_in_use: port {p} already in use"),
        None => "port_in_use".to_string(),
    }
}

impl OperatorError {
    /// Maps to operator-api.md frozen exit codes. New v1.1 error
    /// codes (`exceeds_cap`, `range_invalid`) reuse exit `3` per the
    /// stability guarantee in `operator-api.md`.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::ClientAlreadyExists(_) | Self::Auth(AuthError::ClientAlreadyExists(_)) => 2,
            Self::InvalidName(_)
            | Self::InvalidProtocol(_)
            | Self::InvalidTarget(_)
            | Self::InvalidTargetHost { .. }
            | Self::InvalidClientAddress(_)
            | Self::InvalidEnrollmentTtl(_)
            | Self::ExceedsCap { .. }
            | Self::RangeInvalid(_)
            | Self::UnsupportedProtocol { .. }
            // 007-multi-target-failover: shape and target validation
            // share exit code 3 with the v0.6.0 validation family.
            // Capability mismatch (`MultiTargetUnsupportedByClient`)
            // mirrors `UnsupportedProtocol` semantics — same exit.
            | Self::RuleShapeConflict
            | Self::RuleShapeMissing
            | Self::TargetsInvalid(_)
            | Self::HealthCheckIntervalOutOfRange { .. }
            | Self::MultiTargetUnsupportedByClient { .. }
            // 009-tls-sni-routing: SNI capability gate mirrors the
            // 007 multi-target gate (HTTP 422 / exit 3).
            | Self::SniUnsupportedByClient { .. }
            | Self::SniValidation { .. }
            | Self::ProxyProtocolUnsupportedByClient { .. }
            | Self::ProxyProtocolValidation { .. }
            // 011-rate-limiting-qos: rate-limit capability + validation
            // gates share exit 3 with the surrounding family.
            | Self::RateLimitUnsupportedByClient { .. }
            | Self::RateLimitValidation { .. }
            // 010-advertised-endpoint: resolution failure is a
            // validation-family error (HTTP 422 / exit 3).
            | Self::AdvertisedEndpoint(_) => 3,
            Self::ClientNotConnected(_) => 4,
            // 009-tls-sni-routing: SNI conflicts share exit 5 with
            // PortInUse (the closest analogue: rule shape rejected
            // because the listener is already committed). `ClientNotRevoked`
            // joins the family since "still active, refuse to delete" is
            // the same shape: precondition for a destructive op not met.
            Self::PortInUse { .. }
            | Self::SniRouteDuplicate { .. }
            | Self::SniFallbackDuplicate { .. }
            | Self::LegacyToSniUnsupported { .. }
            | Self::ClientNotRevoked(_) => 5,
            Self::ActivationFailed(_) => 6,
            Self::AckTimeout => 7,
            Self::RuleNotFound
            | Self::ClientNotFound(_)
            | Self::ClientIdNotFound(_)
            | Self::ClientIdInvalid => 8,
            // 005: RBAC failures use the new operator-api table:
            // 4=auth, 5=rbac denial, 6=bootstrap_required, 2=already_bootstrapped, 3=validation.
            Self::Rbac(e) => match e {
                portunus_auth::RbacError::Unauthenticated
                | portunus_auth::RbacError::CredentialInvalid
                | portunus_auth::RbacError::UserDisabled => 4,
                portunus_auth::RbacError::ClientNotGranted
                | portunus_auth::RbacError::PortOutsideGrant
                | portunus_auth::RbacError::ProtocolNotGranted
                | portunus_auth::RbacError::NotOwner
                | portunus_auth::RbacError::RoleRequired => 5,
                portunus_auth::RbacError::BootstrapRequired => 6,
                portunus_auth::RbacError::AlreadyBootstrapped => 2,
                portunus_auth::RbacError::InvalidUserId
                | portunus_auth::RbacError::InvalidDisplayName
                | portunus_auth::RbacError::ReservedUserId
                | portunus_auth::RbacError::InvalidPortRange
                | portunus_auth::RbacError::EmptyProtocolSet
                | portunus_auth::RbacError::InvalidClient => 3,
                _ => 1,
            },
            _ => 1,
        }
    }

    /// Stable machine-readable error code for HTTP responses.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::ClientAlreadyExists(_) | Self::Auth(AuthError::ClientAlreadyExists(_)) => {
                "client_already_exists"
            }
            Self::InvalidName(_) => "invalid_name",
            Self::InvalidProtocol(_) => "invalid_protocol",
            Self::InvalidTarget(_) => "invalid_target",
            Self::InvalidClientAddress(_) => "invalid_client_address",
            Self::InvalidEnrollmentTtl(_) => "invalid_enrollment_ttl",
            // `InvalidTargetHost` and `SniValidation` (below) both
            // store an operator-api-stable subcode in their `code`
            // field; merging the arms keeps the dispatch trivial.
            Self::InvalidTargetHost { code, .. }
            | Self::SniValidation { code, .. }
            | Self::ProxyProtocolValidation { code, .. }
            | Self::RateLimitValidation { code, .. } => code,
            Self::ClientNotConnected(_) => "client_not_connected",
            Self::ClientNotFound(_) | Self::ClientIdNotFound(_) | Self::ClientIdInvalid => {
                "client_not_found"
            }
            Self::ClientNotRevoked(_) => "client_not_revoked",
            Self::PortInUse { .. } => "port_in_use",
            Self::ActivationFailed(_) => "activation_failed",
            Self::AckTimeout => "ack_timeout",
            Self::RuleNotFound => "rule_not_found",
            Self::ExceedsCap { .. } => "exceeds_cap",
            Self::RangeInvalid(_) => "range_invalid",
            Self::UnsupportedProtocol { .. } => "unsupported_protocol",
            Self::Rbac(e) => e.code(),
            Self::Io(_) => "io_error",
            Self::Auth(_) => "auth_error",
            Self::Store(_) => "store_error",
            // 007-multi-target-failover (operator-api.md §1):
            Self::RuleShapeConflict => "rule_shape_conflict",
            Self::RuleShapeMissing => "rule_shape_missing",
            Self::TargetsInvalid(e) => match e {
                portunus_core::RuleTargetError::Empty => "targets_empty",
                portunus_core::RuleTargetError::TooMany(_) => "targets_too_many",
                portunus_core::RuleTargetError::EmptyHost { .. }
                | portunus_core::RuleTargetError::InvalidHost { .. } => "target_invalid_host",
                portunus_core::RuleTargetError::InvalidPort { .. } => "target_invalid_port",
                portunus_core::RuleTargetError::Duplicate { .. } => "targets_duplicate",
            },
            Self::HealthCheckIntervalOutOfRange { .. } => "health_check_interval_out_of_range",
            Self::MultiTargetUnsupportedByClient { .. } => "multi_target_unsupported_by_client",
            // 009-tls-sni-routing (operator-api.md §1):
            Self::SniRouteDuplicate { .. } => "conflict.sni_route_duplicate",
            Self::SniFallbackDuplicate { .. } => "conflict.sni_fallback_duplicate",
            Self::LegacyToSniUnsupported { .. } => "conflict.legacy_to_sni_unsupported",
            Self::SniUnsupportedByClient { .. } => "sni_unsupported_by_client",
            Self::ProxyProtocolUnsupportedByClient { .. } => "proxy_protocol_unsupported_by_client",
            // 011-rate-limiting-qos (operator-api.md §1.x):
            Self::RateLimitUnsupportedByClient { .. } => "rate_limit_unsupported_by_client",
            // 010-advertised-endpoint: delegate to the resolver's
            // operator-api-stable code mapping.
            Self::AdvertisedEndpoint(e) => e.http_code(),
        }
    }
}

impl From<TargetError> for OperatorError {
    fn from(e: TargetError) -> Self {
        // Subcategory codes per `contracts/operator-api.md`:
        // we expose the four most-actionable shapes so operators can
        // pattern-match on `error.code` without parsing prose. Every
        // other validator failure folds into the bare
        // `invalid_target_host`.
        let code = match &e {
            TargetError::Hostname(HostnameError::TotalTooLong(_)) => "invalid_target_host_too_long",
            TargetError::Hostname(HostnameError::LabelTooLong { .. }) => {
                "invalid_target_host_label_too_long"
            }
            TargetError::Hostname(HostnameError::HyphenBoundary { .. }) => {
                "invalid_target_host_label_hyphen"
            }
            _ => "invalid_target_host",
        };
        Self::InvalidTargetHost {
            code,
            message: e.to_string(),
        }
    }
}

impl From<RuleStoreError> for OperatorError {
    fn from(e: RuleStoreError) -> Self {
        match e {
            RuleStoreError::PortInUse { offending_port } => Self::PortInUse {
                offending_port: Some(offending_port),
            },
            RuleStoreError::NotFound => Self::RuleNotFound,
            RuleStoreError::ExceedsCap { requested, cap } => Self::ExceedsCap { requested, cap },
            RuleStoreError::RangeInvalid(e) => Self::RangeInvalid(e.to_string()),
            RuleStoreError::UnsupportedProtocol {
                client_name,
                protocol,
            } => Self::UnsupportedProtocol {
                client_name,
                protocol,
            },
            RuleStoreError::SniRouteDuplicate {
                client_name,
                listen_port,
                sni_pattern,
            } => Self::SniRouteDuplicate {
                client_name,
                listen_port,
                sni_pattern,
            },
            RuleStoreError::SniFallbackDuplicate {
                client_name,
                listen_port,
            } => Self::SniFallbackDuplicate {
                client_name,
                listen_port,
            },
            RuleStoreError::LegacyToSniUnsupported {
                client_name,
                listen_port,
                existing_mode,
                candidate_mode,
            } => Self::LegacyToSniUnsupported {
                client_name,
                listen_port,
                existing_mode,
                candidate_mode,
            },
        }
    }
}

impl From<CreateEnrollmentError> for OperatorError {
    fn from(value: CreateEnrollmentError) -> Self {
        match value {
            CreateEnrollmentError::ClientAlreadyExists(name) => Self::ClientAlreadyExists(name),
            CreateEnrollmentError::ClientNotFound(name) => Self::ClientNotFound(name),
            CreateEnrollmentError::Store(e) => Self::Store(e),
        }
    }
}

pub struct EnrollmentCommand {
    pub client_name: ClientName,
    pub expires_at: chrono::DateTime<Utc>,
    pub command: String,
    pub uri: String,
}

/// Server-side hard cap on enrollment-code lifetime. Operators may
/// request any positive TTL up to this bound; longer requests are
/// rejected so a stray long-lived code cannot widen the redemption
/// window indefinitely. Codes are already single-use and supersede
/// prior unconsumed codes, so this is defense-in-depth, not the only
/// guard — but an unbounded TTL is needless attack surface.
const MAX_ENROLLMENT_TTL_SECS: u64 = 24 * 60 * 60;

/// Validate a requested enrollment-code TTL against the server bound.
/// Rejects 0 (a code that expires instantly is useless) and anything
/// over [`MAX_ENROLLMENT_TTL_SECS`]. Both reuse `InvalidEnrollmentTtl`
/// so the operator surface keeps a single out-of-range error code.
fn validate_enrollment_ttl(ttl_secs: u64) -> Result<(), OperatorError> {
    if ttl_secs == 0 || ttl_secs > MAX_ENROLLMENT_TTL_SECS {
        return Err(OperatorError::InvalidEnrollmentTtl(ttl_secs));
    }
    Ok(())
}

/// Create a short-lived one-time enrollment URI for `portunus-client enroll`.
pub fn enroll_client(
    state: &AppState,
    raw_name: &str,
    client_address: Option<&str>,
    ttl_secs: u64,
    req_host: Option<&str>,
) -> Result<EnrollmentCommand, OperatorError> {
    let name = ClientName::from_str(raw_name)?;
    validate_enrollment_ttl(ttl_secs)?;
    let address = client_address.map(validate_client_address).transpose()?;

    create_enrollment_command(
        state,
        name,
        // Brand-new client: no stable id exists yet — it is minted at
        // redeem (U2).
        None,
        EnrollmentTarget::New {
            client_address: address,
        },
        ttl_secs,
        "audit.client_enrollment_created",
        req_host,
    )
}

/// Create a short-lived enrollment URI for an existing client. The bearer
/// token is not rotated until the client redeems the code.
pub fn enroll_existing_client(
    state: &AppState,
    raw_name: &str,
    ttl_secs: u64,
    req_host: Option<&str>,
) -> Result<EnrollmentCommand, OperatorError> {
    let name = ClientName::from_str(raw_name)?;
    validate_enrollment_ttl(ttl_secs)?;

    create_enrollment_command(
        state,
        name,
        None,
        EnrollmentTarget::Existing,
        ttl_secs,
        "audit.client_reenrollment_created",
        req_host,
    )
}

fn create_enrollment_command(
    state: &AppState,
    name: ClientName,
    client_id: Option<ClientId>,
    target: EnrollmentTarget,
    ttl_secs: u64,
    event: &'static str,
    req_host: Option<&str>,
) -> Result<EnrollmentCommand, OperatorError> {
    let now = Utc::now();
    let ttl = chrono::Duration::from_std(Duration::from_secs(ttl_secs)).map_err(|e| {
        StoreError::Internal {
            message: format!("invalid enrollment ttl: {e}"),
        }
    })?;
    let override_value = state
        .settings
        .get_advertised_endpoint()
        .map_err(OperatorError::from)?;
    let resolved = crate::advertised::resolve_advertised_endpoint(
        &crate::advertised::resolve::ResolveInputs {
            override_value,
            seed: state.advertised_seed.clone(),
            req_host,
            control_port: state.control_port,
            san: &state.cert_san,
        },
    )?;
    let enrollments = ClientEnrollmentStore::new(Arc::clone(&state.store));
    let created = enrollments.create(CreateEnrollment {
        client_name: name.clone(),
        client_id,
        target,
        expires_at: now + ttl,
        now,
        advertised_endpoint: resolved.endpoint.clone(),
    })?;
    let uri = enrollment_uri(state, &resolved.endpoint, &created.code);
    let command = format!("portunus-client enroll '{uri}'");
    info!(
        event,
        client_name = %created.client_name,
        expires_at = %created.expires_at,
    );
    Ok(EnrollmentCommand {
        client_name: name,
        expires_at: created.expires_at,
        command,
        uri,
    })
}

fn enrollment_uri(state: &AppState, endpoint: &str, code: &str) -> String {
    // Pin-only: the client trusts the server cert by its SHA-256
    // fingerprint, so the certificate itself is not embedded in the URI.
    format!(
        "portunus://{}/enroll?pin=sha256:{}&code={}",
        endpoint, state.server_cert_sha256, code
    )
}

/// `revoke <name>`. Idempotent.
pub async fn revoke(state: &AppState, raw_name: &str) -> Result<(), OperatorError> {
    let name = ClientName::from_str(raw_name)?;
    state.tokens.revoke(&name)?;
    let disconnected = state.clients.disconnect_by_name(&name).await;
    info!(
        event = "audit.revoke",
        outcome = "success",
        client_name = %name,
        was_connected = disconnected,
    );
    Ok(())
}

/// Permanently remove a previously-revoked client from the store.
/// Returns `ClientNotFound` / `ClientNotRevoked` so callers can map to
/// the right HTTP status and CLI exit code.
pub fn delete_client(state: &AppState, raw_name: &str) -> Result<(), OperatorError> {
    let name = ClientName::from_str(raw_name)?;
    match state
        .tokens
        .delete_revoked(&name)
        .map_err(|e| OperatorError::Auth(AuthError::StoreCorrupt(e.to_string())))?
    {
        crate::store::token_store::DeleteOutcome::Deleted => {
            info!(
                event = "audit.client_delete",
                outcome = "success",
                client_name = %name,
            );
            Ok(())
        }
        crate::store::token_store::DeleteOutcome::NotFound => {
            Err(OperatorError::ClientNotFound(name))
        }
        crate::store::token_store::DeleteOutcome::StillActive => {
            Err(OperatorError::ClientNotRevoked(name))
        }
    }
}

/// Update editable metadata for an existing client.
pub fn update_client(
    state: &AppState,
    raw_name: &str,
    client_address: Option<&str>,
) -> Result<(), OperatorError> {
    let name = ClientName::from_str(raw_name)?;
    let address = client_address.map(validate_client_address).transpose()?;
    match state
        .tokens
        .update_client_address(&name, address.as_deref())
        .map_err(|e| OperatorError::Auth(AuthError::StoreCorrupt(e.to_string())))?
    {
        crate::store::token_store::UpdateClientOutcome::Updated => {
            info!(
                event = "audit.client_update",
                outcome = "success",
                client_name = %name,
            );
            Ok(())
        }
        crate::store::token_store::UpdateClientOutcome::NotFound => {
            Err(OperatorError::ClientNotFound(name))
        }
    }
}

/// 015-client-stable-id (US3): revoke a client addressed by its stable
/// `client_id`. Unambiguous under duplicate display names. Idempotent.
pub async fn revoke_by_id(state: &AppState, raw_id: &str) -> Result<(), OperatorError> {
    let client_id = ClientId::from_str(raw_id).map_err(|_| OperatorError::ClientIdInvalid)?;
    let client = state
        .tokens
        .get_by_id(client_id)?
        .ok_or(OperatorError::ClientIdNotFound(client_id))?;
    state.tokens.revoke_by_id(client_id)?;
    let disconnected = state.clients.disconnect(&client_id).await;
    info!(
        event = "audit.revoke",
        outcome = "success",
        client_id = %client_id,
        client_name = %client.client_name,
        was_connected = disconnected,
    );
    Ok(())
}

/// Permanently remove a previously-revoked client addressed by `client_id`.
pub fn delete_client_by_id(state: &AppState, raw_id: &str) -> Result<(), OperatorError> {
    let client_id = ClientId::from_str(raw_id).map_err(|_| OperatorError::ClientIdInvalid)?;
    let client = state
        .tokens
        .get_by_id(client_id)?
        .ok_or(OperatorError::ClientIdNotFound(client_id))?;
    match state.tokens.delete_revoked_by_id(client_id)? {
        crate::store::token_store::DeleteOutcome::Deleted => {
            info!(
                event = "audit.client_delete",
                outcome = "success",
                client_id = %client_id,
                client_name = %client.client_name,
            );
            Ok(())
        }
        crate::store::token_store::DeleteOutcome::NotFound => {
            Err(OperatorError::ClientIdNotFound(client_id))
        }
        crate::store::token_store::DeleteOutcome::StillActive => {
            Err(OperatorError::ClientNotRevoked(client.client_name))
        }
    }
}

/// Update editable metadata for a client addressed by `client_id`. Returns
/// the refreshed client view.
pub fn update_client_by_id(
    state: &AppState,
    raw_id: &str,
    client_address: Option<&str>,
) -> Result<ProvisionedClient, OperatorError> {
    let client_id = ClientId::from_str(raw_id).map_err(|_| OperatorError::ClientIdInvalid)?;
    let address = client_address.map(validate_client_address).transpose()?;
    match state
        .tokens
        .update_client_address_by_id(client_id, address.as_deref())?
    {
        crate::store::token_store::UpdateClientOutcome::Updated => {
            info!(
                event = "audit.client_update",
                outcome = "success",
                client_id = %client_id,
            );
            state
                .tokens
                .get_by_id(client_id)?
                .ok_or(OperatorError::ClientIdNotFound(client_id))
        }
        crate::store::token_store::UpdateClientOutcome::NotFound => {
            Err(OperatorError::ClientIdNotFound(client_id))
        }
    }
}

/// 015-client-stable-id (US3): create a re-enrollment URI for an existing
/// client addressed by `client_id`. Resolves the current display name for
/// the (still name-based) enrollment record.
pub fn enroll_existing_client_by_id(
    state: &AppState,
    raw_id: &str,
    ttl_secs: u64,
    req_host: Option<&str>,
) -> Result<EnrollmentCommand, OperatorError> {
    let client_id = ClientId::from_str(raw_id).map_err(|_| OperatorError::ClientIdInvalid)?;
    let client = state
        .tokens
        .get_by_id(client_id)?
        .ok_or(OperatorError::ClientIdNotFound(client_id))?;
    validate_enrollment_ttl(ttl_secs)?;
    create_enrollment_command(
        state,
        client.client_name,
        Some(client_id),
        EnrollmentTarget::Existing,
        ttl_secs,
        "audit.client_reenrollment_created",
        req_host,
    )
}

/// 015-client-stable-id (US2): rename a client's free-form display name,
/// addressing it by its stable `client_id`. The id — and therefore all
/// rules, tokens, quotas and traffic history keyed on it — is untouched,
/// and a live session is NOT dropped. Duplicate display names are allowed
/// (FR-013), so this never conflicts. Returns the updated client view.
pub fn rename_client(
    state: &AppState,
    raw_id: &str,
    raw_new_name: &str,
) -> Result<ProvisionedClient, OperatorError> {
    let client_id = ClientId::from_str(raw_id).map_err(|_| OperatorError::ClientIdInvalid)?;
    let new_name = ClientName::from_str(raw_new_name)?;
    match state.tokens.rename(client_id, &new_name)? {
        crate::store::token_store::UpdateClientOutcome::Updated => {
            info!(
                event = "audit.client_rename",
                outcome = "success",
                client_id = %client_id,
                client_name = %new_name,
            );
            state
                .tokens
                .get_by_id(client_id)?
                .ok_or(OperatorError::ClientIdNotFound(client_id))
        }
        crate::store::token_store::UpdateClientOutcome::NotFound => {
            Err(OperatorError::ClientIdNotFound(client_id))
        }
    }
}

/// `list-clients`. Joins the union of provisioned + currently-connected.
pub async fn list_clients(state: &AppState) -> Vec<ClientView> {
    let provisioned = state.tokens.list().unwrap_or_default();
    let connected = state.clients.snapshot().await;

    let mut views = Vec::with_capacity(provisioned.len());
    for p in provisioned {
        let conn = connected.get(&p.client_id);
        views.push(ClientView {
            client_id: p.client_id,
            client_name: p.client_name.clone(),
            provisioned_at: p.issued_at,
            revoked_at: p.revoked_at,
            connected: conn.is_some(),
            client_address: p.client_address,
            remote_addr: conn.and_then(|c| c.remote_addr.map(|a| a.to_string())),
            connected_at: conn.map(|c| c.connected_at),
        });
    }
    views
}

#[must_use]
pub fn render_client_view_text(views: &[ClientView]) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "{:<32} {:<10} {:<25} ADDRESS",
        "CLIENT", "STATE", "PROVISIONED_AT"
    );
    for v in views {
        let state = if v.revoked_at.is_some() {
            "revoked"
        } else if v.connected {
            "connected"
        } else {
            "offline"
        };
        let _ = writeln!(
            s,
            "{:<32} {:<10} {:<25} {}",
            v.client_name,
            state,
            v.provisioned_at.format("%Y-%m-%dT%H:%M:%SZ"),
            v.client_address.as_deref().unwrap_or("-"),
        );
    }
    s
}

pub fn validate_client_address(input: &str) -> Result<String, OperatorError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(OperatorError::InvalidClientAddress(
            "client address is required".into(),
        ));
    }
    if trimmed.contains("://") || trimmed.contains('/') {
        return Err(OperatorError::InvalidClientAddress(
            "client address must be a bare IP address or hostname, not a URL".into(),
        ));
    }
    if let Ok(ip) = IpAddr::from_str(trimmed) {
        return Ok(ip.to_string());
    }
    if trimmed.contains(':') {
        return Err(OperatorError::InvalidClientAddress(
            "client address must not include a port".into(),
        ));
    }
    Hostname::new(trimmed)
        .map(|h| h.to_string())
        .map_err(|e| OperatorError::InvalidClientAddress(e.to_string()))
}

/// Helper for the `audit.rule_push` log: emit `listen_port_end` only
/// when the rule is actually a range (size > 1). Single-port rules
/// keep the v0.1.0 log shape (no end field).
fn listen_end_for_log(r: PortRange) -> Option<u16> {
    if r.len() > 1 { Some(r.end()) } else { None }
}

fn parse_protocol(s: &str) -> Result<Protocol, OperatorError> {
    match s.to_ascii_lowercase().as_str() {
        "tcp" => Ok(Protocol::Tcp),
        // 004-udp-forward T017: accept "udp" on the operator surface.
        // Capability gating against the connected client lives in
        // `push_rule`, not here — `parse_protocol` only knows about
        // protocol strings the server can in principle activate.
        "udp" => Ok(Protocol::Udp),
        other => Err(OperatorError::InvalidProtocol(other.to_string())),
    }
}

/// Parse a listen-port arg of either form:
///   * `"18080"` — a single port (returned as `PortRange::single(18080)`)
///   * `"30000-30050"` — a contiguous range (returned as `PortRange::new`)
///
/// Errors map to `OperatorError::InvalidTarget` for the CLI exit-3
/// family.
pub fn parse_listen(spec: &str) -> Result<PortRange, OperatorError> {
    parse_port_range(spec).map_err(|e| match e {
        PortRangeError::Inverted { .. } => OperatorError::RangeInvalid(e.to_string()),
        _ => OperatorError::InvalidTarget(spec.to_string()),
    })
}

fn parse_port_range(spec: &str) -> Result<PortRange, PortRangeError> {
    if let Some((start_s, end_s)) = spec.split_once('-') {
        let start: u16 = start_s.parse().map_err(|_| PortRangeError::OutOfBounds)?;
        let end: u16 = end_s.parse().map_err(|_| PortRangeError::OutOfBounds)?;
        PortRange::new(start, end)
    } else {
        let p: u16 = spec.parse().map_err(|_| PortRangeError::OutOfBounds)?;
        PortRange::new(p, p)
    }
}

/// Parse `host:port` OR `host:start-end` (host may be a DNS name or IP literal).
/// The host is kept as a string and resolved on the client side per
/// `data-model.md`. Returns `(host, PortRange)` — for the legacy single-port
/// form the range is a `PortRange::single`.
pub fn parse_target(spec: &str) -> Result<(String, PortRange), OperatorError> {
    let (host, port_spec) = spec
        .rsplit_once(':')
        .ok_or_else(|| OperatorError::InvalidTarget(spec.to_string()))?;
    if host.is_empty() {
        return Err(OperatorError::InvalidTarget(spec.to_string()));
    }
    let range = parse_port_range(port_spec).map_err(|e| match e {
        PortRangeError::Inverted { .. } => OperatorError::RangeInvalid(e.to_string()),
        _ => OperatorError::InvalidTarget(spec.to_string()),
    })?;
    Ok((host.to_string(), range))
}

/// `push-rule <client> <listen> <target_host>:<target_port>` where
/// `<listen>` is either a single port (e.g. `18080`) or a contiguous
/// range (e.g. `30000-30050`). Same forms apply to the target side.
/// Mirrors the v0.1.0 single-port behavior when the range size is 1.
///
/// Records the rule as `Pending`, sends a `RuleUpdate` with `request_id` to the
/// connected client, and waits up to `ack_timeout` for a matching `RuleStatus`.
/// On success transitions to `Active` and returns the assigned `RuleId`.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub async fn push_rule(
    state: &AppState,
    identity: &portunus_auth::OperatorIdentity,
    raw_client: &str,
    listen: PortRange,
    target_host: &str,
    target: PortRange,
    protocol: &str,
    prefer_ipv6: Option<bool>,
    range_cap: u32,
    ack_timeout: Duration,
) -> Result<Rule, OperatorError> {
    let client_name = ClientName::from_str(raw_client)?;
    let proto = parse_protocol(protocol)?;

    // 005-multi-user-rbac T022: authorise BEFORE any state mutation.
    // Superadmin short-circuits inside enforce_push.
    let push_proto = match proto {
        Protocol::Tcp => crate::operator::rbac::PushProtocol::Tcp,
        Protocol::Udp => crate::operator::rbac::PushProtocol::Udp,
    };
    let push_req = crate::operator::rbac::PushRequest {
        client: &client_name,
        listen_port_start: listen.start(),
        listen_port_end: listen.end(),
        protocol: push_proto,
    };
    let grants = state.operator_auth.grants_for(&identity.user_id);
    crate::operator::rbac::enforce_push(identity, &push_req, &grants)
        .map_err(OperatorError::Rbac)?;
    // 003-domain-name-forward T021: validate `target_host` against the
    // shared classifier before we touch any connected-client state.
    // We discard the parsed `Target` because the client side reparses
    // it from the proto wire form — the server stores `target_host`
    // as a verbatim string per `contracts/operator-api.md`.
    let _ = Target::parse(target_host).map_err(OperatorError::from)?;

    // Reject up-front if the client isn't connected — saves us from leaving a
    // Pending rule behind that would never be acked.
    let Some((outbound, waiters)) = state.clients.handles_by_name(&client_name).await else {
        return Err(OperatorError::ClientNotConnected(client_name));
    };
    // 015-client-stable-id (T015): rules are keyed by the client's stable
    // id. Resolve it from the live registry — the client is guaranteed
    // connected here, so the lookup always succeeds.
    let Some(client_id) = state.clients.client_id_by_name(&client_name).await else {
        return Err(OperatorError::ClientNotConnected(client_name));
    };
    // 016 US2 (T023): serialize the index-mutation + enqueue critical
    // section with retirement effects and reconnect replay on this
    // client. Dropped before the ack wait so pushes still overlap on
    // the wire.
    let deploy_guard = state.deploy_locks.acquire(client_id).await;

    // 004-udp-forward T017: capability gating. UDP rules can only be
    // pushed to a client whose Hello declared UDP support. v0.3 clients
    // (no Hello / TCP-only Hello) get a clean 422 / exit 3 surface
    // instead of a delayed RuleStatus.failed (HIGH-1 review fix).
    if matches!(proto, Protocol::Udp) {
        let proto_wire = portunus_proto::v1::Protocol::Udp;
        let supported = state
            .clients
            .supports_by_name(&client_name, proto_wire)
            .await
            .unwrap_or(false);
        if !supported {
            return Err(OperatorError::UnsupportedProtocol {
                client_name,
                protocol: "udp",
            });
        }
    }

    let rule = state
        .rules
        .push_range(
            client_id,
            client_name.clone(),
            listen,
            target_host.to_string(),
            target,
            proto,
            prefer_ipv6,
            range_cap,
            identity.user_id.clone(),
        )
        .await?;
    // 016 US2 (T019, research.md R-002): the wire request_id IS the
    // deployment-attempt id. Stamp it on the rule BEFORE the durable
    // persist so the fence lands in the same write; status frames with
    // any other id are late/stale and get rejected.
    let request_id = crate::deployment::attempt::mint();
    let rule = state
        .rules
        .set_current_attempt(rule.id, request_id.clone())
        .await
        .map_err(OperatorError::from)?;
    state
        .rule_store
        .upsert_rule(&rule)
        .map_err(|e| OperatorError::ActivationFailed(format!("persist_rule: {e}")))?;
    // 016 US1: a grant revoked between the pre-flight check and the
    // durable persist computed its cascade delete-set without this rule.
    // Re-validate against fresh grants and self-retire on failure —
    // together with the cascade's post-commit recompute this closes the
    // authorization-leak arm (characterization_grants.rs race pin).
    let fresh_grants = state.operator_auth.grants_for(&identity.user_id);
    if let Err(denied) = crate::operator::rbac::enforce_push(identity, &push_req, &fresh_grants) {
        let _ = state.rules.remove(rule.id).await;
        let _ = state.rule_store.delete_rule(rule.id);
        return Err(OperatorError::Rbac(denied));
    }
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = waiters.lock().await;
        guard.insert(request_id.clone(), tx);
    }

    info!(
        event = "audit.rule_push",
        outcome = "sent",
        request_id = %request_id,
        rule_id = %rule.id,
        client_name = %client_name,
        listen_port = listen.start(),
        listen_port_end = ?listen_end_for_log(listen),
        range_size = listen.len(),
        target = %format!("{}:{}-{}", target_host, target.start(), target.end()),
    );

    let update = ServerMessage {
        payload: Some(server_message::Payload::RuleUpdate(RuleUpdate {
            request_id: request_id.clone(),
            action: RuleAction::Push as i32,
            rule: Some(ProtoRule {
                rule_id: rule.id.0,
                listen_port: u32::from(listen.start()),
                target_host: target_host.to_string(),
                target_port: u32::from(target.start()),
                // 004-udp-forward T017: encode the actual rule protocol
                // on the wire so the client routes UDP rules into the
                // UDP forwarder (US1 T026+). v0.3 clients never reach
                // this branch because the capability gate above rejects
                // UDP pushes to TCP-only clients.
                protocol: match proto {
                    Protocol::Tcp => ProtoProto::Tcp as i32,
                    Protocol::Udp => ProtoProto::Udp as i32,
                },
                listen_port_end: if listen.len() > 1 {
                    u32::from(listen.end())
                } else {
                    0
                },
                target_port_end: if target.len() > 1 {
                    u32::from(target.end())
                } else {
                    0
                },
                prefer_ipv6,
                // 007-multi-target-failover (Phase 2 stub): the legacy
                // push path always emits a single-target rule on the
                // wire (back-compat encoding R-002 — `targets` empty,
                // legacy fields populated). The new shape lands in
                // Phase 6 (T043).
                targets: Vec::new(),
                health_check_interval_secs: 0,
                // 009-tls-sni-routing T015: legacy (pre-009) push helpers
                // never set sni_pattern. The new SNI-aware push path
                // (added in T026/T043) plumbs this from rule.sni_pattern.
                sni_pattern: None,
                // 011-rate-limiting-qos: the legacy single-target push
                // shape rejects per-rule `rate_limit` at the HTTP layer
                // (`validation.rate_limit_on_legacy_shape` at
                // operator/http.rs:414-422), so the per-rule cap is
                // always None here. Owner caps are independent: see
                // owner_id below.
                rate_limit: None,
                // Always emit the rule's owner_user_id on the wire so
                // the client can install the OwnerRateLimitHandle even
                // when (a) no cap exists at push time, and (b) the
                // operator PUTs a cap later for this owner. v0.10.x
                // clients ignore the additive field on decode (proto3
                // forward-compat). Mirrors push_rule_multi_target at
                // line 1086.
                owner_id: Some(rule.owner_user_id.to_string()),
            }),
        })),
    };
    if outbound.send(Ok(update)).await.is_err() {
        // Stream torn down between handles() and send. 016 US2 FR-011
        // (DELTA 4): the created rule SURVIVES as durable Pending — the
        // reconnect replay re-delivers it under a fresh attempt. Only
        // the waiter is dropped.
        let mut guard = waiters.lock().await;
        guard.remove(&request_id);
        return Err(OperatorError::ClientNotConnected(client_name));
    }
    drop(deploy_guard);

    match tokio::time::timeout(ack_timeout, rx).await {
        Ok(Ok(status)) => {
            let outcome = ActivationOutcome::try_from(status.outcome)
                .unwrap_or(ActivationOutcome::Unspecified);
            match outcome {
                ActivationOutcome::Activated => {
                    state.rules.mark_active(rule.id).await?;
                    if let Some(rule) = state.rules.get(rule.id).await {
                        let _ = state.rule_store.upsert_rule(&rule);
                    }
                    info!(
                        event = "audit.rule_push",
                        outcome = "activated",
                        request_id = %request_id,
                        rule_id = %rule.id,
                        client_name = %client_name,
                    );
                    state
                        .rules
                        .get(rule.id)
                        .await
                        .ok_or(OperatorError::RuleNotFound)
                }
                ActivationOutcome::Failed => {
                    let reason = if status.reason.is_empty() {
                        "unspecified".to_string()
                    } else {
                        status.reason.clone()
                    };
                    state.rules.mark_failed(rule.id, reason.clone()).await.ok();
                    if let Some(rule) = state.rules.get(rule.id).await {
                        let _ = state.rule_store.upsert_rule(&rule);
                    }
                    warn!(
                        event = "audit.rule_push",
                        outcome = "failed",
                        request_id = %request_id,
                        rule_id = %rule.id,
                        client_name = %client_name,
                        reason = %reason,
                    );
                    Err(OperatorError::ActivationFailed(reason))
                }
                _ => Err(OperatorError::ActivationFailed(
                    "unexpected_outcome".to_string(),
                )),
            }
        }
        Ok(Err(_recv_err)) => {
            // Sender dropped — client disconnected mid-flight. Leave the rule
            // in Pending so the operator can list-rules and decide.
            warn!(
                event = "audit.rule_push",
                outcome = "ack_lost",
                request_id = %request_id,
                rule_id = %rule.id,
                client_name = %client_name,
            );
            Err(OperatorError::AckTimeout)
        }
        Err(_elapsed) => {
            // Timeout — clear the waiter to avoid leaking; rule stays Pending.
            let mut guard = waiters.lock().await;
            guard.remove(&request_id);
            warn!(
                event = "audit.rule_push",
                outcome = "ack_timeout",
                request_id = %request_id,
                rule_id = %rule.id,
                client_name = %client_name,
            );
            Err(OperatorError::AckTimeout)
        }
    }
}

/// 007-multi-target-failover (Phase 3 / T022): wire-pushing a rule whose
/// `targets` list has length >= 1 with real failover semantics. Mirrors
/// `push_rule` but emits the multi-target wire shape (`Rule.targets[]`
/// populated, legacy `target_host`/`target_port` carry the FIRST
/// target's values for back-compat with v0.6.0 readers — those readers
/// drop field 9 silently and run the rule as single-target).
///
/// Validation, RBAC, and version-guard work happens BEFORE this helper
/// in `operator::http::push_multi_target` so callers don't re-validate.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub async fn push_rule_multi_target(
    state: &AppState,
    identity: &portunus_auth::OperatorIdentity,
    client_name: ClientName,
    listen: PortRange,
    targets: Vec<portunus_core::RuleTarget>,
    health_check_interval_secs: Option<u32>,
    proto: Protocol,
    prefer_ipv6: Option<bool>,
    range_cap: u32,
    ack_timeout: Duration,
    // 009-tls-sni-routing: optional SNI selector. Already validated +
    // lowercased by the HTTP handler (operator::http::post_rules)
    // before reaching this helper.
    sni_pattern: Option<String>,
    // 011-rate-limiting-qos T016: optional per-rule cap envelope.
    // Already validated by `portunus_core::rate_limit::validate` and
    // capability-gated by the HTTP handler before reaching this
    // helper. None preserves v0.10 byte-stable wire shape.
    rate_limit: Option<portunus_core::RateLimit>,
) -> Result<Rule, OperatorError> {
    debug_assert!(
        !targets.is_empty(),
        "push_rule_multi_target with empty targets"
    );

    // First target carries the legacy mirror — v0.6.0 readers ignore
    // `targets` and use these. Multi-target clients ignore them in
    // favour of `targets`. The target_range is always single-port:
    // multi-target rules don't combine with port ranges in v0.7.0.
    let first = &targets[0];
    let target_host = first.host.clone();
    let target_range = PortRange::single(first.port);

    let Some((outbound, waiters)) = state.clients.handles_by_name(&client_name).await else {
        return Err(OperatorError::ClientNotConnected(client_name));
    };
    let Some(client_id) = state.clients.client_id_by_name(&client_name).await else {
        return Err(OperatorError::ClientNotConnected(client_name));
    };
    // 016 US2 (T023): serialize with retirement/replay — mirrors
    // push_rule; dropped before the ack wait.
    let deploy_guard = state.deploy_locks.acquire(client_id).await;

    // Capability gate (mirrors push_rule). UDP multi-target rules need
    // a UDP-capable client just like single-target UDP rules.
    if matches!(proto, Protocol::Udp) {
        let proto_wire = portunus_proto::v1::Protocol::Udp;
        let supported = state
            .clients
            .supports_by_name(&client_name, proto_wire)
            .await
            .unwrap_or(false);
        if !supported {
            return Err(OperatorError::UnsupportedProtocol {
                client_name,
                protocol: "udp",
            });
        }
    }

    let rule = state
        .rules
        .push_range_with_targets(
            client_id,
            client_name.clone(),
            listen,
            target_host.clone(),
            target_range,
            proto,
            prefer_ipv6,
            range_cap,
            identity.user_id.clone(),
            targets.clone(),
            health_check_interval_secs,
            sni_pattern,
            rate_limit,
        )
        .await?;
    // 016 US2 (T019): mint + persist the attempt fence in the same
    // durable write — mirrors push_rule.
    let request_id = crate::deployment::attempt::mint();
    let rule = state
        .rules
        .set_current_attempt(rule.id, request_id.clone())
        .await
        .map_err(OperatorError::from)?;
    state
        .rule_store
        .upsert_rule(&rule)
        .map_err(|e| OperatorError::ActivationFailed(format!("persist_rule: {e}")))?;
    // 016 US1: post-persist authorization re-check — mirrors push_rule.
    // The HTTP handler ran RBAC pre-flight; a grant revoked in between
    // would miss this rule in its cascade compute, so re-validate against
    // fresh grants and self-retire on failure.
    {
        let push_req = crate::operator::rbac::PushRequest {
            client: &client_name,
            listen_port_start: listen.start(),
            listen_port_end: listen.end(),
            protocol: match proto {
                Protocol::Tcp => crate::operator::rbac::PushProtocol::Tcp,
                Protocol::Udp => crate::operator::rbac::PushProtocol::Udp,
            },
        };
        let fresh_grants = state.operator_auth.grants_for(&identity.user_id);
        if let Err(denied) = crate::operator::rbac::enforce_push(identity, &push_req, &fresh_grants)
        {
            let _ = state.rules.remove(rule.id).await;
            let _ = state.rule_store.delete_rule(rule.id);
            return Err(OperatorError::Rbac(denied));
        }
    }
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = waiters.lock().await;
        guard.insert(request_id.clone(), tx);
    }

    info!(
        event = "audit.rule_push",
        outcome = "sent",
        request_id = %request_id,
        rule_id = %rule.id,
        client_name = %client_name,
        listen_port = listen.start(),
        listen_port_end = ?listen_end_for_log(listen),
        range_size = listen.len(),
        target_count = targets.len(),
        multi_target = true,
        health_check_interval_secs = ?health_check_interval_secs,
    );

    let proto_targets: Vec<portunus_proto::v1::Target> = targets
        .iter()
        .map(|t| portunus_proto::v1::Target {
            host: t.host.clone(),
            port: u32::from(t.port),
            priority: t.priority,
            proxy_protocol: t.proxy_protocol.map(|mode| match mode {
                portunus_core::ProxyProtocolVersion::V1 => {
                    portunus_proto::v1::ProxyProtocolVersion::V1 as i32
                }
                portunus_core::ProxyProtocolVersion::V2 => {
                    portunus_proto::v1::ProxyProtocolVersion::V2 as i32
                }
            }),
        })
        .collect();
    let update = ServerMessage {
        payload: Some(server_message::Payload::RuleUpdate(RuleUpdate {
            request_id: request_id.clone(),
            action: RuleAction::Push as i32,
            rule: Some(ProtoRule {
                rule_id: rule.id.0,
                listen_port: u32::from(listen.start()),
                target_host,
                target_port: u32::from(first.port),
                protocol: match proto {
                    Protocol::Tcp => ProtoProto::Tcp as i32,
                    Protocol::Udp => ProtoProto::Udp as i32,
                },
                listen_port_end: if listen.len() > 1 {
                    u32::from(listen.end())
                } else {
                    0
                },
                target_port_end: 0,
                prefer_ipv6,
                targets: proto_targets,
                health_check_interval_secs: health_check_interval_secs.unwrap_or(0),
                // 009-tls-sni-routing T026: forward the validated SNI
                // pattern to the data plane. Pre-0.9 clients are
                // refused upstream by the capability gate, so this is
                // safe to send unconditionally.
                sni_pattern: rule.sni_pattern.clone(),
                // 011-rate-limiting-qos T016: forward the validated
                // cap envelope to the data plane. Pre-0.11 clients
                // are refused upstream by the capability gate
                // (rate_limit_unsupported_by_client), so emitting
                // here is safe unconditionally.
                rate_limit: rule
                    .rate_limit
                    .as_ref()
                    .map(crate::grpc::service::rate_limit_to_proto),
                // 011-rate-limiting-qos: always emit owner_id for
                // v0.11+ rules so the portunus-client can bind later
                // owner-cap mutations to already-active rules. Older
                // clients ignore the additive field on decode.
                owner_id: Some(rule.owner_user_id.to_string()),
            }),
        })),
    };
    if outbound.send(Ok(update)).await.is_err() {
        // 016 US2 FR-011 (DELTA 4): the created rule survives as durable
        // Pending for the reconnect replay — mirrors push_rule.
        let mut guard = waiters.lock().await;
        guard.remove(&request_id);
        return Err(OperatorError::ClientNotConnected(client_name));
    }
    drop(deploy_guard);

    match tokio::time::timeout(ack_timeout, rx).await {
        Ok(Ok(status)) => {
            let outcome = ActivationOutcome::try_from(status.outcome)
                .unwrap_or(ActivationOutcome::Unspecified);
            match outcome {
                ActivationOutcome::Activated => {
                    state.rules.mark_active(rule.id).await?;
                    if let Some(rule) = state.rules.get(rule.id).await {
                        let _ = state.rule_store.upsert_rule(&rule);
                    }
                    info!(
                        event = "audit.rule_push",
                        outcome = "activated",
                        request_id = %request_id,
                        rule_id = %rule.id,
                        client_name = %client_name,
                        multi_target = true,
                    );
                    state
                        .rules
                        .get(rule.id)
                        .await
                        .ok_or(OperatorError::RuleNotFound)
                }
                ActivationOutcome::Failed => {
                    let reason = if status.reason.is_empty() {
                        "unspecified".to_string()
                    } else {
                        status.reason.clone()
                    };
                    state.rules.mark_failed(rule.id, reason.clone()).await.ok();
                    if let Some(rule) = state.rules.get(rule.id).await {
                        let _ = state.rule_store.upsert_rule(&rule);
                    }
                    warn!(
                        event = "audit.rule_push",
                        outcome = "failed",
                        request_id = %request_id,
                        rule_id = %rule.id,
                        client_name = %client_name,
                        reason = %reason,
                        multi_target = true,
                    );
                    Err(OperatorError::ActivationFailed(reason))
                }
                _ => Err(OperatorError::ActivationFailed(
                    "unexpected_outcome".to_string(),
                )),
            }
        }
        Ok(Err(_recv_err)) => {
            warn!(
                event = "audit.rule_push",
                outcome = "ack_lost",
                request_id = %request_id,
                rule_id = %rule.id,
                client_name = %client_name,
                multi_target = true,
            );
            Err(OperatorError::AckTimeout)
        }
        Err(_elapsed) => {
            let mut guard = waiters.lock().await;
            guard.remove(&request_id);
            warn!(
                event = "audit.rule_push",
                outcome = "ack_timeout",
                request_id = %request_id,
                rule_id = %rule.id,
                client_name = %client_name,
                multi_target = true,
            );
            Err(OperatorError::AckTimeout)
        }
    }
}

/// `remove-rule <rule_id>`. 016 US1: manual delete is one of the three
/// callers of the shared fail-closed retirement operation
/// (`deployment::retire`) — durable delete + last-rule owner-cap row in
/// one transaction, then in-memory/stats/aggregator cleanup and client
/// convergence (confirmed REMOVE or exact-session disconnect). The
/// 404/exit-8 contract for an absent rule is unchanged (FR-015/FR-016:
/// already-retired maps onto `RuleNotFound`).
pub async fn remove_rule(state: &AppState, rule_id: RuleId) -> Result<Rule, OperatorError> {
    let removed = state.rules.remove(rule_id).await?;
    let sweeps =
        crate::deployment::retire::plan_cap_sweeps(state, std::slice::from_ref(&removed)).await;
    state
        .rule_store
        .delete_rules_and_owner_caps(&[rule_id], &sweeps)?;
    let batch = crate::deployment::retire::batch(
        crate::deployment::RetireCause::Manual,
        vec![removed.clone()],
        &sweeps,
    );
    crate::deployment::retire::execute(state, batch).await;
    info!(
        event = "audit.rule_remove",
        outcome = "success",
        rule_id = %rule_id,
        client_name = %removed.client_name,
    );
    Ok(removed)
}

/// Hot-update the per-rule rate-limit envelope in place. Keeps the same
/// rule id and listener shape; only the QoS envelope changes.
pub async fn update_rule_rate_limit(
    state: &AppState,
    rule_id: RuleId,
    rate_limit: Option<portunus_core::RateLimit>,
    ack_timeout: Duration,
) -> Result<Rule, OperatorError> {
    let existing = state
        .rules
        .get(rule_id)
        .await
        .ok_or(OperatorError::RuleNotFound)?;
    let client_name = existing.client_name.clone();
    let Some((outbound, waiters)) = state.clients.handles_by_name(&client_name).await else {
        return Err(OperatorError::ClientNotConnected(client_name));
    };

    let updated = state.rules.update_rate_limit(rule_id, rate_limit).await?;
    state
        .rule_store
        .upsert_rule(&updated)
        .map_err(|e| OperatorError::ActivationFailed(format!("persist_rule: {e}")))?;

    let request_id = RequestId::new().to_string();
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = waiters.lock().await;
        guard.insert(request_id.clone(), tx);
    }

    let proto_targets: Vec<portunus_proto::v1::Target> = updated
        .targets
        .iter()
        .map(|t| portunus_proto::v1::Target {
            host: t.host.clone(),
            port: u32::from(t.port),
            priority: t.priority,
            proxy_protocol: t.proxy_protocol.map(|mode| match mode {
                portunus_core::ProxyProtocolVersion::V1 => {
                    portunus_proto::v1::ProxyProtocolVersion::V1 as i32
                }
                portunus_core::ProxyProtocolVersion::V2 => {
                    portunus_proto::v1::ProxyProtocolVersion::V2 as i32
                }
            }),
        })
        .collect();
    let first = updated
        .targets_view()
        .into_iter()
        .next()
        .ok_or_else(|| OperatorError::ActivationFailed("missing_target".to_string()))?;
    let listen = updated.listen_range();
    let update = ServerMessage {
        payload: Some(server_message::Payload::RuleUpdate(RuleUpdate {
            request_id: request_id.clone(),
            action: RuleAction::Push as i32,
            rule: Some(ProtoRule {
                rule_id: updated.id.0,
                listen_port: u32::from(listen.start()),
                target_host: updated.target_host.clone(),
                target_port: u32::from(first.port),
                protocol: match updated.protocol {
                    Protocol::Tcp => ProtoProto::Tcp as i32,
                    Protocol::Udp => ProtoProto::Udp as i32,
                },
                listen_port_end: if listen.len() > 1 {
                    u32::from(listen.end())
                } else {
                    0
                },
                target_port_end: updated.target_port_end.map_or(0, u32::from),
                prefer_ipv6: updated.prefer_ipv6,
                targets: proto_targets,
                health_check_interval_secs: updated.health_check_interval_secs.unwrap_or(0),
                sni_pattern: updated.sni_pattern.clone(),
                rate_limit: updated
                    .rate_limit
                    .as_ref()
                    .map(crate::grpc::service::rate_limit_to_proto),
                owner_id: Some(updated.owner_user_id.to_string()),
            }),
        })),
    };
    if outbound.send(Ok(update)).await.is_err() {
        let mut guard = waiters.lock().await;
        guard.remove(&request_id);
        return Err(OperatorError::ClientNotConnected(client_name));
    }

    if let Ok(Ok(_status)) = tokio::time::timeout(ack_timeout, rx).await {
        state
            .rules
            .get(rule_id)
            .await
            .ok_or(OperatorError::RuleNotFound)
    } else {
        let mut guard = waiters.lock().await;
        guard.remove(&request_id);
        Err(OperatorError::AckTimeout)
    }
}

/// `rule-stats <rule_id>` (FR-024). Returns the latest cached snapshot fed by
/// the client's `StatsReport` stream. Returns `RuleNotFound` if either the rule
/// store has no record of this id OR no `StatsReport` has arrived yet.
pub async fn rule_stats(
    state: &AppState,
    rule_id: RuleId,
) -> Result<crate::metrics::RuleStatsSnapshot, OperatorError> {
    state
        .stats_cache
        .get(rule_id)
        .await
        .ok_or(OperatorError::RuleNotFound)
}

/// `list-rules [--client <name>]`. The `--client` / `?client=` filter
/// stays a free-form display-name match for operator convenience (rules
/// are keyed internally by `client_id`, but a human types the name). An
/// empty/whitespace filter is treated as "no filter".
pub async fn list_rules(
    state: &AppState,
    raw_client: Option<&str>,
) -> Result<Vec<Rule>, OperatorError> {
    let mut rules = state.rules.list(None).await;
    if let Some(name) = raw_client.map(str::trim).filter(|s| !s.is_empty()) {
        rules.retain(|r| r.client_name.as_str() == name);
    }
    Ok(rules)
}

#[allow(dead_code)]
#[must_use]
pub fn render_rules_text(rules: &[Rule]) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "{:<6} {:<20} {:<6} {:<32} {:<10}",
        "ID", "CLIENT", "PORT", "TARGET", "STATE"
    );
    for r in rules {
        let state = match &r.state {
            crate::rules::RuleState::Pending => "pending".to_string(),
            crate::rules::RuleState::Active => "active".to_string(),
            crate::rules::RuleState::Failed { reason } => format!("failed:{reason}"),
        };
        let _ = writeln!(
            s,
            "{:<6} {:<20} {:<6} {:<32} {:<10}",
            r.id.0,
            r.client_name,
            r.listen_port,
            format!("{}:{}", r.target_host, r.target_port),
            state,
        );
    }
    s
}

/// Default generated-material paths rooted at the server data directory.
#[must_use]
pub fn default_paths(data_dir: &Path) -> DefaultPaths {
    DefaultPaths {
        cert: data_dir.join("server.crt"),
        key: data_dir.join("server.key"),
    }
}

#[derive(Debug, Clone)]
pub struct DefaultPaths {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- T016 (US1): listen + target argument parser ----

    #[test]
    fn parse_listen_accepts_single_port() {
        let r = parse_listen("18080").unwrap();
        assert_eq!(r.start(), 18080);
        assert_eq!(r.end(), 18080);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn parse_listen_accepts_range() {
        let r = parse_listen("30000-30050").unwrap();
        assert_eq!(r.start(), 30000);
        assert_eq!(r.end(), 30050);
        assert_eq!(r.len(), 51);
    }

    #[test]
    fn parse_listen_rejects_inverted_range_with_range_invalid() {
        let err = parse_listen("30050-30000").unwrap_err();
        assert!(matches!(err, OperatorError::RangeInvalid(_)));
        assert_eq!(err.code(), "range_invalid");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn parse_listen_rejects_non_numeric() {
        // Non-numeric "abc" → InvalidTarget (not RangeInvalid — there's
        // no structural sense of "inverted" for a non-port string).
        let err = parse_listen("abc-def").unwrap_err();
        assert!(matches!(err, OperatorError::InvalidTarget(_)));
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn parse_listen_rejects_zero_port() {
        let err = parse_listen("0").unwrap_err();
        // Port 0 is OutOfBounds → CLI exit-3 family via InvalidTarget.
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn parse_target_accepts_single_port() {
        let (host, range) = parse_target("10.0.0.5:8080").unwrap();
        assert_eq!(host, "10.0.0.5");
        assert_eq!(range.start(), 8080);
        assert_eq!(range.end(), 8080);
    }

    #[test]
    fn parse_target_accepts_range() {
        let (host, range) = parse_target("10.0.0.5:8080-8090").unwrap();
        assert_eq!(host, "10.0.0.5");
        assert_eq!(range.start(), 8080);
        assert_eq!(range.end(), 8090);
    }

    #[test]
    fn parse_target_accepts_dns_name() {
        let (host, range) = parse_target("upstream.internal:443").unwrap();
        assert_eq!(host, "upstream.internal");
        assert_eq!(range.start(), 443);
    }

    #[test]
    fn parse_target_rejects_missing_port() {
        let err = parse_target("just-a-host").unwrap_err();
        assert!(matches!(err, OperatorError::InvalidTarget(_)));
    }

    #[test]
    fn parse_target_rejects_empty_host() {
        let err = parse_target(":8080").unwrap_err();
        assert!(matches!(err, OperatorError::InvalidTarget(_)));
    }

    #[test]
    fn parse_target_inverted_range_returns_range_invalid() {
        let err = parse_target("h:8090-8080").unwrap_err();
        assert!(matches!(err, OperatorError::RangeInvalid(_)));
    }

    // ---- enrollment-code TTL bounds ----

    #[test]
    fn validate_enrollment_ttl_accepts_within_bounds() {
        assert!(validate_enrollment_ttl(1).is_ok());
        assert!(validate_enrollment_ttl(600).is_ok());
        assert!(validate_enrollment_ttl(MAX_ENROLLMENT_TTL_SECS).is_ok());
    }

    #[test]
    fn validate_enrollment_ttl_rejects_zero() {
        let err = validate_enrollment_ttl(0).unwrap_err();
        assert!(matches!(err, OperatorError::InvalidEnrollmentTtl(0)));
        assert_eq!(err.code(), "invalid_enrollment_ttl");
    }

    #[test]
    fn validate_enrollment_ttl_rejects_over_max() {
        let over = MAX_ENROLLMENT_TTL_SECS + 1;
        let err = validate_enrollment_ttl(over).unwrap_err();
        assert!(matches!(err, OperatorError::InvalidEnrollmentTtl(_)));
        assert_eq!(err.code(), "invalid_enrollment_ttl");
    }

    // ---- T021 (US1): TargetError → OperatorError::InvalidTargetHost
    // mapping. Codes are part of `contracts/operator-api.md`'s frozen
    // surface, so we pin them down here.

    #[test]
    fn target_error_invalid_char_maps_to_generic_invalid_target_host() {
        let err: OperatorError = Target::parse("foo_bar.example").unwrap_err().into();
        assert_eq!(err.code(), "invalid_target_host");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn target_error_label_too_long_maps_to_label_subcode() {
        let long_label = "a".repeat(64);
        let host = format!("{long_label}.example.com");
        let err: OperatorError = Target::parse(&host).unwrap_err().into();
        assert_eq!(err.code(), "invalid_target_host_label_too_long");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn target_error_total_too_long_maps_to_total_subcode() {
        // 254 chars: build labels of 63 to dodge the per-label limit.
        let label = "a".repeat(63);
        let host = format!("{label}.{label}.{label}.{label}xx");
        assert!(host.len() > 253);
        let err: OperatorError = Target::parse(&host).unwrap_err().into();
        assert_eq!(err.code(), "invalid_target_host_too_long");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn target_error_hyphen_boundary_maps_to_hyphen_subcode() {
        let err: OperatorError = Target::parse("-leading.example").unwrap_err().into();
        assert_eq!(err.code(), "invalid_target_host_label_hyphen");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn target_error_unbracketed_ipv6_maps_to_generic_subcode() {
        let err: OperatorError = Target::parse("2001:db8::1").unwrap_err().into();
        assert_eq!(err.code(), "invalid_target_host");
        assert_eq!(err.exit_code(), 3);
    }

    #[test]
    fn client_address_accepts_ip_or_hostname() {
        assert_eq!(
            validate_client_address("68.77.201.69").unwrap(),
            "68.77.201.69"
        );
        assert_eq!(
            validate_client_address("Edge.Example.COM.").unwrap(),
            "edge.example.com"
        );
    }

    #[test]
    fn client_address_rejects_urls_and_host_ports() {
        assert!(validate_client_address("https://edge.example.com").is_err());
        assert!(validate_client_address("edge.example.com:8443").is_err());
    }

    // ---- 016 US2 DELTA(4) / FR-011: no delete-on-send-failure ----
    //
    // The black-box characterization pin (characterization_status.rs,
    // push_racing_stream_teardown_matches_known_arms) cannot separate
    // the pre-flight reject from the send-failure arm, so the arm's
    // semantics are enforced here deterministically: register a session
    // whose outbound receiver is already dropped — `handles()` passes,
    // the wire send fails — and the just-persisted rule must SURVIVE
    // as durable Pending (both in-memory and SQLite) for the reconnect
    // replay to pick up.

    mod send_failure {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::Duration;

        use tokio::sync::Mutex;
        use tokio_util::sync::CancellationToken;

        use crate::clients::{ConnectedClients, StatusWaiters};
        use crate::rules::RuleState;
        use crate::state::AppState;
        use crate::store::Store;
        use crate::store::operator_store::SqliteOperatorStore;
        use crate::store::token_store::SqliteTokenStore;
        use portunus_core::{ClientId, ClientName, PortRange};

        fn superadmin() -> portunus_auth::OperatorIdentity {
            portunus_auth::OperatorIdentity {
                // `_legacy` is the user row `bootstrap_legacy_superadmin`
                // mints — rules.owner_user_id carries an FK to users.
                user_id: portunus_auth::UserId::reserved("_legacy"),
                role: portunus_auth::OperatorRole::Superadmin,
            }
        }

        /// Temp-backed AppState with one registered client whose
        /// outbound receiver is DROPPED (send always fails). Returns
        /// the tempdir guard alongside so the SQLite dir outlives the
        /// test body.
        async fn state_with_dead_session(
            name: &str,
        ) -> (tempfile::TempDir, Arc<AppState>, ClientId) {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(Store::open(dir.path()).unwrap());
            let tokens = Arc::new(SqliteTokenStore::new(Arc::clone(&store)));
            let operator_store = Arc::new(SqliteOperatorStore::new(Arc::clone(&store)));
            operator_store
                .bootstrap_legacy_superadmin("test-token")
                .unwrap();
            let state = Arc::new(
                AppState::new(
                    tokens,
                    operator_store,
                    ConnectedClients::default(),
                    None,
                    0,
                    "deadbeef",
                    include_str!("../advertised/testdata/san_fixture.pem"),
                    16,
                    store,
                )
                .unwrap(),
            );
            let client_name = ClientName::new(name.to_string()).unwrap();
            let client_id = ClientId::new();
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let waiters: StatusWaiters = Arc::new(Mutex::new(HashMap::new()));
            state
                .clients
                .register(
                    client_id,
                    client_name,
                    None,
                    CancellationToken::new(),
                    tx,
                    waiters,
                )
                .await;
            drop(rx);
            (dir, state, client_id)
        }

        fn assert_single_pending(state: &AppState, listen_port: u16) {
            let persisted = state.rule_store.list_rules().unwrap();
            assert_eq!(
                persisted.len(),
                1,
                "send-failure must NOT delete the persisted rule (FR-011)"
            );
            assert_eq!(persisted[0].listen_port, listen_port);
            assert_eq!(persisted[0].state, RuleState::Pending);
        }

        #[tokio::test]
        async fn send_failure_keeps_rule_pending_single_target() {
            let (_dir, state, client_id) = state_with_dead_session("edge-sf1").await;

            let err = super::super::push_rule(
                &state,
                &superadmin(),
                "edge-sf1",
                PortRange::single(41100),
                "10.0.0.9",
                PortRange::single(9100),
                "tcp",
                None,
                16,
                Duration::from_millis(200),
            )
            .await
            .expect_err("send into dropped receiver cannot succeed");
            assert_eq!(err.code(), "client_not_connected");

            assert_single_pending(&state, 41100);
            let in_memory = state.rules.list(Some(&client_id)).await;
            assert_eq!(
                in_memory.len(),
                1,
                "in-memory index must keep the Pending rule for replay"
            );
            assert_eq!(in_memory[0].state, RuleState::Pending);
        }

        #[tokio::test]
        async fn send_failure_keeps_rule_pending_multi_target() {
            let (_dir, state, client_id) = state_with_dead_session("edge-sf2").await;

            let err = super::super::push_rule_multi_target(
                &state,
                &superadmin(),
                ClientName::new("edge-sf2".to_string()).unwrap(),
                PortRange::single(41101),
                vec![
                    portunus_core::RuleTarget {
                        host: "10.0.0.9".into(),
                        port: 9101,
                        priority: 0,
                        proxy_protocol: None,
                    },
                    portunus_core::RuleTarget {
                        host: "10.0.0.10".into(),
                        port: 9102,
                        priority: 1,
                        proxy_protocol: None,
                    },
                ],
                None,
                crate::rules::Protocol::Tcp,
                None,
                16,
                Duration::from_millis(200),
                None,
                None,
            )
            .await
            .expect_err("send into dropped receiver cannot succeed");
            assert_eq!(err.code(), "client_not_connected");

            assert_single_pending(&state, 41101);
            assert_eq!(state.rules.list(Some(&client_id)).await.len(), 1);
        }
    }
}
