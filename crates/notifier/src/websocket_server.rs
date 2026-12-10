//! WebSocket server for real-time notifications

use anyhow::{Context, Result};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};
use tracing::{debug, error, info, warn};

use attune_common::auth::{
    jwt::STANDARD_EXECUTION_ACCESS_REF, validate_token, JwtConfig, TokenType,
};
use attune_common::config::Config;
use attune_common::{
    models::enums::{ActionReferenceVisibility, ExecutionStatus},
    rbac::{Action, AuthorizationContext, Grant, GrantConstraints, Resource},
    repositories::{
        action::ActionRepository,
        artifact::{ArtifactReadContext, ArtifactRepository},
        event::{
            EnforcementRepository, EnforcementVisibilityFilter, EventRepository,
            EventVisibilityFilter, VisibilityGrantFilter, VisibilityReadScope,
        },
        execution::{ExecutionNotificationRow, ExecutionRepository},
        iam_ownership::IamOwnershipRepository,
        identity::{IdentityRepository, IdentityRoleAssignmentRepository, PermissionSetRepository},
        inquiry::InquiryRepository,
        rule::RuleRepository,
        runtime_target::ComponentTarget,
        work_queue::{QueueVisibilityTarget, WorkQueueRepository, WorkQueueVisibility},
        FindById, FindByRef,
    },
};

use crate::recorded_authority::RecordedConnection;
use crate::service::Notification;
use crate::subscriber_manager::{ClientId, SubscriberManager, SubscriptionFilter};
mod hot_path;
mod human_delivery;
use hot_path::HotPath;
#[cfg(test)]
mod target_authorization_tests;

/// Role name that grants the holder unrestricted filter ACL (e.g. ability to
/// subscribe to `User(other_id)` filters for arbitrary identities).
const ADMIN_ROLE: &str = "admin";
const WS_SELECTED_PROTOCOL: &str = "attune.v1";
const WS_TOKEN_PROTOCOL_PREFIX: &str = "attune.jwt.";

/// How often each WebSocket connection's task loop re-checks the JWT `exp`
/// claim. A 30-second cadence bounds post-expiration liveness without adding
/// meaningful overhead.
const TOKEN_EXPIRATION_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// WebSocket close code emitted when a connection is torn down because its
/// auth token has expired. Codes 4000–4999 are reserved for application use.
const CLOSE_CODE_TOKEN_EXPIRED: u16 = 4401;

/// WebSocket server for handling client connections
#[derive(Clone)]
pub struct WebSocketServer {
    config: Config,
    pub notification_tx: broadcast::Sender<Notification>,
    subscriber_manager: Arc<SubscriberManager>,
    shutdown: CancellationToken,
    db_pool: PgPool,
}

impl WebSocketServer {
    /// Create a new WebSocket server
    pub fn new(
        config: Config,
        notification_tx: broadcast::Sender<Notification>,
        subscriber_manager: Arc<SubscriberManager>,
        shutdown: CancellationToken,
        db_pool: PgPool,
    ) -> Self {
        Self {
            config,
            notification_tx,
            subscriber_manager,
            shutdown,
            db_pool,
        }
    }

    /// The same router is used by production and ephemeral-listener socket tests.
    pub fn router(&self) -> Router {
        let jwt_secret = self.config.security.jwt_secret.clone().unwrap_or_else(|| {
            warn!(
                "JWT_SECRET not set in config; falling back to default insecure secret. \
                     WebSocket auth will only succeed against tokens signed with the same default."
            );
            "insecure_default_secret_change_in_production".to_string()
        });

        let jwt_config = JwtConfig {
            secret: jwt_secret,
            access_token_expiration: self.config.security.jwt_access_expiration as i64,
            refresh_token_expiration: self.config.security.jwt_refresh_expiration as i64,
        };

        let app_state = Arc::new(AppState {
            notification_tx: self.notification_tx.clone(),
            subscriber_manager: self.subscriber_manager.clone(),
            jwt_config: Arc::new(jwt_config),
            db_pool: self.db_pool.clone(),
        });

        // Build router with WebSocket endpoint
        Router::new()
            .route("/ws", get(websocket_handler))
            .route("/health", get(health_handler))
            .route("/stats", get(stats_handler))
            .layer(
                CorsLayer::new()
                    .allow_origin(Any)
                    .allow_methods(Any)
                    .allow_headers(Any),
            )
            .with_state(app_state)
    }

    /// Start the WebSocket server
    pub async fn start(&self) -> Result<()> {
        self.start_with_bound(|| {}).await
    }

    pub(crate) async fn start_with_bound(&self, on_bound: impl FnOnce()) -> Result<()> {
        let app = self.router();

        let notifier_config = self
            .config
            .notifier
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Notifier configuration not found in config"))?;

        let addr = format!("{}:{}", notifier_config.host, notifier_config.port);
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .context(format!("Failed to bind to {}", addr))?;

        on_bound();
        info!("WebSocket server listening on {}", addr);

        let shutdown = self.shutdown.clone();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await
            .context("WebSocket server error")?;

        Ok(())
    }
}

/// Shared application state
struct AppState {
    #[allow(dead_code)]
    notification_tx: broadcast::Sender<Notification>,
    subscriber_manager: Arc<SubscriberManager>,
    jwt_config: Arc<JwtConfig>,
    db_pool: PgPool,
}

struct VerifiedWsToken {
    workload_claims: Option<attune_common::auth::Claims>,
    recorded: Option<RecordedConnection>,
    identity_id: i64,
    token_type: TokenType,
    token_exp: i64,
    permission_set_refs: Vec<String>,
    sensor_trigger_refs: Vec<String>,
}

/// Immutable, per-connection authorization snapshot captured at WebSocket
/// upgrade time. Shared behind an `Arc` so that all of an identity's
/// connections reference the same snapshot and notification-visibility
/// decisions can be memoized once per distinct snapshot per notification.
#[derive(Clone)]
pub(crate) struct WebSocketAuthContext {
    pub(crate) workload_claims: Option<attune_common::auth::Claims>,
    pub(crate) recorded: Option<RecordedConnection>,
    pub(crate) identity_id: i64,
    pub(crate) token_type: TokenType,
    pub(crate) token_exp: i64,
    pub(crate) sensor_trigger_refs: Vec<String>,
    pub(crate) roles: Vec<String>,
    pub(crate) grants: Vec<Grant>,
    pub(crate) identity_attributes: HashMap<String, serde_json::Value>,
}

impl WebSocketAuthContext {
    /// Compute a stable 64-bit fingerprint over the full authorization content
    /// that influences a visibility decision (identity, token type, sensor
    /// trigger refs, grants, identity attributes).
    ///
    /// Two connections whose fingerprints match are guaranteed to produce the
    /// same visibility decision for a given notification, so the broadcast path
    /// evaluates authorization at most once per distinct fingerprint. Identical
    /// tokens (e.g. multiple browser tabs for the same identity) share a
    /// fingerprint and therefore a single evaluation.
    pub(crate) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(claims) = &self.workload_claims {
            serde_json::to_string(claims).ok().hash(&mut hasher);
        }
        self.identity_id.hash(&mut hasher);
        self.token_exp.hash(&mut hasher);
        if let Some(recorded) = &self.recorded {
            recorded.binding.execution_id.hash(&mut hasher);
            recorded.binding.admission_id.hash(&mut hasher);
            recorded.binding.attempt.hash(&mut hasher);
            recorded.binding.action_ref.hash(&mut hasher);
            recorded.binding.sponsor_identity_id.hash(&mut hasher);
            recorded.selected_refs().hash(&mut hasher);
        }
        // TokenType has no Hash impl; its Debug form is stable and distinct.
        format!("{:?}", self.token_type).hash(&mut hasher);
        for trigger_ref in &self.sensor_trigger_refs {
            trigger_ref.hash(&mut hasher);
        }
        // Grants are Serialize; a canonical JSON string captures their full
        // content. Order is stable because grants are built deterministically
        // from the identity's permission sets.
        if let Ok(grants_json) = serde_json::to_string(&self.grants) {
            grants_json.hash(&mut hasher);
        } else {
            // Fail closed on serialization error: perturb the fingerprint so
            // this snapshot is never memo-merged with another.
            self.grants.len().hash(&mut hasher);
            u64::MAX.hash(&mut hasher);
        }
        // Identity attributes live in a HashMap with non-deterministic
        // iteration order; sort keys for a stable fingerprint.
        let mut attribute_keys: Vec<&String> = self.identity_attributes.keys().collect();
        attribute_keys.sort();
        for key in attribute_keys {
            key.hash(&mut hasher);
            if let Some(value) = self.identity_attributes.get(key) {
                value.to_string().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Build a minimal authorization snapshot for tests.
    #[cfg(test)]
    pub(crate) fn test_context(
        identity_id: i64,
        token_type: TokenType,
        grants: Vec<Grant>,
    ) -> Self {
        Self {
            workload_claims: None,
            recorded: None,
            identity_id,
            token_type,
            token_exp: i64::MAX,
            sensor_trigger_refs: Vec::new(),
            roles: Vec::new(),
            grants,
            identity_attributes: HashMap::new(),
        }
    }
}

struct EffectiveAuthorizationContext {
    grants: Vec<Grant>,
    identity_attributes: HashMap<String, serde_json::Value>,
}

struct ClientMessageContext<'a> {
    subscriber_manager: &'a SubscriberManager,
    auth: &'a WebSocketAuthContext,
    db_pool: &'a PgPool,
    ctrl_tx: &'a mpsc::UnboundedSender<OutgoingFrame>,
}

/// Health check endpoint
async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

/// Stats endpoint
async fn stats_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let stats = serde_json::json!({
        "connected_clients": state.subscriber_manager.client_count(),
        "total_subscriptions": state.subscriber_manager.subscription_count(),
    });
    (StatusCode::OK, Json(stats))
}

/// Extract a WebSocket JWT from secure request metadata.
///
/// Non-browser clients should use `Authorization: Bearer <jwt>`. Browser
/// WebSocket clients cannot set arbitrary headers, so the web UI sends the JWT
/// as a secondary `Sec-WebSocket-Protocol` value:
/// `attune.v1, attune.jwt.<jwt>`. Tokens are intentionally not accepted via
/// query string because URLs are commonly logged by proxies and access logs.
fn extract_ws_token(headers: &HeaderMap) -> Option<String> {
    if let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_bearer_token)
    {
        return Some(token.to_string());
    }

    headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_token_subprotocol)
        .map(str::to_string)
}

fn parse_bearer_token(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.len() <= "Bearer ".len() || !value[..7].eq_ignore_ascii_case("Bearer ") {
        return None;
    }

    let token = value[7..].trim();
    (!token.is_empty()).then_some(token)
}

fn parse_token_subprotocol(value: &str) -> Option<&str> {
    value
        .split(',')
        .map(str::trim)
        .find_map(|protocol| protocol.strip_prefix(WS_TOKEN_PROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
}

/// Verify a token against the JWT config and ensure it's an allowed type.
///
/// Returns the verified WebSocket auth context seed on success, or an error
/// string suitable for logging/response on failure. Access, execution, and
/// sensor tokens are accepted.
fn verify_ws_token(
    token: &str,
    jwt_config: &JwtConfig,
) -> std::result::Result<VerifiedWsToken, &'static str> {
    let claims = validate_token(token, jwt_config).map_err(|_| "invalid_or_expired_token")?;
    let recorded =
        RecordedConnection::from_claims(&claims).map_err(|_| "invalid_recorded_authority")?;

    match claims.token_type {
        TokenType::Access | TokenType::Execution | TokenType::Sensor => {}
        TokenType::Refresh => return Err("refresh_tokens_not_allowed"),
        TokenType::Worker => return Err("worker_tokens_not_allowed"),
    }

    let identity_id: i64 = claims.sub.parse().map_err(|_| "invalid_subject_in_token")?;
    let permission_set_refs = if claims.token_type == TokenType::Execution {
        execution_permission_set_refs_from_claims(&claims)
    } else {
        Vec::new()
    };

    let sensor_trigger_refs = if claims.token_type == TokenType::Sensor {
        sensor_trigger_refs_from_claims(&claims)
    } else {
        Vec::new()
    };

    let sensor_workload = claims.token_type == TokenType::Sensor
        && claims
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.get("workload_fence").is_some());
    Ok(VerifiedWsToken {
        workload_claims: (sensor_workload
            || (claims.token_type == TokenType::Execution && recorded.is_none()))
        .then(|| claims.clone()),
        recorded,
        identity_id,
        token_type: claims.token_type,
        token_exp: claims.exp,
        permission_set_refs,
        sensor_trigger_refs,
    })
}

fn execution_permission_set_refs_from_claims(claims: &attune_common::auth::Claims) -> Vec<String> {
    claims
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("permission_set_refs"))
        .and_then(serde_json::Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != STANDARD_EXECUTION_ACCESS_REF)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn sensor_trigger_refs_from_claims(claims: &attune_common::auth::Claims) -> Vec<String> {
    claims
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("trigger_types"))
        .and_then(serde_json::Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns true if the token's `exp` (Unix seconds) has been reached or
/// exceeded relative to `now`. An `exp` of `0` (or any non-positive value) is
/// treated as already expired — defence in depth against malformed claims
/// reaching this function.
fn is_token_expired(exp: i64, now: i64) -> bool {
    if exp <= 0 {
        return true;
    }
    now >= exp
}

/// Decide whether the connecting identity is allowed to subscribe to `filter`.
///
/// `User(other_id)` filters require either self-subscription
/// (`other_id == identity_id`) or that the identity holds the `admin` role.
async fn filter_allowed_for_identity(
    filter: &SubscriptionFilter,
    context: AuthorizationContext,
    token_type: &TokenType,
    sensor_trigger_refs: &[String],
    roles: &[String],
    grants: &[Grant],
    db_pool: &PgPool,
) -> bool {
    let identity_id = context.identity_id;
    if *token_type == TokenType::Sensor {
        return match filter {
            SubscriptionFilter::TriggerRef(trigger_ref) => sensor_trigger_refs
                .iter()
                .any(|allowed_ref| allowed_ref == trigger_ref),
            _ => false,
        };
    }

    match filter {
        SubscriptionFilter::User(target_id) => *target_id == identity_id || is_admin(roles),
        SubscriptionFilter::All => {
            is_admin(roles)
                || [
                    Resource::Events,
                    Resource::Enforcements,
                    Resource::Executions,
                    Resource::Rules,
                ]
                .into_iter()
                .all(|resource| has_stream_read_access(grants, token_type, resource, identity_id))
        }
        SubscriptionFilter::EntityType(entity_type) => entity_type_resource(entity_type)
            .is_some_and(|resource| {
                has_stream_read_access(grants, token_type, resource, identity_id)
            }),
        SubscriptionFilter::Entity {
            entity_type,
            entity_id,
        } => {
            let Some(resource) = entity_type_resource(entity_type) else {
                return false;
            };
            if allows_baseline_collection_read(token_type, resource) {
                return true;
            }
            let Ok(mut connection) = db_pool.acquire().await else {
                return false;
            };
            if let Some(target) = queue_visibility_target(entity_type, *entity_id) {
                return queue_notification_readable(
                    &mut connection,
                    grants,
                    context,
                    token_type,
                    target,
                    None,
                )
                .await
                .unwrap_or(false);
            }
            if entity_type == "inquiry" {
                return inquiry_readable(&mut connection, grants, context, token_type, *entity_id)
                    .await
                    .unwrap_or(false);
            }
            let Some(ctx) =
                operational_entity_context(&mut connection, context, entity_type, *entity_id)
                    .await
                    .ok()
                    .flatten()
            else {
                return false;
            };
            has_operational_read(grants, resource, ctx)
        }
        SubscriptionFilter::NotificationType(notification_type) => {
            notification_type_resource(notification_type).is_some_and(|resource| {
                has_stream_read_access(grants, token_type, resource, identity_id)
            })
        }
        SubscriptionFilter::TriggerRef(_) => is_admin(roles),
    }
}

fn allows_baseline_collection_read(token_type: &TokenType, resource: Resource) -> bool {
    *token_type == TokenType::Access
        && matches!(
            resource,
            Resource::Executions | Resource::Events | Resource::Enforcements | Resource::Artifacts
        )
}

fn has_stream_read_access(
    grants: &[Grant],
    token_type: &TokenType,
    resource: Resource,
    identity_id: i64,
) -> bool {
    // Admission to an inquiry stream is not a read grant: Access identities
    // may be participants; each delivered inquiry checks persisted membership.
    (*token_type == TokenType::Access && resource == Resource::Inquiries)
        || (resource == Resource::QueueItems && resource_action_grant_exists(grants, Resource::Queues, Action::Read))
        || allows_baseline_collection_read(token_type, resource)
        // A stream may select many targets; scoped grants are checked again for
        // each concrete notification, never against an empty target context.
        || (matches!(resource, Resource::Queues | Resource::QueueItems | Resource::Inquiries)
            && resource_action_grant_exists(grants, resource, Action::Read))
        || has_operational_read(grants, resource, AuthorizationContext::new(identity_id))
}

fn has_operational_read(
    grants: &[Grant],
    resource: Resource,
    context: AuthorizationContext,
) -> bool {
    grants
        .iter()
        .any(|grant| grant.allows(resource, Action::Read, &context))
}

fn entity_type_resource(entity_type: &str) -> Option<Resource> {
    match entity_type {
        "event" => Some(Resource::Events),
        "enforcement" => Some(Resource::Enforcements),
        "execution" => Some(Resource::Executions),
        "artifact" => Some(Resource::Artifacts),
        "rule_lifecycle" => Some(Resource::Rules),
        "work_queue" => Some(Resource::Queues),
        "work_queue_item" => Some(Resource::QueueItems),
        "inquiry" => Some(Resource::Inquiries),
        _ => None,
    }
}

// Exact publisher catalog: new streams must acquire an explicit authorization
// mapping before they can be subscribed to or delivered.
fn notification_entity_type(notification_type: &str) -> Option<&'static str> {
    match notification_type {
        "event_created" => Some("event"),
        "enforcement_created" | "enforcement_status_changed" => Some("enforcement"),
        "execution_created" | "execution_status_changed" | "workflow_execution_status_changed" => {
            Some("execution")
        }
        "artifact_created" | "artifact_updated" => Some("artifact"),
        "rule_lifecycle_changed" => Some("rule_lifecycle"),
        "work_queue_created" | "work_queue_updated" => Some("work_queue"),
        "work_queue_item_created" | "work_queue_item_updated" => Some("work_queue_item"),
        "inquiry_created" | "inquiry_responded" | "inquiry_timeout" => Some("inquiry"),
        _ => None,
    }
}

fn notification_type_resource(notification_type: &str) -> Option<Resource> {
    entity_type_resource(notification_entity_type(notification_type)?)
}

async fn operational_entity_context(
    connection: &mut PgConnection,
    mut ctx: AuthorizationContext,
    entity_type: &str,
    entity_id: i64,
) -> attune_common::Result<Option<AuthorizationContext>> {
    ctx.target_id = Some(entity_id);

    match entity_type {
        "event" => {
            let Some(event) = EventRepository::find_by_id(connection, entity_id).await? else {
                return Ok(None);
            };
            ctx.target_ref = Some(event.trigger_ref.clone());
            ctx.pack_ref = event
                .trigger_ref
                .split_once('.')
                .map(|(pack, _)| pack.to_string());
        }
        "enforcement" => {
            let Some(enforcement) =
                EnforcementRepository::find_by_id(connection, entity_id).await?
            else {
                return Ok(None);
            };
            ctx.target_ref = Some(enforcement.rule_ref.clone());
            ctx.pack_ref = enforcement
                .rule_ref
                .split_once('.')
                .map(|(pack, _)| pack.to_string());
        }
        "execution" => {
            let Some(execution) = ExecutionRepository::find_by_id(connection, entity_id).await?
            else {
                return Ok(None);
            };
            ctx.target_ref = Some(execution.action_ref.clone());
            ctx.pack_ref = execution
                .action_ref
                .split_once('.')
                .map(|(pack, _)| pack.to_string());
            ctx.owner_identity_id = execution.executor;
            ctx.execution_owner_identity_id = execution.executor;
        }
        "artifact" => {
            let Some(artifact) = ArtifactRepository::find_by_id(connection, entity_id).await?
            else {
                return Ok(None);
            };
            ctx.target_ref = Some(artifact.r#ref.clone());
            ctx.owner_type = Some(artifact.scope);
            ctx.owner_ref = Some(artifact.owner.clone());
            ctx.visibility = Some(artifact.visibility);
            if let Ok(owner_id) = artifact.owner.parse::<i64>() {
                ctx.owner_identity_id = Some(owner_id);
            }
            ctx.pack_ref = match artifact.scope {
                attune_common::models::enums::OwnerType::Pack => Some(artifact.owner),
                attune_common::models::enums::OwnerType::Action
                | attune_common::models::enums::OwnerType::Sensor => artifact
                    .owner
                    .split_once('.')
                    .map(|(pack, _)| pack.to_string()),
                _ => None,
            };
        }
        "rule_lifecycle" => {
            let Some(rule) = RuleRepository::find_by_id(connection, entity_id).await? else {
                return Ok(None);
            };
            ctx.target_ref = Some(rule.r#ref.clone());
            ctx.pack_ref = Some(rule.pack_ref.clone());
        }
        _ => return Ok(None),
    }

    Ok(Some(ctx))
}

/// Fan a single notification out to every subscribed connection, evaluating
/// notification-visibility **once per distinct authorization fingerprint**.
///
/// Filter matching runs per subscriber. The memoized authorization uses the
/// connection's snapshot and precedes enqueue. Access delivery independently
/// authorizes each ready socket against current authority.
pub async fn dispatch_notification(
    subscriber_manager: &SubscriberManager,
    db_pool: &PgPool,
    notification: Notification,
) {
    let notification_for_auth = notification.clone();
    let db_pool = db_pool.clone();
    dispatch_with_authorizer(subscriber_manager, notification, move |auth| {
        let notification = notification_for_auth.clone();
        let db_pool = db_pool.clone();
        async move {
            HotPath::new(Some(&notification), &auth)
                .measure(
                    "fanout_visibility",
                    notification_allowed_for_identity(&notification, &auth, &db_pool),
                )
                .await
        }
    })
    .await;
}

/// Core fan-out with per-fingerprint memoization of the authorization decision.
///
/// `authorize` is invoked at most once per distinct `auth_fingerprint` for this
/// notification; the result is cached and reused for every other connection
/// that shares the fingerprint (e.g. an identity's other tabs). Split out from
/// [`dispatch_notification`] so tests can inject a counting authorizer without a
/// database.
async fn dispatch_with_authorizer<F, Fut>(
    subscriber_manager: &SubscriberManager,
    notification: Notification,
    authorize: F,
) where
    F: Fn(Arc<WebSocketAuthContext>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = hot_path::start();
    let candidates = subscriber_manager.collect_delivery_candidates(&notification);
    let candidate_count = candidates.len();
    let match_us = hot_path::elapsed_us(start);
    if candidates.is_empty() {
        return;
    }

    // Memoize the authorization decision per distinct auth fingerprint so each
    // identity is evaluated at most once for this notification.
    let mut decision_cache: HashMap<u64, bool> = HashMap::new();
    let mut evaluations = 0usize;
    let mut sent_count = 0usize;
    let mut to_remove = Vec::new();

    for candidate in candidates {
        let allowed = match decision_cache.get(&candidate.auth_fingerprint) {
            Some(decision) => *decision,
            None => {
                let decision = authorize(candidate.auth.clone()).await;
                decision_cache.insert(candidate.auth_fingerprint, decision);
                evaluations += 1;
                decision
            }
        };

        if !allowed {
            continue;
        }

        let mut delivery = notification.clone();
        if let Some(payload) = delivery.payload.as_object_mut() {
            payload.remove("trace_tag");
        }
        if candidate.auth.recorded.is_some() {
            // Runtime notifications are invalidation hints, never an alternate
            // plaintext result/configuration delivery channel.
            delivery.payload = serde_json::json!({"auth_mode": "deferred"});
            delivery.user_id = None;
            if notification.entity_type == "event" {
                if let Some(created) = notification.payload.get("created") {
                    delivery.payload["created"] = created.clone();
                }
            }
        }
        if candidate.auth.token_type == TokenType::Sensor
            && notification.notification_type == "rule_lifecycle_changed"
        {
            let mut metadata = serde_json::Map::new();
            if let Some(payload) = notification.payload.as_object() {
                for field in [
                    "event_type",
                    "rule_id",
                    "rule_ref",
                    "trigger_ref",
                    "old_trigger_ref",
                    "enabled",
                ] {
                    if let Some(value) = payload.get(field) {
                        metadata.insert(field.to_string(), value.clone());
                    }
                }
            }
            // Plaintext configurations must cross the workload-fenced API
            // boundary, where the original generation validates and records them.
            metadata.insert(
                "auth_mode".to_string(),
                serde_json::Value::String("deferred".into()),
            );
            delivery.payload = serde_json::Value::Object(metadata);
        }
        match candidate.tx.send(delivery) {
            Ok(()) => sent_count += 1,
            Err(_) => to_remove.push(candidate.client_id),
        }
    }

    for client_id in to_remove {
        subscriber_manager.unregister(&client_id);
    }

    debug!(
        target: "attune_notifier::hot_path",
        stage = "fanout",
        notification_type = %notification.notification_type,
        entity_type = %notification.entity_type,
        candidates = candidate_count,
        sent = sent_count,
        authorization_evaluations = evaluations,
        subscription_match_us = match_us,
        elapsed_us = hot_path::elapsed_us(start),
        "Notifier hot path"
    );
}

async fn notification_allowed_for_identity(
    notification: &Notification,
    auth: &WebSocketAuthContext,
    db_pool: &PgPool,
) -> bool {
    if !notification_matches_identity(notification, auth) {
        return false;
    }
    if let Some(recorded) = &auth.recorded {
        return recorded.permits(db_pool, notification).await;
    }
    if auth.token_type == TokenType::Sensor {
        return notification.notification_type == "rule_lifecycle_changed"
            && notification
                .payload
                .get("trigger_ref")
                .and_then(|value| value.as_str())
                .is_some_and(|trigger_ref| {
                    auth.sensor_trigger_refs
                        .iter()
                        .any(|allowed_ref| allowed_ref == trigger_ref)
                });
    }
    if let Some(allowed) = unfiltered_notification_visibility(notification, auth) {
        return allowed;
    }

    let Ok(mut connection) = db_pool.acquire().await else {
        return false;
    };
    notification_readable_on(notification, auth, &mut connection, None)
        .await
        .unwrap_or(false)
}

fn notification_matches_identity(notification: &Notification, auth: &WebSocketAuthContext) -> bool {
    !is_token_expired(auth.token_exp, chrono::Utc::now().timestamp())
        && notification_entity_type(&notification.notification_type)
            == Some(notification.entity_type.as_str())
}

fn unfiltered_notification_visibility(
    notification: &Notification,
    auth: &WebSocketAuthContext,
) -> Option<bool> {
    let resource = match notification.entity_type.as_str() {
        "event" => Resource::Events,
        "enforcement" => Resource::Enforcements,
        _ => return None,
    };
    if has_unconstrained_resource_action(&auth.grants, resource, Action::Read) {
        return Some(true);
    }
    if auth.token_type != TokenType::Access
        && !resource_action_grant_exists(&auth.grants, resource, Action::Read)
    {
        return Some(false);
    }
    None
}

struct LockedQueueVisibility<'a> {
    queue: &'a WorkQueueVisibility,
    roles: &'a [String],
}

async fn notification_readable_on(
    notification: &Notification,
    auth: &WebSocketAuthContext,
    connection: &mut PgConnection,
    locked_queue: Option<LockedQueueVisibility<'_>>,
) -> attune_common::Result<bool> {
    if !notification_matches_identity(notification, auth) {
        return Ok(false);
    }
    if let Some(allowed) = unfiltered_notification_visibility(notification, auth) {
        return Ok(allowed);
    }

    let context = notification_context(auth);
    let entity_id = notification.entity_id;
    match notification.entity_type.as_str() {
        "execution" => Ok(
            readable_execution_notification(auth, connection, notification)
                .await?
                .is_some(),
        ),
        "event" => {
            let visibility = event_visibility_filter_from_grants(
                &auth.grants,
                auth.token_type == TokenType::Access,
            );
            let Some(created) = notification.event_created_at() else {
                return Ok(false);
            };
            Ok(!EventRepository::visible_identities(
                connection,
                &[(entity_id, created)],
                &visibility,
            )
            .await?
            .is_empty())
        }
        "enforcement" => {
            let visibility = enforcement_visibility_filter_from_grants(&auth.grants);
            EnforcementRepository::is_visible(connection, entity_id, &visibility).await
        }
        "artifact" => artifact_notification_readable(auth, connection, entity_id).await,
        "rule_lifecycle" => {
            let Some(context) =
                operational_entity_context(connection, context, "rule_lifecycle", entity_id)
                    .await?
            else {
                return Ok(false);
            };
            Ok(has_operational_read(&auth.grants, Resource::Rules, context))
        }
        "inquiry" => {
            inquiry_readable(
                connection,
                &auth.grants,
                context,
                &auth.token_type,
                entity_id,
            )
            .await
        }
        entity_type => match queue_visibility_target(entity_type, entity_id) {
            Some(target) => {
                queue_notification_readable(
                    connection,
                    &auth.grants,
                    context,
                    &auth.token_type,
                    target,
                    locked_queue,
                )
                .await
            }
            None => Ok(false),
        },
    }
}

fn queue_visibility_target(entity_type: &str, id: i64) -> Option<QueueVisibilityTarget> {
    match entity_type {
        "work_queue" => Some(QueueVisibilityTarget::Queue(id)),
        "work_queue_item" => Some(QueueVisibilityTarget::Item(id)),
        _ => None,
    }
}

async fn queue_notification_readable(
    connection: &mut PgConnection,
    grants: &[Grant],
    mut context: AuthorizationContext,
    token_type: &TokenType,
    target: QueueVisibilityTarget,
    locked: Option<LockedQueueVisibility<'_>>,
) -> attune_common::Result<bool> {
    let loaded;
    let queue = if let Some(locked) = &locked {
        locked.queue
    } else {
        let Some(queue) = WorkQueueRepository::find_visibility_target(connection, target).await?
        else {
            return Ok(false);
        };
        loaded = queue;
        &loaded
    };
    context.target_id = Some(queue.id);
    context.target_ref = Some(queue.reference.clone());
    context.pack_ref = queue.pack_ref.clone();
    if let Some(locked) = locked {
        context.managing_pack_id = queue.managing_pack_id;
        IamOwnershipRepository::lock_queue_pack_ownership(connection, &mut context, locked.roles)
            .await?;
    } else {
        context.managing_pack_id = IamOwnershipRepository::component_pack(
            &mut *connection,
            ComponentTarget::Queue,
            queue.id,
        )
        .await?;
        IamOwnershipRepository::populate_pack_owner(
            &mut *connection,
            Resource::Queues,
            &mut context,
        )
        .await?;
        IamOwnershipRepository::populate_pack_role_membership(
            connection,
            Resource::Queues,
            &mut context,
            *token_type == TokenType::Access,
        )
        .await?;
    }
    let is_item = matches!(target, QueueVisibilityTarget::Item(_));
    Ok(queue_notification_visible(queue, grants, &context, is_item)
        && ((is_item && has_operational_read(grants, Resource::QueueItems, context.clone()))
            || has_operational_read(grants, Resource::Queues, context)))
}

// Subscription admission and delivery must use the same private-queue predicate:
// otherwise success/error at entity subscription is an existence oracle.
fn queue_notification_visible(
    queue: &WorkQueueVisibility,
    grants: &[Grant],
    context: &AuthorizationContext,
    is_item: bool,
) -> bool {
    // Notifier clients do not have a referencing pack.
    queue.reference_visibility == ActionReferenceVisibility::Public
        || [Action::Update, Action::Delete].into_iter().any(|action| {
            grants
                .iter()
                .any(|grant| grant.allows(Resource::Queues, action, context))
        })
        || (is_item
            && grants.iter().any(|grant| {
                grant.constraints.as_ref().is_some_and(|c| {
                    c.ids.as_ref().is_some_and(|ids| ids.contains(&queue.id))
                        || c.refs
                            .as_ref()
                            .is_some_and(|refs| refs.contains(&queue.reference))
                        || c.pack_refs.as_ref().is_some_and(|refs| {
                            queue.pack_ref.as_ref().is_some_and(|p| refs.contains(p))
                        })
                }) && grant.allows(Resource::QueueItems, Action::Read, context)
            }))
}

async fn inquiry_readable(
    connection: &mut PgConnection,
    grants: &[Grant],
    mut context: AuthorizationContext,
    token_type: &TokenType,
    inquiry_id: i64,
) -> attune_common::Result<bool> {
    let Some(inquiry) = InquiryRepository::find_by_id(&mut *connection, inquiry_id).await? else {
        return Ok(false);
    };
    let execution =
        ExecutionRepository::find_by_id(connection, inquiry.created_by_execution).await?;
    if *token_type == TokenType::Access
        && (inquiry.assigned_to == Some(context.identity_id)
            || execution
                .as_ref()
                .is_some_and(|row| row.executor == Some(context.identity_id)))
    {
        return Ok(true);
    }

    context.target_id = Some(inquiry_id);
    context.target_ref = Some(format!("inquiry:{inquiry_id}"));
    if let Some(execution) = execution {
        context.pack_ref = execution
            .action_ref
            .split_once('.')
            .map(|(pack, _)| pack.to_string());
        context.owner_identity_id = execution.executor;
        context.execution_owner_identity_id = execution.executor;
    }
    Ok(has_operational_read(grants, Resource::Inquiries, context))
}

fn resource_action_grant_exists(grants: &[Grant], resource: Resource, action: Action) -> bool {
    grants
        .iter()
        .any(|grant| grant.resource == resource && grant.actions.contains(&action))
}

fn constraints_are_effectively_unscoped(constraints: &GrantConstraints) -> bool {
    constraints.pack_owner.is_none()
        && constraints.pack_state.is_none()
        && constraints.managing_pack_id.is_none()
        && constraints.pack_refs.is_none()
        && constraints.owner.is_none()
        && constraints.owner_types.is_none()
        && constraints.owner_refs.is_none()
        && constraints.visibility.is_none()
        && constraints.execution_scope.is_none()
        && constraints.refs.is_none()
        && constraints.ids.is_none()
        && constraints.encrypted.is_none()
        && constraints.attributes.is_none()
}

fn has_unconstrained_resource_action(grants: &[Grant], resource: Resource, action: Action) -> bool {
    grants.iter().any(|grant| {
        grant.resource == resource
            && grant.actions.contains(&action)
            && match grant.constraints.as_ref() {
                None => true,
                Some(constraints) => constraints_are_effectively_unscoped(constraints),
            }
    })
}

fn constraints_supported_for_visibility_projection(constraints: &GrantConstraints) -> bool {
    constraints.pack_owner.is_none()
        && constraints.pack_state.is_none()
        && constraints.owner.is_none()
        && constraints.owner_types.is_none()
        && constraints.owner_refs.is_none()
        && constraints.visibility.is_none()
        && constraints.execution_scope.is_none()
        && constraints.encrypted.is_none()
        && constraints.attributes.is_none()
}

fn build_visibility_read_scope(
    grants: &[Grant],
    resource: Resource,
    action: Action,
    include_public: bool,
) -> VisibilityReadScope {
    let mut scope = VisibilityReadScope {
        include_public,
        ..Default::default()
    };

    for grant in grants {
        if grant.resource != resource || !grant.actions.contains(&action) {
            continue;
        }

        let Some(constraints) = grant.constraints.as_ref() else {
            scope.unconstrained = true;
            scope.grants.clear();
            break;
        };
        if constraints_are_effectively_unscoped(constraints) {
            scope.unconstrained = true;
            scope.grants.clear();
            break;
        }
        if !constraints_supported_for_visibility_projection(constraints) {
            continue;
        }
        if constraints.ids.as_ref().is_some_and(Vec::is_empty)
            || constraints.refs.as_ref().is_some_and(Vec::is_empty)
            || constraints.pack_refs.as_ref().is_some_and(Vec::is_empty)
        {
            continue;
        }

        let projection = VisibilityGrantFilter {
            managing_pack_id: constraints.managing_pack_id,
            ids: constraints.ids.clone().unwrap_or_default(),
            refs: constraints.refs.clone().unwrap_or_default(),
            pack_refs: constraints.pack_refs.clone().unwrap_or_default(),
        };
        if projection.managing_pack_id.is_none()
            && projection.ids.is_empty()
            && projection.refs.is_empty()
            && projection.pack_refs.is_empty()
        {
            continue;
        }
        scope.grants.push(projection);
    }

    scope
}

fn event_visibility_filter_from_grants(
    grants: &[Grant],
    include_public_trigger_scope: bool,
) -> EventVisibilityFilter {
    EventVisibilityFilter {
        event_scope: resource_action_grant_exists(grants, Resource::Events, Action::Read)
            .then(|| build_visibility_read_scope(grants, Resource::Events, Action::Read, false)),
        rule_scope: build_visibility_read_scope(grants, Resource::Rules, Action::Read, false),
        trigger_scope: build_visibility_read_scope(
            grants,
            Resource::Triggers,
            Action::Read,
            include_public_trigger_scope,
        ),
    }
}

fn enforcement_visibility_filter_from_grants(grants: &[Grant]) -> EnforcementVisibilityFilter {
    EnforcementVisibilityFilter {
        enforcement_scope: resource_action_grant_exists(
            grants,
            Resource::Enforcements,
            Action::Read,
        )
        .then(|| build_visibility_read_scope(grants, Resource::Enforcements, Action::Read, false)),
        rule_scope: build_visibility_read_scope(grants, Resource::Rules, Action::Read, false),
    }
}

fn notification_context(auth: &WebSocketAuthContext) -> AuthorizationContext {
    let mut context = AuthorizationContext::new(auth.identity_id);
    context.identity_attributes = auth.identity_attributes.clone();
    context
}

async fn readable_execution_notification(
    auth: &WebSocketAuthContext,
    connection: &mut PgConnection,
    notification: &Notification,
) -> attune_common::Result<Option<ExecutionNotificationRow>> {
    if !notification_matches_identity(notification, auth) {
        return Ok(None);
    }
    let timing = HotPath::new(Some(notification), auth);
    let Some(execution) = timing
        .measure(
            "execution_row",
            ExecutionRepository::find_notification_row(connection, notification.entity_id),
        )
        .await?
    else {
        return Ok(None);
    };
    let (anchor_id, action_ref, ancestor_ids) = if execution.parent.is_some() {
        let lineage = timing
            .measure(
                "execution_lineage",
                ExecutionRepository::find_notification_authorization_lineage(
                    &mut *connection,
                    execution.id,
                ),
            )
            .await?;
        let Some(lineage) = lineage else {
            return Ok(None);
        };
        (
            lineage.anchor_id,
            lineage.anchor_action_ref,
            lineage.ancestor_identity_ids,
        )
    } else {
        (execution.id, execution.action_ref.clone(), Vec::new())
    };

    let mut context = notification_context(auth);
    context.target_id = Some(anchor_id);
    context.target_ref = Some(action_ref.clone());
    context.pack_ref = action_ref.split_once('.').map(|(pack, _)| pack.to_string());
    context.owner_identity_id = execution.executor;
    context.execution_owner_identity_id = execution.executor;
    context.execution_ancestor_identity_ids = ancestor_ids;

    if has_operational_read(&auth.grants, Resource::Executions, context) {
        return Ok(Some(execution));
    }
    if auth.token_type != TokenType::Access {
        return Ok(None);
    }
    let is_public = timing
        .measure(
            "execution_action_visibility",
            ActionRepository::find_by_ref(connection, &action_ref),
        )
        .await?
        .is_some_and(|action| action.reference_visibility == ActionReferenceVisibility::Public);
    Ok(is_public.then_some(execution))
}

async fn artifact_notification_readable(
    auth: &WebSocketAuthContext,
    connection: &mut PgConnection,
    artifact_id: i64,
) -> attune_common::Result<bool> {
    if !matches!(auth.token_type, TokenType::Access | TokenType::Execution) {
        return Ok(false);
    }
    let read_ctx = ArtifactReadContext {
        identity_id: auth.identity_id,
        identity_attributes: auth.identity_attributes.clone(),
        grants: auth.grants.clone(),
    };
    ArtifactRepository::is_readable(connection, artifact_id, &read_ctx).await
}

/// Returns true if `roles` contains the admin role.
fn is_admin(roles: &[String]) -> bool {
    roles.iter().any(|r| r == ADMIN_ROLE)
}

/// WebSocket handler - validates JWT then upgrades HTTP connection to WebSocket
async fn websocket_handler(
    ws: WebSocketUpgrade,
    Query(_query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> axum::response::Response {
    let token = match extract_ws_token(&headers) {
        Some(t) => t,
        None => {
            warn!(
                "WebSocket upgrade rejected: missing token in Authorization header or WebSocket subprotocol"
            );
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "missing_token"})),
            )
                .into_response();
        }
    };

    let verified_token = match verify_ws_token(&token, &state.jwt_config) {
        Ok(v) => v,
        Err(reason) => {
            warn!(reason = %reason, "WebSocket upgrade rejected: token validation failed");
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": reason})),
            )
                .into_response();
        }
    };

    // Defence in depth: `validate_token` already enforces `exp`, but reject
    // explicitly here so logic downstream can rely on a non-expired token.
    let now = chrono::Utc::now().timestamp();
    if is_token_expired(verified_token.token_exp, now) {
        warn!(
            identity_id = verified_token.identity_id,
            token_exp = verified_token.token_exp,
            now,
            "WebSocket upgrade rejected: token already expired"
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid_or_expired_token"})),
        )
            .into_response();
    }

    // Look up role assignments for the connecting identity. Fail-closed on DB
    // errors — a flaky DB must not silently grant admin privileges.
    let roles = if verified_token.recorded.is_some() {
        Vec::new()
    } else {
        match IdentityRoleAssignmentRepository::find_role_names_by_identity(
            &state.db_pool,
            verified_token.identity_id,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                error!(
                    identity_id = verified_token.identity_id,
                    error = %e,
                    "WebSocket upgrade rejected: failed to look up identity roles"
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "role_lookup_failed"})),
                )
                    .into_response();
            }
        }
    };
    if !workload_source_is_live(&state.db_pool, &verified_token.workload_claims).await {
        let error = match verified_token.token_type {
            TokenType::Sensor => "sensor_generation_unavailable",
            _ => "delegated_authority_unavailable",
        };
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error":error})),
        )
            .into_response();
    }
    let effective_authz = if let Some(recorded) = &verified_token.recorded {
        if !recorded.is_live(&state.db_pool).await {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "recorded_authority_unavailable"})),
            )
                .into_response();
        }
        EffectiveAuthorizationContext {
            grants: Vec::new(),
            identity_attributes: HashMap::new(),
        }
    } else {
        match load_effective_grants(
            &state.db_pool,
            verified_token.identity_id,
            verified_token.token_type.clone(),
            &roles,
            &verified_token.permission_set_refs,
        )
        .await
        {
            Ok(grants) => grants,
            Err(e) => {
                error!(
                    identity_id = verified_token.identity_id,
                    error = %e,
                    "WebSocket upgrade rejected: failed to load permission grants"
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "permission_lookup_failed"})),
                )
                    .into_response();
            }
        }
    };

    let auth = WebSocketAuthContext {
        workload_claims: verified_token.workload_claims,
        recorded: verified_token.recorded,
        identity_id: verified_token.identity_id,
        token_type: verified_token.token_type,
        token_exp: verified_token.token_exp,
        sensor_trigger_refs: verified_token.sensor_trigger_refs,
        roles,
        grants: effective_authz.grants,
        identity_attributes: effective_authz.identity_attributes,
    };

    debug!(
        identity_id = auth.identity_id,
        token_type = ?auth.token_type,
        roles = ?auth.roles,
        "WebSocket upgrade authorized"
    );

    ws.protocols([WS_SELECTED_PROTOCOL])
        .on_upgrade(move |socket| handle_websocket(socket, state, auth))
}

async fn load_effective_grants(
    db_pool: &PgPool,
    identity_id: i64,
    token_type: TokenType,
    roles: &[String],
    execution_permission_set_refs: &[String],
) -> Result<EffectiveAuthorizationContext> {
    let identity = IdentityRepository::find_by_id(db_pool, identity_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("identity not found"))?;
    if identity.frozen {
        return Err(anyhow::anyhow!("identity frozen"));
    }
    let identity_attributes = match identity.attributes {
        serde_json::Value::Object(attrs) => attrs.into_iter().collect(),
        _ => HashMap::new(),
    };

    let mut permission_sets = match token_type {
        TokenType::Access => {
            let mut sets = PermissionSetRepository::find_by_identity(db_pool, identity_id).await?;
            sets.extend(PermissionSetRepository::find_by_roles(db_pool, roles).await?);
            sets
        }
        TokenType::Execution => {
            let named = attune_common::delegation::named_refs(execution_permission_set_refs)?;
            let authority =
                attune_common::delegation::DelegationAuthority::load(db_pool, identity_id).await?;
            authority.require_refs(db_pool, &named).await?;
            PermissionSetRepository::find_by_refs(db_pool, execution_permission_set_refs).await?
        }
        _ => Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    permission_sets.retain(|permission_set| seen.insert(permission_set.id));

    let mut grants = Vec::new();
    for permission_set in permission_sets {
        let set_grants: Vec<Grant> =
            serde_json::from_value(permission_set.grants).with_context(|| {
                format!("invalid grants in permission set {}", permission_set.r#ref)
            })?;
        grants.extend(set_grants);
    }

    Ok(EffectiveAuthorizationContext {
        grants,
        identity_attributes,
    })
}

/// Handle individual WebSocket connection
async fn handle_websocket(socket: WebSocket, state: Arc<AppState>, auth: WebSocketAuthContext) {
    let client_id = state.subscriber_manager.generate_client_id();
    info!(
        "New WebSocket connection: {} (identity_id={}, roles={:?})",
        client_id, auth.identity_id, auth.roles
    );

    // Share the immutable auth snapshot across the subscriber registry and the
    // connection loop. Recorded notifications are authorized again by the
    // writer after dequeue and actual socket readiness.
    let auth = Arc::new(auth);

    // Own the unsplit sink in this loop. SplitSink::poll_ready only reserves its
    // intermediary slot; it cannot fence the actual socket readiness wait.
    let mut socket = socket;

    // Create channel for sending notifications to this client
    let (tx, mut rx) = mpsc::unbounded_channel::<Notification>();

    // Register the subscriber with the verified identity. The broadcast path
    // uses the stored auth snapshot to authorize deliveries once per identity.
    state
        .subscriber_manager
        .register(client_id.clone(), auth.clone(), tx);

    // Send welcome message
    let welcome = ClientMessage::Welcome {
        client_id: client_id.clone(),
        message: "Connected to Attune Notifier".to_string(),
    };
    if !send_checked_frame(
        &mut socket,
        &state.db_pool,
        &auth,
        OutgoingFrame::Message(welcome),
    )
    .await
    {
        state.subscriber_manager.unregister(&client_id);
        return;
    }

    // Channel for control messages (errors, close frames, etc.) the receive
    // loop wants to push back to the client. Multiplexed with the
    // notification stream by this connection loop.
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<OutgoingFrame>();

    // Handle incoming messages from client (subscriptions, etc.) and
    // periodically check that the access token is still valid. The
    // periodic-tick interval is short enough that connections are torn down
    // promptly after `exp`, but long enough not to thrash.
    let mut exp_interval = tokio::time::interval(TOKEN_EXPIRATION_CHECK_INTERVAL);
    // Skip the immediate first tick — we already verified `exp` at upgrade time.
    exp_interval.tick().await;
    loop {
        tokio::select! {
            notification = rx.recv() => {
                let Some(notification) = notification else { break; };
                if !send_checked_frame(&mut socket, &state.db_pool, &auth,
                    OutgoingFrame::Message(ClientMessage::Notification(notification))).await { break; }
            }
            frame = ctrl_rx.recv() => {
                let Some(frame) = frame else { break; };
                if !send_checked_frame(&mut socket, &state.db_pool, &auth, frame).await { break; }
            }
            _ = exp_interval.tick() => {
                let now = chrono::Utc::now().timestamp();
                if is_token_expired(auth.token_exp, now)
                    || !workload_source_is_live(&state.db_pool, &auth.workload_claims).await
                    || match &auth.recorded {
                        Some(recorded) => !recorded.is_live(&state.db_pool).await,
                        None => false,
                    } {
                    info!(
                        "WebSocket connection {} closed due to expired token",
                        client_id
                    );
                    let _ = send_checked_frame(&mut socket, &state.db_pool, &auth,
                        OutgoingFrame::Close {
                            code: CLOSE_CODE_TOKEN_EXPIRED,
                            reason: "authorization no longer valid".into(),
                        }).await;
                    break;
                }
            }
            maybe_msg = socket.next() => {
                let msg = match maybe_msg {
                    Some(m) => m,
                    None => break,
                };
                match msg {
                    Ok(Message::Text(text)) => {
                        let ctx = ClientMessageContext {
                            subscriber_manager: &state.subscriber_manager,
                            auth: auth.as_ref(),
                            db_pool: &state.db_pool,
                            ctrl_tx: &ctrl_tx,
                        };
                        handle_client_message(&client_id, &text, &ctx).await;
                    }
                    Ok(Message::Binary(_)) => {
                        warn!("Received binary message from {}, ignoring", client_id);
                    }
                    Ok(Message::Close(_)) => {
                        info!("Client {} closed connection", client_id);
                        break;
                    }
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {
                        // Handled automatically by axum
                    }
                    Err(e) => {
                        error!("WebSocket error for {}: {}", client_id, e);
                        break;
                    }
                }
            }
        }
    }

    // Clean up
    state.subscriber_manager.unregister(&client_id);
    info!("WebSocket connection closed: {}", client_id);
}

async fn workload_source_is_live(
    pool: &PgPool,
    claims: &Option<attune_common::auth::Claims>,
) -> bool {
    let Some(claims) = claims else {
        return true;
    };
    if claims.token_type == TokenType::Sensor {
        let (Ok(fence), Ok(sensor), Ok(pack)) = (
            claims.sensor_workload_fence(),
            claims.sensor_ref(),
            claims.sensor_pack_ref(),
        ) else {
            return false;
        };
        return attune_common::repositories::SensorWorkloadRepository::is_current_fence_for_sensor_scope(
            pool, fence, sensor, pack,
        ).await.unwrap_or(false);
    }
    match pool.acquire().await {
        Ok(mut connection) => attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate_claims(&mut connection, claims).await.is_ok(),
        Err(_) => false,
    }
}

/// Check after dequeue AND actual socket readiness, not before a blocked writer.
async fn send_checked_frame(
    socket: &mut WebSocket,
    pool: &PgPool,
    auth: &WebSocketAuthContext,
    frame: OutgoingFrame,
) -> bool {
    use futures::Sink;
    use std::pin::Pin;
    if let OutgoingFrame::Close { code, reason } = frame {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })))
            .await;
        return false;
    }
    let OutgoingFrame::Message(message) = frame else {
        return false;
    };
    let notification = match &message {
        ClientMessage::Notification(notification) => Some(notification),
        _ => None,
    };
    let timing = HotPath::new(notification, auth);
    if timing
        .measure(
            "socket_ready",
            futures::future::poll_fn(|cx| Pin::new(&mut *socket).poll_ready(cx)),
        )
        .await
        .is_err()
    {
        return false;
    }
    let mut access_authorization_us = None;
    let mut execution = None;
    if auth.token_type == TokenType::Access {
        let start = hot_path::start();
        execution = match human_delivery::authorize_frame(pool, auth, &message).await {
            Ok(execution) => execution,
            Err(_) => {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: CLOSE_CODE_TOKEN_EXPIRED,
                        reason: "authorization no longer valid".into(),
                    })))
                    .await;
                return false;
            }
        };
        access_authorization_us = hot_path::elapsed_us(start);
    }
    if auth.workload_claims.is_some()
        && !timing
            .measure(
                "workload_source",
                workload_source_is_live(pool, &auth.workload_claims),
            )
            .await
    {
        return false;
    }
    let mut recorded_clock_us = None;
    if let Some(recorded) = &auth.recorded {
        let fence = match &message {
            ClientMessage::Notification(notification) => {
                timing
                    .measure(
                        "recorded_target",
                        recorded.notification_fence(pool, notification),
                    )
                    .await
            }
            _ => recorded.source_fence(pool).await,
        };
        let valid = if let Some(fence) = fence {
            match timing
                .measure("recorded_clock_acquire", pool.acquire())
                .await
            {
                Ok(mut connection) => {
                    let start = hot_path::start();
                    let valid = fence.ensure_fresh_on(&mut connection).await.is_ok();
                    recorded_clock_us = hot_path::elapsed_us(start);
                    valid
                }
                Err(_) => false,
            }
        } else {
            false
        };
        if !valid {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_CODE_TOKEN_EXPIRED,
                    reason: "authorization no longer valid".into(),
                })))
                .await;
            return false;
        }
    }
    if is_token_expired(auth.token_exp, chrono::Utc::now().timestamp()) {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: CLOSE_CODE_TOKEN_EXPIRED,
                reason: "token expired".into(),
            })))
            .await;
        return false;
    }
    let Ok(json) = timing.measure_sync("serialize", || {
        if let (Some(notification), Some(execution)) = (notification, execution) {
            let delivery = execution_summary_delivery(notification, execution)?;
            serde_json::to_string(&ClientMessage::Notification(delivery))
        } else {
            serde_json::to_string(&message)
        }
    }) else {
        return false;
    };
    // No await lies between the final DB-clock check and handing this frame to
    // the ready socket. Flush only transports an already-authorized frame.
    if Pin::new(&mut *socket)
        .start_send(Message::Text(json.into()))
        .is_err()
    {
        return false;
    }
    let flushed = timing.measure("socket_flush", socket.flush()).await.is_ok();
    timing.record_elapsed("access_authorization", access_authorization_us);
    timing.record_elapsed("recorded_clock", recorded_clock_us);
    flushed
}

fn execution_summary_delivery(
    notification: &Notification,
    execution: ExecutionNotificationRow,
) -> serde_json::Result<Notification> {
    let mut delivery = notification.clone();
    let mut payload = serde_json::to_value(execution)?;
    payload["entity_type"] = serde_json::json!("execution");
    payload["entity_id"] = serde_json::json!(notification.entity_id);
    payload["auth_mode"] = serde_json::json!("full");
    // The row may have advanced while the socket waited. Preserve the status
    // transition from this notification so status-filtered lists can count it.
    for key in ["status", "old_status"] {
        if let Some(status) = notification
            .payload
            .get(key)
            .and_then(|value| serde_json::from_value::<ExecutionStatus>(value.clone()).ok())
        {
            payload[key] = serde_json::json!(status);
        }
    }
    if let (Some(previous), Some(current)) = (
        notification.payload.get("old_executor"),
        notification.payload.get("executor"),
    ) {
        if [previous, current]
            .iter()
            .all(|id| id.is_null() || id.is_i64())
        {
            payload["old_executor"] = previous.clone();
            payload["executor"] = current.clone();
        }
    }
    if let Some(updated) = notification
        .payload
        .get("updated")
        .and_then(|value| value.as_str())
        .filter(|updated| chrono::DateTime::parse_from_rfc3339(updated).is_ok())
    {
        payload["updated"] = serde_json::json!(updated);
    }
    delivery.payload = payload;
    Ok(delivery)
}

/// Push an `Error` frame back to the client via the control channel.
fn send_error_frame(ctrl_tx: &mpsc::UnboundedSender<OutgoingFrame>, message: impl Into<String>) {
    let _ = ctrl_tx.send(OutgoingFrame::Message(ClientMessage::Error {
        message: message.into(),
    }));
}

/// Handle incoming message from client. Errors are surfaced to the client as
/// `ClientMessage::Error` frames rather than aborting the connection.
async fn handle_client_message(
    client_id: &ClientId,
    message: &str,
    ctx: &ClientMessageContext<'_>,
) {
    let msg: ServerMessage = match serde_json::from_str(message) {
        Ok(m) => m,
        Err(e) => {
            warn!("Malformed JSON from {}: {}", client_id, e);
            send_error_frame(ctx.ctrl_tx, format!("Malformed message: {}", e));
            return;
        }
    };

    match msg {
        ServerMessage::Subscribe { filter } => {
            let subscription_filter = match parse_subscription_filter(&filter) {
                Ok(f) => f,
                Err(e) => {
                    warn!("Invalid filter from {}: {}", client_id, e);
                    send_error_frame(ctx.ctrl_tx, format!("Invalid filter '{}': {}", filter, e));
                    return;
                }
            };
            let allowed = if let Some(recorded) = &ctx.auth.recorded {
                // Filters select candidates only. Every resulting entity is
                // independently checked against structural recorded authority.
                !matches!(
                    subscription_filter,
                    SubscriptionFilter::User(_) | SubscriptionFilter::TriggerRef(_)
                ) && recorded.is_live(ctx.db_pool).await
            } else {
                let mut principal = AuthorizationContext::new(ctx.auth.identity_id);
                principal.identity_attributes = ctx.auth.identity_attributes.clone();
                filter_allowed_for_identity(
                    &subscription_filter,
                    principal,
                    &ctx.auth.token_type,
                    &ctx.auth.sensor_trigger_refs,
                    &ctx.auth.roles,
                    &ctx.auth.grants,
                    ctx.db_pool,
                )
                .await
            };
            if !allowed {
                warn!(
                    identity_id = ctx.auth.identity_id,
                    requested_filter = %filter,
                    "Subscribe denied by ACL"
                );
                send_error_frame(
                    ctx.ctrl_tx,
                    "Unauthorized to subscribe to requested filter".to_string(),
                );
                return;
            }
            ctx.subscriber_manager
                .subscribe(client_id, subscription_filter);
            info!("Client {} subscribed to: {:?}", client_id, filter);
        }
        ServerMessage::Unsubscribe { filter } => {
            let subscription_filter = match parse_subscription_filter(&filter) {
                Ok(f) => f,
                Err(e) => {
                    warn!("Invalid unsubscribe filter from {}: {}", client_id, e);
                    send_error_frame(ctx.ctrl_tx, format!("Invalid filter '{}': {}", filter, e));
                    return;
                }
            };
            ctx.subscriber_manager
                .unsubscribe(client_id, &subscription_filter);
            info!("Client {} unsubscribed from: {:?}", client_id, filter);
        }
        ServerMessage::Ping => {
            debug!("Received ping from {}", client_id);
            // Pong is handled automatically
        }
    }
}

/// Parse subscription filter from string
fn parse_subscription_filter(filter_str: &str) -> Result<SubscriptionFilter> {
    // Format: "type:value" or "all"
    if filter_str == "all" {
        return Ok(SubscriptionFilter::All);
    }

    let parts: Vec<&str> = filter_str.split(':').collect();
    if parts.len() < 2 {
        anyhow::bail!("Invalid filter format: {}", filter_str);
    }

    // This parser precedes both identity IAM and recorded-credential filter
    // admission. Neither credential family can subscribe to a future stream
    // before it has an explicit catalog mapping.
    if (matches!(parts[0], "entity_type" | "entity") && entity_type_resource(parts[1]).is_none())
        || (parts[0] == "notification_type" && notification_type_resource(parts[1]).is_none())
    {
        anyhow::bail!("Unknown subscription entity or notification type");
    }
    match parts[0] {
        "entity_type" => Ok(SubscriptionFilter::EntityType(parts[1].to_string())),
        "notification_type" => Ok(SubscriptionFilter::NotificationType(parts[1].to_string())),
        "trigger_ref" => Ok(SubscriptionFilter::TriggerRef(parts[1].to_string())),
        "user" => {
            let user_id: i64 = parts[1].parse().context("Invalid user ID")?;
            Ok(SubscriptionFilter::User(user_id))
        }
        "entity" => {
            if parts.len() < 3 {
                anyhow::bail!("Entity filter requires type and id: entity:type:id");
            }
            let entity_id: i64 = parts[2].parse().context("Invalid entity ID")?;
            Ok(SubscriptionFilter::Entity {
                entity_type: parts[1].to_string(),
                entity_id,
            })
        }
        _ => anyhow::bail!("Unknown filter type: {}", parts[0]),
    }
}

/// Messages sent from server to client
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
enum ClientMessage {
    #[serde(rename = "welcome")]
    Welcome { client_id: String, message: String },

    #[serde(rename = "notification")]
    Notification(Notification),

    #[serde(rename = "error")]
    Error { message: String },
}

/// Frames the receive loop can push to the outgoing task. Either a serializable
/// `ClientMessage` or a `Close` frame (which terminates the connection).
enum OutgoingFrame {
    Message(ClientMessage),
    Close { code: u16, reason: String },
}

/// Messages sent from client to server
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
enum ServerMessage {
    #[serde(rename = "subscribe")]
    Subscribe { filter: String },

    #[serde(rename = "unsubscribe")]
    Unsubscribe { filter: String },

    #[serde(rename = "ping")]
    Ping,
}

#[cfg(test)]
mod tests {
    #[test]
    fn recorded_fingerprints_separate_executions_admissions_and_attempts() {
        use attune_common::{
            auth::jwt::{generate_admitted_execution_token, validate_token, JwtConfig},
            repositories::runtime_authority::RuntimeCredentialBinding,
        };
        attune_common::auth::install_crypto_provider();
        let config = JwtConfig {
            secret: "fingerprint-test".into(),
            access_token_expiration: 60,
            refresh_token_expiration: 60,
        };
        let binding = RuntimeCredentialBinding {
            execution_id: 11,
            admission_id: 12,
            sponsor_identity_id: 13,
            action_ref: "fixture.action".into(),
            attempt: uuid::Uuid::new_v4(),
        };
        let fingerprint = |binding: &RuntimeCredentialBinding| {
            let token =
                generate_admitted_execution_token(binding, &["standard".into()], &config, Some(60))
                    .unwrap();
            let claims = validate_token(&token, &config).unwrap();
            let mut context = super::WebSocketAuthContext::test_context(
                13,
                super::TokenType::Execution,
                Vec::new(),
            );
            context.recorded = super::RecordedConnection::from_claims(&claims).unwrap();
            context.fingerprint()
        };
        let original = fingerprint(&binding);
        let mut changed = binding.clone();
        changed.execution_id += 1;
        assert_ne!(original, fingerprint(&changed));
        changed = binding.clone();
        changed.admission_id += 1;
        assert_ne!(original, fingerprint(&changed));
        changed = binding.clone();
        changed.attempt = uuid::Uuid::new_v4();
        assert_ne!(original, fingerprint(&changed));
    }
    use super::*;

    #[test]
    fn test_parse_subscription_filter_all() {
        let filter = parse_subscription_filter("all").unwrap();
        assert_eq!(filter, SubscriptionFilter::All);
    }

    #[test]
    fn test_parse_subscription_filter_entity_type() {
        let filter = parse_subscription_filter("entity_type:execution").unwrap();
        assert_eq!(
            filter,
            SubscriptionFilter::EntityType("execution".to_string())
        );
    }

    #[test]
    fn test_parse_subscription_filter_notification_type() {
        let filter =
            parse_subscription_filter("notification_type:execution_status_changed").unwrap();
        assert_eq!(
            filter,
            SubscriptionFilter::NotificationType("execution_status_changed".to_string())
        );
    }

    #[test]
    fn test_parse_subscription_filter_user() {
        let filter = parse_subscription_filter("user:123").unwrap();
        assert_eq!(filter, SubscriptionFilter::User(123));
    }

    #[test]
    fn test_parse_subscription_filter_entity() {
        let filter = parse_subscription_filter("entity:execution:456").unwrap();
        assert_eq!(
            filter,
            SubscriptionFilter::Entity {
                entity_type: "execution".to_string(),
                entity_id: 456
            }
        );
    }

    #[test]
    fn test_parse_subscription_filter_trigger_ref() {
        let filter = parse_subscription_filter("trigger_ref:core.intervaltimer").unwrap();
        assert_eq!(
            filter,
            SubscriptionFilter::TriggerRef("core.intervaltimer".to_string())
        );
    }

    #[test]
    fn test_parse_subscription_filter_invalid() {
        let result = parse_subscription_filter("invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_subscription_filter_invalid_user_id() {
        let result = parse_subscription_filter("user:not_a_number");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_subscription_filter_entity_missing_id() {
        let result = parse_subscription_filter("entity:execution");
        assert!(result.is_err());
    }

    // -------- Auth / ACL helpers --------

    fn jwt_test_config() -> JwtConfig {
        attune_common::auth::install_crypto_provider();
        JwtConfig {
            secret: "ws_test_secret".to_string(),
            access_token_expiration: 3600,
            refresh_token_expiration: 604800,
        }
    }

    #[test]
    fn test_parse_bearer_token_present() {
        assert_eq!(
            parse_bearer_token("Bearer abc.def.ghi"),
            Some("abc.def.ghi")
        );
    }

    #[test]
    fn test_parse_bearer_token_case_insensitive_scheme() {
        assert_eq!(parse_bearer_token("bearer x.y.z"), Some("x.y.z"));
    }

    #[test]
    fn test_parse_bearer_token_empty_rejected() {
        assert_eq!(parse_bearer_token("Bearer   "), None);
    }

    #[test]
    fn test_parse_token_subprotocol_present() {
        assert_eq!(
            parse_token_subprotocol("attune.v1, attune.jwt.abc.def.ghi"),
            Some("abc.def.ghi")
        );
    }

    #[test]
    fn test_parse_token_subprotocol_missing() {
        assert_eq!(parse_token_subprotocol("attune.v1"), None);
    }

    #[test]
    fn test_extract_ws_token_prefers_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Bearer header.token".parse().unwrap(),
        );
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "attune.v1, attune.jwt.protocol.token".parse().unwrap(),
        );
        assert_eq!(extract_ws_token(&headers).as_deref(), Some("header.token"));
    }

    #[test]
    fn test_extract_ws_token_from_subprotocol() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "attune.v1, attune.jwt.protocol.token".parse().unwrap(),
        );
        assert_eq!(
            extract_ws_token(&headers).as_deref(),
            Some("protocol.token")
        );
    }

    #[test]
    fn test_verify_ws_token_access_ok() {
        let cfg = jwt_test_config();
        let token = attune_common::auth::generate_access_token(42, "alice", &cfg).unwrap();
        let verified = verify_ws_token(&token, &cfg).expect("should verify");
        assert_eq!(verified.identity_id, 42);
        assert_eq!(verified.token_type, TokenType::Access);
        assert!(verified.token_exp > chrono::Utc::now().timestamp());
        assert!(verified.permission_set_refs.is_empty());
        assert!(verified.sensor_trigger_refs.is_empty());
    }

    #[test]
    fn test_verify_ws_token_execution_ok() {
        let cfg = jwt_test_config();
        let token = attune_common::auth::generate_execution_token(7, 1234, "core.echo", &cfg, None)
            .unwrap();
        let verified = verify_ws_token(&token, &cfg).expect("should verify");
        assert_eq!(verified.identity_id, 7);
        assert_eq!(verified.token_type, TokenType::Execution);
        assert!(verified.token_exp > 0);
        assert!(verified.permission_set_refs.is_empty());
        assert!(verified.sensor_trigger_refs.is_empty());
    }

    #[test]
    fn test_verify_ws_token_refresh_rejected() {
        let cfg = jwt_test_config();
        let token = attune_common::auth::generate_refresh_token(1, "bob", &cfg).unwrap();
        assert!(verify_ws_token(&token, &cfg).is_err());
    }

    #[test]
    fn test_verify_ws_token_sensor_allowed() {
        let cfg = jwt_test_config();
        let token = attune_common::auth::generate_sensor_token(
            5,
            "sensor:core.timer",
            vec!["core.timer".to_string()],
            &cfg,
            None,
        )
        .unwrap();
        assert!(verify_ws_token(&token, &cfg).is_ok());
    }

    #[test]
    fn test_verify_ws_token_invalid_garbage() {
        let cfg = jwt_test_config();
        assert!(verify_ws_token("not.a.token", &cfg).is_err());
    }

    #[test]
    fn test_verify_ws_token_wrong_secret() {
        let cfg = jwt_test_config();
        let other = JwtConfig {
            secret: "different".to_string(),
            ..cfg.clone()
        };
        let token = attune_common::auth::generate_access_token(1, "x", &cfg).unwrap();
        assert!(verify_ws_token(&token, &other).is_err());
    }

    fn dummy_pool() -> PgPool {
        PgPool::connect_lazy("postgresql://localhost/attune_test").unwrap()
    }

    fn read_grant(resource: Resource) -> Grant {
        Grant {
            resource,
            actions: vec![Action::Read],
            constraints: None,
        }
    }

    #[tokio::test]
    async fn test_filter_acl_user_self_allowed() {
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(99),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_user_other_denied() {
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_user_admin_role_allowed() {
        let roles = vec!["admin".to_string()];
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &roles,
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_user_non_admin_role_denied() {
        let roles = vec!["user".to_string()];
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &roles,
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_user_empty_roles_denied() {
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_user_admin_among_many_roles_allowed() {
        let roles = vec![
            "user".to_string(),
            "admin".to_string(),
            "operator".to_string(),
        ];
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::User(99),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &roles,
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_all_requires_admin_or_all_operational_reads() {
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::All,
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        let grants = vec![
            read_grant(Resource::Events),
            read_grant(Resource::Enforcements),
            read_grant(Resource::Executions),
        ];
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::All,
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &grants,
                &dummy_pool(),
            )
            .await
        );
        let grants = vec![
            read_grant(Resource::Events),
            read_grant(Resource::Enforcements),
            read_grant(Resource::Executions),
            read_grant(Resource::Rules),
        ];
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::All,
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &grants,
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_entity_type_allows_baseline_operational_streams() {
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::EntityType("execution".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::EntityType("execution".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[read_grant(Resource::Executions)],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::EntityType("rule_lifecycle".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::EntityType("rule_lifecycle".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[read_grant(Resource::Rules)],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_entity_allows_baseline_operational_streams() {
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::Entity {
                    entity_type: "execution".to_string(),
                    entity_id: 1
                },
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[read_grant(Resource::Executions)],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_notification_type_allows_baseline_operational_streams() {
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::NotificationType("execution_status_changed".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::NotificationType("execution_status_changed".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[read_grant(Resource::Executions)],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::NotificationType("rule_lifecycle_changed".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::NotificationType("rule_lifecycle_changed".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Access,
                &[],
                &[],
                &[read_grant(Resource::Rules)],
                &dummy_pool(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_filter_acl_sensor_token_trigger_ref_scoped() {
        let allowed_refs = vec![
            "core.intervaltimer".to_string(),
            "core.crontimer".to_string(),
        ];
        assert!(
            filter_allowed_for_identity(
                &SubscriptionFilter::TriggerRef("core.intervaltimer".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Sensor,
                &allowed_refs,
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::TriggerRef("core.webhook".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Sensor,
                &allowed_refs,
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
        assert!(
            !filter_allowed_for_identity(
                &SubscriptionFilter::NotificationType("event_created".to_string()),
                AuthorizationContext::new(42),
                &TokenType::Sensor,
                &allowed_refs,
                &[],
                &[],
                &dummy_pool(),
            )
            .await
        );
    }

    // -------- Token expiration helpers --------

    #[test]
    fn test_is_token_expired_future() {
        let now = 1_000_000;
        assert!(!is_token_expired(now + 60, now));
    }

    #[test]
    fn test_is_token_expired_past() {
        let now = 1_000_000;
        assert!(is_token_expired(now - 1, now));
    }

    #[test]
    fn test_is_token_expired_exact() {
        let now = 1_000_000;
        // exp == now is treated as expired (the token's lifetime has elapsed)
        assert!(is_token_expired(now, now));
    }

    #[test]
    fn test_is_token_expired_zero_treated_as_expired() {
        assert!(is_token_expired(0, 1_000_000));
    }

    #[test]
    fn test_is_token_expired_negative_treated_as_expired() {
        assert!(is_token_expired(-1, 1_000_000));
    }

    #[test]
    fn test_is_admin_helper() {
        assert!(is_admin(&["admin".to_string()]));
        assert!(is_admin(&["user".to_string(), "admin".to_string()]));
        assert!(!is_admin(&[]));
        assert!(!is_admin(&["user".to_string()]));
        // Case-sensitive: only exact "admin" matches
        assert!(!is_admin(&["Admin".to_string()]));
        assert!(!is_admin(&["ADMIN".to_string()]));
    }

    // -------- Memoized fan-out (dispatch_with_authorizer) --------

    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_auth_ctx(identity_id: i64, token_type: TokenType) -> Arc<WebSocketAuthContext> {
        Arc::new(WebSocketAuthContext::test_context(
            identity_id,
            token_type,
            vec![],
        ))
    }

    fn make_notification(entity_type: &str) -> Notification {
        Notification {
            notification_type: format!("{entity_type}_created"),
            entity_type: entity_type.to_string(),
            entity_id: 1,
            user_id: None,
            payload: serde_json::json!({}),
            timestamp: chrono::Utc::now(),
        }
    }

    /// Register a connection for `auth`, subscribed to `All`, returning its rx.
    fn register_all(
        manager: &SubscriberManager,
        auth: Arc<WebSocketAuthContext>,
    ) -> mpsc::UnboundedReceiver<Notification> {
        let client_id = manager.generate_client_id();
        let (tx, rx) = mpsc::unbounded_channel();
        manager.register(client_id.clone(), auth, tx);
        manager.subscribe(&client_id, SubscriptionFilter::All);
        rx
    }

    mod artifact_load {
        include!("artifact_load_tests.rs");
    }

    #[tokio::test]
    async fn test_dispatch_evaluates_once_per_identity_and_delivers_to_all_sockets() {
        let manager = SubscriberManager::new();

        // Identity A: three tabs sharing one auth snapshot.
        let auth_a = test_auth_ctx(1, TokenType::Access);
        let mut rx_a1 = register_all(&manager, auth_a.clone());
        let mut rx_a2 = register_all(&manager, auth_a.clone());
        let mut rx_a3 = register_all(&manager, auth_a.clone());

        // Identity B: two tabs sharing a different snapshot.
        let auth_b = test_auth_ctx(2, TokenType::Access);
        let mut rx_b1 = register_all(&manager, auth_b.clone());
        let mut rx_b2 = register_all(&manager, auth_b.clone());

        let evaluations = AtomicUsize::new(0);
        let notification = make_notification("inquiry");

        dispatch_with_authorizer(&manager, notification, |_auth| {
            evaluations.fetch_add(1, Ordering::SeqCst);
            async { true }
        })
        .await;

        // Five connections, two distinct identities => exactly two evaluations.
        assert_eq!(evaluations.load(Ordering::SeqCst), 2);

        // Every socket for both authorized identities receives the message.
        for rx in [&mut rx_a1, &mut rx_a2, &mut rx_a3, &mut rx_b1, &mut rx_b2] {
            assert!(rx.try_recv().is_ok());
        }
    }

    #[tokio::test]
    async fn broadcast_lag_loses_artifact_updates_without_closing_client_subscriptions() {
        let manager = SubscriberManager::new();
        let mut socket = register_all(&manager, test_auth_ctx(1, TokenType::Access));
        let (tx, mut broadcaster) = tokio::sync::broadcast::channel(4);
        for id in 1..=100 {
            let mut notification = make_notification("artifact");
            notification.entity_id = id;
            tx.send(notification).unwrap();
        }
        assert!(matches!(
            broadcaster.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(96))
        ));
        // The production broadcaster continues with retained messages after
        // Lagged. It does not disconnect sockets or synthesize lost updates.
        for id in 97..=100 {
            let notification = broadcaster.try_recv().unwrap();
            assert_eq!(notification.entity_id, id);
            dispatch_with_authorizer(&manager, notification, |_| async { true }).await;
            assert_eq!(socket.try_recv().unwrap().entity_id, id);
        }
        assert_eq!(manager.client_count(), 1);
        assert!(matches!(
            socket.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            broadcaster.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        // A later notification still reaches that same connection. Browser
        // reconciliation, not socket connectivity, must recover the missed 96.
        let notification = make_notification("artifact");
        tx.send(notification).unwrap();
        dispatch_with_authorizer(&manager, broadcaster.try_recv().unwrap(), |_| async {
            true
        })
        .await;
        assert_eq!(socket.try_recv().unwrap().entity_type, "artifact");
    }

    #[tokio::test]
    async fn recorded_deliveries_are_deferred_and_do_not_share_same_sponsor_permits() {
        use attune_common::{
            auth::jwt::generate_admitted_execution_token,
            repositories::runtime_authority::RuntimeCredentialBinding,
        };
        let config = jwt_test_config();
        let context = |execution_id| {
            let binding = RuntimeCredentialBinding {
                execution_id,
                admission_id: execution_id + 10,
                sponsor_identity_id: 13,
                action_ref: "fixture.action".into(),
                attempt: uuid::Uuid::new_v4(),
            };
            let token = generate_admitted_execution_token(
                &binding,
                &["standard".into()],
                &config,
                Some(60),
            )
            .unwrap();
            let claims = validate_token(&token, &config).unwrap();
            let mut context =
                WebSocketAuthContext::test_context(13, TokenType::Execution, Vec::new());
            context.recorded = RecordedConnection::from_claims(&claims).unwrap();
            Arc::new(context)
        };
        let manager = SubscriberManager::new();
        let mut allowed = register_all(&manager, context(11));
        let mut denied = register_all(&manager, context(12));
        let mut notification = make_notification("execution");
        notification.payload = serde_json::json!({"result":"private content", "requester":99, "trace_tag":"trace.execution"});
        notification.user_id = Some(99);
        let evaluations = AtomicUsize::new(0);
        dispatch_with_authorizer(&manager, notification, |auth| {
            evaluations.fetch_add(1, Ordering::SeqCst);
            // Simulated current revocation state. This cache test does not
            // establish connected-socket/database revocation behavior.
            let live = auth.recorded.as_ref().unwrap().binding.execution_id == 11;
            async move { live }
        })
        .await;
        assert_eq!(evaluations.load(Ordering::SeqCst), 2);
        let delivery = allowed.try_recv().unwrap();
        assert_eq!(
            delivery.payload,
            serde_json::json!({"auth_mode":"deferred"})
        );
        assert_eq!(delivery.user_id, None);
        assert!(denied.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_dispatch_blocks_unauthorized_identity() {
        let manager = SubscriberManager::new();

        let auth_allowed = test_auth_ctx(1, TokenType::Access);
        let mut rx_allowed = register_all(&manager, auth_allowed.clone());

        let auth_denied = test_auth_ctx(2, TokenType::Access);
        let mut rx_denied = register_all(&manager, auth_denied.clone());

        let notification = make_notification("execution");

        dispatch_with_authorizer(&manager, notification, |auth| {
            let allowed = auth.identity_id == 1;
            async move { allowed }
        })
        .await;

        // Authorized identity receives; unauthorized identity is blocked.
        assert!(rx_allowed.try_recv().is_ok());
        assert!(rx_denied.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_dispatch_deduplicates_denied_identity_evaluation() {
        let manager = SubscriberManager::new();

        // One identity, two tabs, denied — should still evaluate only once.
        let auth = test_auth_ctx(7, TokenType::Access);
        let mut rx1 = register_all(&manager, auth.clone());
        let mut rx2 = register_all(&manager, auth.clone());

        let evaluations = AtomicUsize::new(0);
        let notification = make_notification("execution");

        dispatch_with_authorizer(&manager, notification, |_auth| {
            evaluations.fetch_add(1, Ordering::SeqCst);
            async { false }
        })
        .await;

        assert_eq!(evaluations.load(Ordering::SeqCst), 1);
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_dispatch_preserves_sensor_trigger_ref_semantics() {
        // Exercises the real authorizer (`notification_allowed_for_identity`)
        // for a sensor token, which is evaluated purely from the payload with
        // no DB access. Matching trigger_ref is delivered; a mismatch is not.
        let manager = SubscriberManager::new();

        let sensor_auth = Arc::new(WebSocketAuthContext {
            workload_claims: None,
            recorded: None,
            identity_id: 99,
            token_type: TokenType::Sensor,
            token_exp: i64::MAX,
            sensor_trigger_refs: vec!["core.intervaltimer".to_string()],
            roles: vec![],
            grants: vec![],
            identity_attributes: HashMap::new(),
        });

        let client_id = manager.generate_client_id();
        let (tx, mut rx) = mpsc::unbounded_channel();
        manager.register(client_id.clone(), sensor_auth.clone(), tx);
        manager.subscribe(
            &client_id,
            SubscriptionFilter::TriggerRef("core.intervaltimer".to_string()),
        );

        // Matching trigger_ref: delivered.
        let matching = Notification {
            notification_type: "rule_lifecycle_changed".to_string(),
            entity_type: "rule_lifecycle".to_string(),
            entity_id: 1,
            user_id: None,
            payload: serde_json::json!({ "trigger_ref": "core.intervaltimer" }),
            timestamp: chrono::Utc::now(),
        };
        dispatch_notification(&manager, &dummy_pool(), matching).await;
        assert!(rx.try_recv().is_ok());

        // Non-matching trigger_ref: not a filter match, so nothing delivered.
        let non_matching = Notification {
            notification_type: "rule_lifecycle_changed".to_string(),
            entity_type: "rule_lifecycle".to_string(),
            entity_id: 2,
            user_id: None,
            payload: serde_json::json!({ "trigger_ref": "core.webhook" }),
            timestamp: chrono::Utc::now(),
        };
        dispatch_notification(&manager, &dummy_pool(), non_matching).await;
        assert!(rx.try_recv().is_err());
    }
}
