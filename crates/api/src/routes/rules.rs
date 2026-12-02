//! Rule management API routes

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use sqlx::Acquire;
use std::sync::Arc;
use tracing::{info, warn};
use validator::Validate;

use attune_common::action_visibility::{
    ensure_action_reference_allowed, ensure_trigger_reference_allowed,
};
use attune_common::mq::{
    MessageEnvelope, MessageType, RuleCreatedPayload, RuleDeletedPayload, RuleDisabledPayload,
    RuleEnabledPayload,
};
use attune_common::rbac::{Action, AuthorizationContext, Resource};
use attune_common::repositories::{
    action::ActionRepository,
    pack::PackRepository,
    rule::{
        CreateRuleInput, RuleRepository, RuleSearchFilters, RuleSearchResult,
        RuleSensorPlacementInput, UpdateRuleInput,
    },
    schema_type::SchemaTypeRepository,
    sensor_admission::{
        SensorAdmissionFailure, SensorAdmissionRepository, SensorAdmissionRequirement,
    },
    sensor_schema::SensorSchemaRepository,
    sensor_workload::SensorWorkloadRepository,
    trigger::{SensorRepository, TriggerRepository},
    Delete, FindByRef, Patch, Update,
};
use attune_common::scheduling::parse_rule_sensor_placement;

use crate::{
    auth::{jwt::TokenType, middleware::RequireAuth},
    authz::AuthorizationCheck,
    dto::{
        common::{PaginatedResponse, PaginationParams, PaginationSearchParams},
        rule::{CreateRuleRequest, RuleListParams, RuleResponse, RuleSummary, UpdateRuleRequest},
        ApiResponse, SuccessResponse,
    },
    middleware::{ApiError, ApiResult},
    routes::rule_lifecycle_notifier::notify_rule_lifecycle_changed,
    routes::visibility::{build_visibility_read_scope, is_scoped_identity_token},
    state::AppState,
    validation::params::{
        validate_action_params_with_registry, validate_rule_params_with_registry,
        validate_trigger_params_with_registry,
    },
};
use attune_common::repositories::event::VisibilityReadScope;
use attune_common::sensor_schema::SensorGenerationBinding;

pub(crate) const SENSOR_RULE_DELIVERY_EXHAUSTED: HeaderName =
    HeaderName::from_static("x-attune-sensor-rule-delivery-exhausted");
pub(crate) const SENSOR_RULE_DELIVERY_UNAVAILABLE: HeaderName =
    HeaderName::from_static("x-attune-sensor-rule-delivery-unavailable");
pub(crate) const ACCEPT_PARTIAL_SENSOR_RULES: HeaderName =
    HeaderName::from_static("x-attune-accept-partial-sensor-rules");

#[derive(Default)]
struct SensorRuleOmissions {
    exhausted: Vec<i64>,
    unavailable: Vec<i64>,
}

fn accepts_partial_sensor_rules(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT_PARTIAL_SENSOR_RULES)
        .is_some_and(|value| value == "true")
}

fn format_sensor_trigger_scope(allowed_trigger_refs: &[String]) -> String {
    if allowed_trigger_refs.is_empty() {
        return "none".to_string();
    }

    allowed_trigger_refs.join(", ")
}

fn reject_sensor_admission(failures: Vec<SensorAdmissionFailure>) -> Result<(), ApiError> {
    if failures.is_empty() {
        return Ok(());
    }
    Err(ApiError::UnprocessableEntity(
        serde_json::to_string(&failures)
            .unwrap_or_else(|_| "Managed sensor placement is incompatible".to_string()),
    ))
}

fn ensure_sensor_trigger_scope_for_rule_listing(
    user: &crate::auth::middleware::AuthenticatedUser,
    requested_trigger_ref: Option<&str>,
) -> ApiResult<()> {
    if user.claims.token_type != TokenType::Sensor {
        return Ok(());
    }

    let trigger_ref = requested_trigger_ref
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ApiError::Forbidden(
                "Sensor tokens can only list rules by explicit trigger_ref. Use /api/v1/rules?trigger_ref=<allowed_trigger_ref> or /api/v1/triggers/{trigger_ref}/rules.".to_string(),
            )
        })?;

    let allowed_trigger_refs = user.sensor_trigger_types();
    if allowed_trigger_refs
        .iter()
        .any(|allowed| allowed == trigger_ref)
    {
        return Ok(());
    }

    Err(ApiError::Forbidden(format!(
        "Sensor token is not allowed to list rules for trigger '{}'. Allowed trigger_refs: {}",
        trigger_ref,
        format_sensor_trigger_scope(&allowed_trigger_refs)
    )))
}

fn ensure_sensor_trigger_scoped_rule_endpoint(
    user: &crate::auth::middleware::AuthenticatedUser,
    endpoint: &str,
) -> ApiResult<()> {
    if user.claims.token_type != TokenType::Sensor {
        return Ok(());
    }

    Err(ApiError::Forbidden(format!(
        "Sensor tokens can only read rules through trigger-scoped endpoints. '{}' is not allowed. Use /api/v1/rules?trigger_ref=<allowed_trigger_ref> or /api/v1/triggers/{{trigger_ref}}/rules.",
        endpoint
    )))
}

fn ensure_sensor_trigger_scope_for_rule_read(
    user: &crate::auth::middleware::AuthenticatedUser,
    rule_ref: &str,
    rule_trigger_ref: &str,
) -> ApiResult<()> {
    if user.claims.token_type != TokenType::Sensor {
        return Ok(());
    }

    let allowed_trigger_refs = user.sensor_trigger_types();
    if allowed_trigger_refs
        .iter()
        .any(|allowed| allowed == rule_trigger_ref)
    {
        return Ok(());
    }

    Err(ApiError::Forbidden(format!(
        "Sensor token is not allowed to read rule '{}' because it is bound to trigger '{}'. Allowed trigger_refs: {}",
        rule_ref,
        rule_trigger_ref,
        format_sensor_trigger_scope(&allowed_trigger_refs)
    )))
}

/// Compute the row-level rule read visibility scope for a caller.
///
/// Rules are private-scoped metadata: scoped-identity tokens (access/execution)
/// only see rules their effective grants authorize. An unconstrained global
/// `rules:read` grant yields full access; scoped grants yield id/ref/pack_ref
/// allowlists; no grant yields an empty (deny) scope. Non-scoped tokens
/// (sensor/worker) return `None`, preserving their existing behavior (sensor
/// trigger-scoping is enforced separately).
async fn rule_read_visibility(
    state: &Arc<AppState>,
    user: &crate::auth::middleware::AuthenticatedUser,
) -> ApiResult<Option<VisibilityReadScope>> {
    if !is_scoped_identity_token(user) {
        return Ok(None);
    }

    let grants = state.authorization_service().resolved_grants(user).await?;
    Ok(Some(build_visibility_read_scope(
        &grants,
        Resource::Rules,
        Action::Read,
        false,
    )))
}

async fn list_sensor_rules(
    state: &AppState,
    user: &crate::auth::middleware::AuthenticatedUser,
    mut filters: RuleSearchFilters,
    accept_partial: bool,
) -> ApiResult<(RuleSearchResult, SensorRuleOmissions)> {
    let trigger_ref = filters.trigger_ref.as_deref().ok_or_else(|| {
        ApiError::Forbidden("Sensor rule listing requires a trigger reference".into())
    })?;
    let fence = user
        .sensor_workload_fence()
        .map_err(|_| ApiError::Forbidden("Sensor workload fence is unavailable".into()))?;
    let sensor_ref = user
        .claims
        .sensor_ref()
        .map_err(|_| ApiError::Forbidden("Sensor scope is unavailable".into()))?;

    let mut tx = state.db.begin().await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    SensorAdmissionRepository::lock_workload_checks(&mut tx).await?;
    let sensor = SensorRepository::find_by_ref(&mut *tx, sensor_ref)
        .await?
        .filter(|sensor| sensor.enabled && sensor.retired_at.is_none())
        .ok_or_else(|| ApiError::Forbidden("Sensor owner is unavailable".into()))?;
    if !SensorWorkloadRepository::lock_current_fence(&mut tx, sensor.id, fence).await? {
        return Err(ApiError::Forbidden(
            "Sensor workload assignment is stale or expired".into(),
        ));
    }
    let (generation_id, binding, _) =
        SensorSchemaRepository::find(&mut *tx, fence.workload_id, fence.generation)
            .await?
            .filter(|(_, binding, _)| binding.executable.sensor.id == sensor.id)
            .ok_or_else(|| {
                ApiError::Forbidden("Sensor generation binding is unavailable".into())
            })?;
    let trigger_id = admitted_rule_trigger(&binding, trigger_ref)
        .ok_or_else(|| ApiError::Forbidden("Trigger is outside the sensor generation".into()))?;
    TriggerRepository::find_by_id_for_share(&mut tx, trigger_id)
        .await?
        .filter(|trigger| {
            trigger.r#ref == trigger_ref
                && trigger.sensor == Some(sensor.id)
                && trigger.retired_at.is_none()
        })
        .ok_or_else(|| ApiError::Forbidden("Sensor generation trigger is unavailable".into()))?;

    // Count and paginate only rules with both parts of the admitted trigger identity.
    filters.trigger = Some(trigger_id);
    let mut result = RuleRepository::list_search_on(&mut tx, &filters).await?;
    let mut delivered = Vec::with_capacity(result.rows.len());
    let mut omissions = SensorRuleOmissions::default();
    for mut rule in result.rows {
        let mut delivery = tx.begin().await?;
        rule.trigger_params = match SensorSchemaRepository::capture_listed_rule_delivery(
            &mut delivery,
            generation_id,
            &binding,
            &rule,
            state.config.security.encryption_key.as_deref(),
        )
        .await
        .map_err(ApiError::from)
        {
            Ok(Some(params)) => {
                delivery.commit().await?;
                params
            }
            Ok(None) => {
                delivery.rollback().await?;
                omissions.exhausted.push(rule.id);
                continue;
            }
            Err(ApiError::BadRequest(_) | ApiError::Forbidden(_)) => {
                delivery.rollback().await?;
                warn!(
                    rule = rule.id,
                    generation = generation_id,
                    "Omitting an unavailable sensor rule delivery from its page"
                );
                omissions.unavailable.push(rule.id);
                continue;
            }
            Err(error) => return Err(error),
        };
        rule.action_params = serde_json::json!({});
        rule.sensor_worker_selector = serde_json::json!({});
        rule.sensor_worker_tolerations = serde_json::json!([]);
        rule.sensor_worker_affinity = serde_json::json!({});
        rule.trace_tag_template = None;
        rule.permission_set_refs = None;
        delivered.push(rule);
    }
    // The original count and page bounds remain the scan cursor even if some
    // candidates could not be delivered to this generation.
    SensorWorkloadRepository::recheck_locked_fence(&mut tx, sensor.id, fence).await?;
    result.rows =
        if accept_partial || (omissions.exhausted.is_empty() && omissions.unavailable.is_empty()) {
            tx.commit().await?;
            delivered
        } else {
            // The caller will reject this page, so discard its delivery records and values.
            tx.rollback().await?;
            Vec::new()
        };
    Ok((result, omissions))
}

fn rule_list_response(
    result: RuleSearchResult,
    pagination: &PaginationParams,
    omissions: SensorRuleOmissions,
    accept_partial: bool,
) -> (StatusCode, HeaderMap, Json<PaginatedResponse<RuleSummary>>) {
    let mut headers = HeaderMap::new();
    for (header, ids) in [
        (SENSOR_RULE_DELIVERY_EXHAUSTED, omissions.exhausted),
        (SENSOR_RULE_DELIVERY_UNAVAILABLE, omissions.unavailable),
    ] {
        if !ids.is_empty() {
            let ids = ids.iter().map(i64::to_string).collect::<Vec<_>>();
            headers.insert(
                header,
                HeaderValue::from_str(&ids.join(","))
                    .expect("decimal rule IDs form a valid header"),
            );
        }
    }
    let status = if headers.is_empty() || accept_partial {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    if !headers.is_empty() {
        headers.insert(
            axum::http::header::VARY,
            HeaderValue::from_static("x-attune-accept-partial-sensor-rules"),
        );
    }
    let rules = result.rows.into_iter().map(RuleSummary::from).collect();
    (
        status,
        headers,
        Json(PaginatedResponse::new(rules, pagination, result.total)),
    )
}

fn admitted_rule_trigger(binding: &SensorGenerationBinding, trigger_ref: &str) -> Option<i64> {
    binding.triggers.get(trigger_ref)?.event.trigger_id
}

async fn sensor_rule_trigger_params(
    state: &AppState,
    connection: &mut sqlx::PgConnection,
    generation_id: i64,
    binding: &SensorGenerationBinding,
    rule: &attune_common::models::Rule,
) -> ApiResult<serde_json::Value> {
    if rule.trigger.is_none() || admitted_rule_trigger(binding, &rule.trigger_ref) != rule.trigger {
        return Err(ApiError::Forbidden(
            "Sensor rule delivery owner mismatch".into(),
        ));
    }
    if !rule.enabled {
        return Ok(serde_json::json!({}));
    }
    Ok(SensorSchemaRepository::capture_rule_delivery(
        connection,
        generation_id,
        binding,
        rule,
        state.config.security.encryption_key.as_deref(),
    )
    .await?)
}

/// List all rules with pagination
#[utoipa::path(
    get,
    path = "/api/v1/rules",
    tag = "rules",
    params(
        RuleListParams,
        ("X-Attune-Accept-Partial-Sensor-Rules" = Option<bool>, Header,
            description = "Accept a sensor page with explicit unavailable rule IDs")
    ),
    responses(
        (status = 200, description = "List of rules", body = PaginatedResponse<RuleSummary>,
            headers(("X-Attune-Sensor-Rule-Delivery-Exhausted" = String,
                description = "Comma-separated rule IDs omitted because the sensor generation reached its delivery cap"),
                ("X-Attune-Sensor-Rule-Delivery-Unavailable" = String,
                    description = "Comma-separated rule IDs whose configuration was unavailable"))),
        (status = 409, description = "Rule delivery is incomplete and the sensor did not accept a partial page"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_rules(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Query(query): Query<RuleListParams>,
    request_headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    ensure_sensor_trigger_scope_for_rule_listing(&user, query.trigger_ref.as_deref())?;
    let visibility = rule_read_visibility(&state, &user).await?;

    let pagination = PaginationParams {
        page: query.page,
        page_size: query.page_size,
    };
    let limit = query.limit();
    let offset = query.offset();
    let filters = RuleSearchFilters {
        pack: None,
        pack_ref: query.pack_ref,
        action: None,
        action_ref: query.action_ref,
        trigger: None,
        trigger_ref: query.trigger_ref,
        enabled: query.enabled,
        query: query.q,
        visibility,
        limit,
        offset,
    };

    let accept_partial = accepts_partial_sensor_rules(&request_headers);
    let (result, omissions) = if user.claims.token_type == TokenType::Sensor {
        list_sensor_rules(&state, &user, filters, accept_partial).await?
    } else {
        (
            RuleRepository::list_search(&state.db, &filters).await?,
            SensorRuleOmissions::default(),
        )
    };
    Ok(rule_list_response(
        result,
        &pagination,
        omissions,
        accept_partial,
    ))
}

/// List enabled rules
#[utoipa::path(
    get,
    path = "/api/v1/rules/enabled",
    tag = "rules",
    params(PaginationParams),
    responses(
        (status = 200, description = "List of enabled rules", body = PaginatedResponse<RuleSummary>),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_enabled_rules(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Query(pagination): Query<PaginationParams>,
) -> ApiResult<impl IntoResponse> {
    ensure_sensor_trigger_scoped_rule_endpoint(&user, "/api/v1/rules/enabled")?;
    let visibility = rule_read_visibility(&state, &user).await?;

    let filters = RuleSearchFilters {
        pack: None,
        pack_ref: None,
        action: None,
        action_ref: None,
        trigger: None,
        trigger_ref: None,
        enabled: Some(true),
        query: None,
        visibility,
        limit: pagination.limit(),
        offset: pagination.offset(),
    };

    let result = RuleRepository::list_search(&state.db, &filters).await?;

    let paginated_rules: Vec<RuleSummary> =
        result.rows.into_iter().map(RuleSummary::from).collect();

    let response = PaginatedResponse::new(paginated_rules, &pagination, result.total);

    Ok((StatusCode::OK, Json(response)))
}

/// List rules by pack reference
#[utoipa::path(
    get,
    path = "/api/v1/packs/{pack_ref}/rules",
    tag = "rules",
    params(
        ("pack_ref" = String, Path, description = "Pack reference"),
        PaginationSearchParams
    ),
    responses(
        (status = 200, description = "List of rules in pack", body = PaginatedResponse<RuleSummary>),
        (status = 404, description = "Pack not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_rules_by_pack(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(pack_ref): Path<String>,
    Query(query): Query<PaginationSearchParams>,
) -> ApiResult<impl IntoResponse> {
    let pagination = query.pagination();
    ensure_sensor_trigger_scoped_rule_endpoint(&user, "/api/v1/packs/{pack_ref}/rules")?;
    let visibility = rule_read_visibility(&state, &user).await?;

    // Verify pack exists
    let pack = PackRepository::find_by_ref(&state.db, &pack_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pack '{}' not found", pack_ref)))?;

    let filters = RuleSearchFilters {
        pack: Some(pack.id),
        pack_ref: None,
        action: None,
        action_ref: None,
        trigger: None,
        trigger_ref: None,
        enabled: None,
        query: query.q,
        visibility,
        limit: pagination.limit(),
        offset: pagination.offset(),
    };

    let result = RuleRepository::list_search(&state.db, &filters).await?;

    let paginated_rules: Vec<RuleSummary> =
        result.rows.into_iter().map(RuleSummary::from).collect();

    let response = PaginatedResponse::new(paginated_rules, &pagination, result.total);

    Ok((StatusCode::OK, Json(response)))
}

/// List rules by action reference
#[utoipa::path(
    get,
    path = "/api/v1/actions/{action_ref}/rules",
    tag = "rules",
    params(
        ("action_ref" = String, Path, description = "Action reference"),
        PaginationParams
    ),
    responses(
        (status = 200, description = "List of rules using this action", body = PaginatedResponse<RuleSummary>),
        (status = 404, description = "Action not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_rules_by_action(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(action_ref): Path<String>,
    Query(pagination): Query<PaginationParams>,
) -> ApiResult<impl IntoResponse> {
    ensure_sensor_trigger_scoped_rule_endpoint(&user, "/api/v1/actions/{action_ref}/rules")?;
    let visibility = rule_read_visibility(&state, &user).await?;

    // Verify action exists
    let action = ActionRepository::find_by_ref(&state.db, &action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", action_ref)))?;

    let filters = RuleSearchFilters {
        pack: None,
        pack_ref: None,
        action: Some(action.id),
        action_ref: None,
        trigger: None,
        trigger_ref: None,
        enabled: None,
        query: None,
        visibility,
        limit: pagination.limit(),
        offset: pagination.offset(),
    };

    let result = RuleRepository::list_search(&state.db, &filters).await?;

    let paginated_rules: Vec<RuleSummary> =
        result.rows.into_iter().map(RuleSummary::from).collect();

    let response = PaginatedResponse::new(paginated_rules, &pagination, result.total);

    Ok((StatusCode::OK, Json(response)))
}

/// List rules by trigger reference
#[utoipa::path(
    get,
    path = "/api/v1/triggers/{trigger_ref}/rules",
    tag = "rules",
    params(
        ("trigger_ref" = String, Path, description = "Trigger reference"),
        PaginationParams,
        ("X-Attune-Accept-Partial-Sensor-Rules" = Option<bool>, Header,
            description = "Accept a sensor page with explicit unavailable rule IDs")
    ),
    responses(
        (status = 200, description = "List of rules using this trigger", body = PaginatedResponse<RuleSummary>,
            headers(("X-Attune-Sensor-Rule-Delivery-Exhausted" = String,
                description = "Comma-separated rule IDs omitted because the sensor generation reached its delivery cap"),
                ("X-Attune-Sensor-Rule-Delivery-Unavailable" = String,
                    description = "Comma-separated rule IDs whose configuration was unavailable"))),
        (status = 409, description = "Rule delivery is incomplete and the sensor did not accept a partial page"),
        (status = 404, description = "Trigger not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_rules_by_trigger(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(trigger_ref): Path<String>,
    Query(pagination): Query<PaginationParams>,
    request_headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    ensure_sensor_trigger_scope_for_rule_listing(&user, Some(trigger_ref.as_str()))?;
    let visibility = rule_read_visibility(&state, &user).await?;

    let mut filters = RuleSearchFilters {
        visibility,
        limit: pagination.limit(),
        offset: pagination.offset(),
        ..Default::default()
    };
    let accept_partial = accepts_partial_sensor_rules(&request_headers);
    let (result, omissions) = if user.claims.token_type == TokenType::Sensor {
        filters.trigger_ref = Some(trigger_ref);
        list_sensor_rules(&state, &user, filters, accept_partial).await?
    } else {
        let trigger = TriggerRepository::find_by_ref(&state.db, &trigger_ref)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Trigger '{}' not found", trigger_ref)))?;
        filters.trigger = Some(trigger.id);
        (
            RuleRepository::list_search(&state.db, &filters).await?,
            SensorRuleOmissions::default(),
        )
    };
    Ok(rule_list_response(
        result,
        &pagination,
        omissions,
        accept_partial,
    ))
}

/// Get a single rule by reference
#[utoipa::path(
    get,
    path = "/api/v1/rules/{ref}",
    tag = "rules",
    params(
        ("ref" = String, Path, description = "Rule reference")
    ),
    responses(
        (status = 200, description = "Rule details", body = ApiResponse<RuleResponse>),
        (status = 404, description = "Rule not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(rule_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let mut rule = RuleRepository::find_by_ref(&state.db, &rule_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;
    ensure_sensor_trigger_scope_for_rule_read(&user, &rule.r#ref, &rule.trigger_ref)?;
    if user.claims.token_type == TokenType::Sensor {
        let fence = user
            .sensor_workload_fence()
            .map_err(|_| ApiError::Forbidden("Sensor workload fence is unavailable".into()))?;
        let sensor_ref = user
            .claims
            .sensor_ref()
            .map_err(|_| ApiError::Forbidden("Sensor scope is unavailable".into()))?;
        let mut tx = state.db.begin().await?;
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        SensorAdmissionRepository::lock_workload_checks(&mut tx).await?;
        let sensor = SensorRepository::find_by_ref(&mut *tx, sensor_ref)
            .await?
            .ok_or_else(|| ApiError::Forbidden("Sensor owner is unavailable".into()))?;
        if !attune_common::repositories::sensor_workload::SensorWorkloadRepository::lock_current_fence(&mut tx, sensor.id, fence).await? {
            return Err(ApiError::Forbidden("Sensor workload assignment is stale or expired".into()));
        }
        rule = RuleRepository::find_by_id_for_share(&mut tx, rule.id)
            .await?
            .filter(|rule| rule.r#ref == rule_ref)
            .ok_or_else(|| ApiError::NotFound("Rule is unavailable".into()))?;
        ensure_sensor_trigger_scope_for_rule_read(&user, &rule.r#ref, &rule.trigger_ref)?;
        let (generation_id, binding, _) =
            attune_common::repositories::sensor_schema::SensorSchemaRepository::find(
                &mut *tx,
                fence.workload_id,
                fence.generation,
            )
            .await?
            .ok_or_else(|| {
                ApiError::Forbidden("Sensor generation binding is unavailable".into())
            })?;
        if binding.executable.sensor.id != sensor.id {
            return Err(ApiError::Forbidden(
                "Sensor rule delivery owner mismatch".into(),
            ));
        }
        rule.trigger_params =
            sensor_rule_trigger_params(&state, &mut tx, generation_id, &binding, &rule).await?;
        // Managed sensors consume trigger-instance settings, not the rule's
        // action inputs or conditions, which may contain unrelated credentials.
        rule.action_params = serde_json::json!({});
        rule.conditions = serde_json::json!({});
        tx.commit().await?;
    }

    // Rules are private-scoped metadata: scoped-identity callers must hold a
    // rule read grant covering this rule. Deny as NotFound to avoid leaking
    // rule existence to unauthorized callers.
    if let Some(scope) = rule_read_visibility(&state, &user).await? {
        let managing_pack =
            attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
                &state.db,
                attune_common::repositories::runtime_target::ComponentTarget::Rule,
                rule.id,
            )
            .await?;
        if !super::visibility::scope_allows_owned_resource_ref(
            &scope,
            Some(rule.id),
            Some(rule.r#ref.as_str()),
            managing_pack,
        ) {
            return Err(ApiError::NotFound(format!("Rule '{}' not found", rule_ref)));
        }
    }

    let response = ApiResponse::new(RuleResponse::from(rule));

    Ok((StatusCode::OK, Json(response)))
}

/// Create a new rule
#[utoipa::path(
    post,
    path = "/api/v1/rules",
    tag = "rules",
    request_body = CreateRuleRequest,
    responses(
        (status = 201, description = "Rule created successfully", body = ApiResponse<RuleResponse>),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Pack, action, or trigger not found"),
        (status = 409, description = "Rule with same ref already exists"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn create_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Json(request): Json<CreateRuleRequest>,
) -> ApiResult<impl IntoResponse> {
    // v1 persists an ad hoc sponsor, not the originating credential ceiling.
    // A one-time Execute/input check cannot constrain later sponsor IAM growth.
    // Only an Access actor can establish this durable sponsorship.
    if user.claims.token_type != crate::auth::jwt::TokenType::Access {
        return Err(ApiError::Forbidden(
            "Rule creation requires an access token; delegated creator authority cannot be retained"
                .into(),
        ));
    }

    // Validate request
    request.validate()?;

    // Verify pack exists and get its ID
    let pack = PackRepository::find_by_ref(&state.db, &request.pack_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pack '{}' not found", request.pack_ref)))?;

    // Verify action exists and get its ID
    let action = ActionRepository::find_by_ref(&state.db, &request.action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", request.action_ref)))?;
    ensure_action_reference_allowed(&action, Some(&pack.r#ref), "rule", &request.r#ref)?;

    // Verify trigger exists and get its ID
    let trigger = TriggerRepository::find_by_ref(&state.db, &request.trigger_ref)
        .await?
        .ok_or_else(|| {
            ApiError::NotFound(format!("Trigger '{}' not found", request.trigger_ref))
        })?;
    ensure_trigger_reference_allowed(&trigger, Some(&pack.r#ref), "rule", &request.r#ref)?;

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.pack_ref = Some(pack.r#ref.clone());
    ctx.target_ref = Some(request.r#ref.clone());
    authz
        .authorize(
            &user,
            AuthorizationCheck {
                resource: Resource::Rules,
                action: Action::Create,
                context: ctx,
            },
        )
        .await?;

    // Validate trigger parameters against schema
    validate_trigger_params_with_registry(&state.db, &trigger, &request.trigger_params).await?;

    // Validate action parameters against schema
    validate_action_params_with_registry(&state.db, &action, &request.action_params).await?;

    let effective_permission_set_refs = request
        .permission_set_refs
        .clone()
        .unwrap_or_else(|| action.default_execution_permission_set_refs.clone());
    if !effective_permission_set_refs.is_empty()
        && !state
            .authorization_service()
            .can_delegate_permission_sets(&user, &effective_permission_set_refs)
            .await?
    {
        return Err(ApiError::Forbidden(
            "Cannot create rule with execution permission sets beyond current access".to_string(),
        ));
    }

    // Attribute future executions to the already authorized active owner.
    let owner_identity = Some(identity_id);
    let trace_tag_template = request.trace_tag_template.clone();
    let authorized_component_ids = (pack.id, action.id, action.pack, trigger.id);
    let mut tx = state.db.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
    PackRepository::acquire_mutation_lock(&mut tx, &action.pack_ref).await?;
    SensorAdmissionRepository::lock_mutations(&mut tx).await?;
    if RuleRepository::find_by_ref(&mut *tx, &request.r#ref)
        .await?
        .is_some()
    {
        return Err(ApiError::Conflict(format!(
            "Rule with ref '{}' already exists",
            request.r#ref
        )));
    }
    let pack = PackRepository::find_by_ref(&mut *tx, &request.pack_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pack '{}' not found", request.pack_ref)))?;
    let action = ActionRepository::find_by_ref(&mut *tx, &request.action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", request.action_ref)))?;
    let trigger = TriggerRepository::find_by_ref(&mut *tx, &request.trigger_ref)
        .await?
        .ok_or_else(|| {
            ApiError::NotFound(format!("Trigger '{}' not found", request.trigger_ref))
        })?;
    if (pack.id, action.id, action.pack, trigger.id) != authorized_component_ids {
        return Err(ApiError::Conflict(
            "A rule component changed while creation was being authorized".to_string(),
        ));
    }
    let current_permission_set_refs = request
        .permission_set_refs
        .clone()
        .unwrap_or_else(|| action.default_execution_permission_set_refs.clone());
    if current_permission_set_refs != effective_permission_set_refs {
        return Err(ApiError::Conflict(
            "Action permission defaults changed while rule creation was being authorized"
                .to_string(),
        ));
    }
    ensure_action_reference_allowed(&action, Some(&pack.r#ref), "rule", &request.r#ref)?;
    ensure_trigger_reference_allowed(&trigger, Some(&pack.r#ref), "rule", &request.r#ref)?;
    validate_rule_params_with_registry(
        &mut tx,
        &trigger.r#ref,
        trigger.pack,
        trigger.param_schema.as_ref(),
        &request.trigger_params,
    )
    .await?;
    validate_rule_params_with_registry(
        &mut tx,
        &action.r#ref,
        Some(action.pack),
        action.param_schema.as_ref(),
        &request.action_params,
    )
    .await?;
    parse_rule_sensor_placement(
        &request.sensor_worker_selector,
        &request.sensor_worker_tolerations,
        &request.sensor_worker_affinity,
    )?;
    let sensor_placement = RuleSensorPlacementInput {
        selector: request.sensor_worker_selector,
        tolerations: request.sensor_worker_tolerations,
        affinity: request.sensor_worker_affinity,
    };

    // Create rule input
    let rule_input = CreateRuleInput {
        r#ref: request.r#ref,
        pack: pack.id,
        pack_ref: pack.r#ref.clone(),
        label: request.label,
        description: request.description,
        action: action.id,
        action_ref: action.r#ref.clone(),
        trigger: trigger.id,
        trigger_ref: trigger.r#ref.clone(),
        conditions: request.conditions,
        action_params: request.action_params,
        trigger_params: request.trigger_params,
        trace_tag_template,
        permission_set_refs: request.permission_set_refs,
        enabled: request.enabled,
        is_adhoc: true, // Rules created via API are ad-hoc (not from pack installation)
        owner_identity,
    };

    let rule = RuleRepository::create_with_sensor_placement(&mut *tx, rule_input, sensor_placement)
        .await?;
    let requirement = if rule.enabled {
        SensorAdmissionRequirement::Live
    } else {
        SensorAdmissionRequirement::Structural
    };
    reject_sensor_admission(
        SensorAdmissionRepository::assess_rule(&mut tx, rule.id, requirement).await?,
    )?;
    tx.commit().await?;

    // Publish RuleCreated message to notify sensor service
    if let Some(publisher) = state.get_publisher().await {
        let payload = RuleCreatedPayload {
            rule_id: rule.id,
            rule_ref: rule.r#ref.clone(),
            trigger_id: rule.trigger,
            trigger_ref: rule.trigger_ref.clone(),
            action_id: rule.action,
            action_ref: rule.action_ref.clone(),
            trigger_params: Some(rule.trigger_params.clone()),
            enabled: rule.enabled,
        };

        let envelope =
            MessageEnvelope::new(MessageType::RuleCreated, payload).with_source("api-service");

        if let Err(e) = publisher.publish_envelope(&envelope).await {
            warn!(
                "Failed to publish RuleCreated message for rule {}: {}",
                rule.r#ref, e
            );
        } else {
            info!("Published RuleCreated message for rule {}", rule.r#ref);
        }
    }
    if let Err(e) = notify_rule_lifecycle_changed(
        &state.db,
        "rule.created",
        rule.id,
        &rule.r#ref,
        &rule.trigger_ref,
        rule.enabled,
    )
    .await
    {
        warn!(
            "Failed to emit notifier rule.created update for rule {}: {}",
            rule.r#ref, e
        );
    }

    let response = ApiResponse::with_message(RuleResponse::from(rule), "Rule created successfully");

    Ok((StatusCode::CREATED, Json(response)))
}

/// Update an existing rule
#[utoipa::path(
    put,
    path = "/api/v1/rules/{ref}",
    tag = "rules",
    params(
        ("ref" = String, Path, description = "Rule reference")
    ),
    request_body = UpdateRuleRequest,
    responses(
        (status = 200, description = "Rule updated successfully", body = ApiResponse<RuleResponse>),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Rule not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn update_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(rule_ref): Path<String>,
    Json(request): Json<UpdateRuleRequest>,
) -> ApiResult<impl IntoResponse> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "This token type cannot update rules".to_string(),
        ));
    }

    // Validate request
    request.validate()?;

    // Check if rule exists
    let existing_rule = RuleRepository::find_by_ref(&state.db, &rule_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_id = Some(existing_rule.id);
    ctx.managing_pack_id =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
            &state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            existing_rule.id,
        )
        .await?;
    ctx.target_ref = Some(existing_rule.r#ref.clone());
    ctx.pack_ref = Some(existing_rule.pack_ref.clone());
    let authorized_managing_pack =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
            &state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            existing_rule.id,
        )
        .await?;
    ctx.managing_pack_id = authorized_managing_pack;
    authz
        .authorize(
            &user,
            AuthorizationCheck {
                resource: Resource::Rules,
                action: Action::Update,
                context: ctx,
            },
        )
        .await?;

    let action_ref = request
        .action_ref
        .as_deref()
        .unwrap_or(&existing_rule.action_ref);
    let action = ActionRepository::find_by_ref(&state.db, action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", action_ref)))?;
    ensure_action_reference_allowed(
        &action,
        Some(&existing_rule.pack_ref),
        "rule",
        &existing_rule.r#ref,
    )?;

    let trigger_ref = request
        .trigger_ref
        .as_deref()
        .unwrap_or(&existing_rule.trigger_ref);
    let trigger = TriggerRepository::find_by_ref(&state.db, trigger_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Trigger '{}' not found", trigger_ref)))?;
    ensure_trigger_reference_allowed(
        &trigger,
        Some(&existing_rule.pack_ref),
        "rule",
        &existing_rule.r#ref,
    )?;

    if existing_rule.is_adhoc
        && (request
            .action_params
            .as_ref()
            .is_some_and(|value| value != &existing_rule.action_params)
            || request.action_ref.is_some()
                && (action.r#ref != existing_rule.action_ref
                    || existing_rule.action != Some(action.id)))
    {
        validate_action_params_with_registry(
            &state.db,
            &action,
            request
                .action_params
                .as_ref()
                .unwrap_or(&existing_rule.action_params),
        )
        .await?;
    }

    if request
        .trigger_params
        .as_ref()
        .is_some_and(|value| value != &existing_rule.trigger_params)
        || request.trigger_ref.is_some()
            && (trigger.r#ref != existing_rule.trigger_ref
                || existing_rule.trigger != Some(trigger.id))
    {
        validate_trigger_params_with_registry(
            &state.db,
            &trigger,
            request
                .trigger_params
                .as_ref()
                .unwrap_or(&existing_rule.trigger_params),
        )
        .await?;
    }

    let authorized_rule_id = existing_rule.id;
    let authorized_rule_pack = existing_rule.pack;
    let authorized_rule_updated = existing_rule.updated;
    let mut tx = state.db.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(&mut tx)
        .await?;
    PackRepository::acquire_mutation_lock(&mut tx, &action.pack_ref).await?;
    SensorAdmissionRepository::lock_mutations(&mut tx).await?;
    let existing_rule = RuleRepository::find_by_id_for_share(&mut tx, authorized_rule_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;
    let current_managing_pack =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
            &mut *tx,
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            existing_rule.id,
        )
        .await?;
    if existing_rule.id != authorized_rule_id
        || existing_rule.r#ref != rule_ref
        || existing_rule.pack != authorized_rule_pack
        || existing_rule.updated != authorized_rule_updated
        || current_managing_pack != authorized_managing_pack
    {
        return Err(ApiError::Conflict(format!(
            "Rule '{}' changed while the update was being authorized",
            rule_ref
        )));
    }
    // An actual enabled-state transition has the same fresh Access contract as
    // the dedicated lifecycle endpoints. Unchanged full-form fields and metadata
    // edits retain the existing Access/Execution contract and its token ceiling.
    if request
        .enabled
        .is_some_and(|enabled| enabled != existing_rule.enabled)
    {
        super::lifecycle_authorization::existing(
            &state,
            &mut tx,
            &user,
            attune_common::repositories::runtime_target::RuntimeTarget::Component(
                attune_common::repositories::runtime_target::ComponentTarget::Rule,
                existing_rule.id,
            ),
            Action::Update,
        )
        .await?;
    }
    let action_ref = request
        .action_ref
        .as_deref()
        .unwrap_or(&existing_rule.action_ref);
    let action = ActionRepository::find_by_ref(&mut *tx, action_ref)
        .await?
        .filter(|current| current.id == action.id && current.pack == action.pack)
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", action_ref)))?;
    let trigger_ref = request
        .trigger_ref
        .as_deref()
        .unwrap_or(&existing_rule.trigger_ref);
    let trigger = TriggerRepository::find_by_ref(&mut *tx, trigger_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Trigger '{}' not found", trigger_ref)))?;
    ensure_action_reference_allowed(
        &action,
        Some(&existing_rule.pack_ref),
        "rule",
        &existing_rule.r#ref,
    )?;
    ensure_trigger_reference_allowed(
        &trigger,
        Some(&existing_rule.pack_ref),
        "rule",
        &existing_rule.r#ref,
    )?;
    // Compare against the transactionally reread row. Full-form metadata saves
    // carry unchanged behavior fields; their presence alone spends no authority.
    // Rebinding a recreated ref to a new row ID is still a behavioral change.
    let action_changed = request.action_ref.is_some()
        && (action.r#ref != existing_rule.action_ref || existing_rule.action != Some(action.id));
    let trigger_ref_changed = request.trigger_ref.is_some()
        && (trigger.r#ref != existing_rule.trigger_ref
            || existing_rule.trigger != Some(trigger.id));
    let action_params_changed = request
        .action_params
        .as_ref()
        .is_some_and(|value| value != &existing_rule.action_params);
    let trigger_params_changed = request
        .trigger_params
        .as_ref()
        .is_some_and(|value| value != &existing_rule.trigger_params);
    let conditions_changed = request
        .conditions
        .as_ref()
        .is_some_and(|value| value != &existing_rule.conditions);
    let trace_changed = request
        .trace_tag_template
        .as_ref()
        .is_some_and(|value| value != &existing_rule.trace_tag_template);
    let permission_selection_changed = request
        .permission_set_refs
        .as_ref()
        .is_some_and(|value| value != &existing_rule.permission_set_refs);
    let placement_changed = request
        .sensor_worker_selector
        .as_ref()
        .is_some_and(|value| value != &existing_rule.sensor_worker_selector)
        || request
            .sensor_worker_tolerations
            .as_ref()
            .is_some_and(|value| value != &existing_rule.sensor_worker_tolerations)
        || request
            .sensor_worker_affinity
            .as_ref()
            .is_some_and(|value| value != &existing_rule.sensor_worker_affinity);
    let input_fields_changed = action_changed
        || trigger_ref_changed
        || action_params_changed
        || trigger_params_changed
        || conditions_changed
        || trace_changed;
    let behavioral_edit = input_fields_changed || permission_selection_changed || placement_changed;
    let snapshot = if user.claims.token_type == TokenType::Execution {
        Some(
            crate::authz::AuthorizationService::retain_legacy_execution_snapshot_on(&mut tx, &user)
                .await?
                .0,
        )
    } else {
        None
    };
    let mut context = AuthorizationContext::new(identity_id);
    context.target_id = Some(existing_rule.id);
    context.target_ref = Some(existing_rule.r#ref.clone());
    context.pack_ref = Some(existing_rule.pack_ref.clone());
    context.managing_pack_id = current_managing_pack;
    let check = AuthorizationCheck {
        resource: Resource::Rules,
        action: Action::Update,
        context,
    };
    if let Some(snapshot) = &snapshot {
        authz.authorize_with_snapshot(&user, Some(snapshot), check)?;
    } else {
        authz.authorize_access_fresh(&mut tx, &user, check).await?;
    }
    if behavioral_edit {
        // Ad hoc rules retain the sponsor's live authority at future matches.
        // Like creation, changing that durable program requires Access: v1 has
        // no persisted editor credential ceiling to fence future IAM/default
        // changes. Metadata and unchanged full-form saves spend no such grant.
        if existing_rule.is_adhoc && user.claims.token_type != TokenType::Access {
            return Err(ApiError::Forbidden(
                "Changing ad hoc rule behavior requires an access token".into(),
            ));
        }
        let caller = if let Some(snapshot) = &snapshot {
            attune_common::delegation::DelegationAuthority::new(
                identity_id,
                snapshot.identity_attributes.clone(),
                snapshot.grants.clone(),
            )
        } else {
            attune_common::delegation::DelegationAuthority::load_for_share(&mut tx, identity_id)
                .await?
        };
        let mut context = AuthorizationContext::new(identity_id);
        context.target_id = Some(action.id);
        context.target_ref = Some(action.r#ref.clone());
        context.pack_ref = Some(action.pack_ref.clone());
        context.managing_pack_id =
            attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
                &mut *tx,
                attune_common::repositories::runtime_target::ComponentTarget::Action,
                action.id,
            )
            .await?;
        let check = AuthorizationCheck {
            resource: Resource::Actions,
            action: Action::Execute,
            context,
        };
        if let Some(snapshot) = &snapshot {
            authz.authorize_with_snapshot(&user, Some(snapshot), check)?;
        } else {
            authz.authorize_access_fresh(&mut tx, &user, check).await?;
        }
        let refs = request
            .permission_set_refs
            .as_ref()
            .unwrap_or(&existing_rule.permission_set_refs)
            .clone()
            .unwrap_or_else(|| action.default_execution_permission_set_refs.clone());
        if user.claims.token_type == TokenType::Execution
            && refs.iter().any(|reference| reference == "standard")
            && !crate::authz::execution_has_standard_access(&user)
        {
            return Err(ApiError::Forbidden(
                "Rule cannot acquire standard access absent from editor credential".into(),
            ));
        }
        if user.claims.token_type == TokenType::Execution
            && refs.iter().any(|reference| reference == "standard")
        {
            let owners = crate::authz::execution_standard_owner_refs(&user);
            if !owners.contains(&action.r#ref) || !owners.contains(&action.pack_ref) {
                return Err(ApiError::Forbidden(
                    "Rule standard scope exceeds editor credential".into(),
                ));
            }
        }
        if !authz
            .can_delegate_permission_sets_on(&mut tx, &user, &refs)
            .await?
        {
            return Err(ApiError::Forbidden(
                "Rule execution permissions exceed editor authority".into(),
            ));
        }
        attune_common::repositories::rule_authority::RuleAuthorityRepository::require_mutation_authority(
            &mut tx, &existing_rule, &caller,
        ).await?;
        let inputs = serde_json::json!([
            request
                .conditions
                .as_ref()
                .unwrap_or(&existing_rule.conditions),
            request
                .action_params
                .as_ref()
                .unwrap_or(&existing_rule.action_params),
            request
                .trigger_params
                .as_ref()
                .unwrap_or(&existing_rule.trigger_params),
            request
                .trace_tag_template
                .as_ref()
                .unwrap_or(&existing_rule.trace_tag_template),
        ]);
        // Direct config sources retain their configuration contract. Match
        // Pack Read, plus Decrypt for selected protected paths, without restoring values.
        if attune_common::template_resolver::references_pack_configuration(&inputs) {
            let pack_id = existing_rule.pack;
            let revision = attune_common::repositories::component_configuration::ComponentConfigurationRepository::current(
                &mut *tx, "pack", pack_id,
            ).await?.ok_or_else(|| ApiError::Forbidden("Rule configuration binding is unavailable".into()))?;
            let contract = revision.contract()?;
            let compiled =
                attune_common::value_schema::CompiledContract::new(&contract).map_err(|_| {
                    ApiError::Forbidden("Rule configuration contract is unavailable".into())
                })?;
            let mut secret_paths = compiled.secret_paths(&revision.config).map_err(|_| {
                ApiError::Forbidden("Rule configuration projection is unavailable".into())
            })?;
            let stored = attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::find_stored_by_entity(
                &mut *tx,
                attune_common::repositories::component_configuration::ENTITY_COMPONENT_CONFIGURATION,
                revision.id,
            ).await?;
            secret_paths.extend(stored.into_iter().map(|secret| secret.json_path));
            // Analyze selector sensitivity using only path metadata and an empty
            // context. Never restore or evaluate actual configuration values.
            let source_context = attune_common::template_resolver::TemplateContext::new(
                serde_json::json!({}),
                serde_json::json!({}),
                serde_json::json!({}),
            )
            .with_bound_pack_config_secret_paths(revision.id, secret_paths);
            let protected = !attune_common::template_resolver::resolve_templates_with_sensitivity(
                &inputs,
                &source_context,
            )
            .map_err(|_| {
                ApiError::Forbidden("Rule configuration selectors cannot be authorized".into())
            })?
            .secret_paths
            .is_empty();
            let target =
                attune_common::repositories::runtime_target::RuntimeTargetRepository::resolve(
                    &mut tx,
                    attune_common::repositories::runtime_target::RuntimeTarget::Pack(pack_id),
                    identity_id,
                )
                .await?
                .ok_or_else(|| {
                    ApiError::Forbidden("Rule configuration owner is unavailable".into())
                })?;
            let source_actions = if protected {
                vec![Action::Read, Action::Decrypt]
            } else {
                vec![Action::Read]
            };
            for source_action in source_actions {
                let check = AuthorizationCheck {
                    resource: Resource::Packs,
                    action: source_action,
                    context: target.context().clone(),
                };
                if let Some(snapshot) = &snapshot {
                    authz.authorize_with_snapshot(&user, Some(snapshot), check)?;
                } else {
                    // Fresh Access matching resolves actual ownership and current
                    // owner-role membership; Execution snapshots never borrow it.
                    authz.authorize_access_fresh(&mut tx, &user, check).await?;
                }
            }
        }
        let expressions = attune_common::template_resolver::referenced_keystore_expressions(
            &inputs,
            &attune_common::template_resolver::TemplateContext::new(
                serde_json::json!({}),
                serde_json::json!({}),
                serde_json::json!({}),
            ),
        )
        .map_err(|_| {
            ApiError::Forbidden("Rule input selectors cannot be authorized statically".into())
        })?;
        let refs = expressions
            .into_values()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let (keys, ownership) =
            attune_common::repositories::iam_ownership::VerifiedKeyOrigins::keys_by_refs(
                &mut *tx, &refs,
            )
            .await?;
        if keys.len() != refs.len()
            || keys.iter().any(|key| {
                let origin = attune_common::key_access::key_origin(key);
                !caller.key_allows_verified(&origin, Action::Read, &ownership)
                    || key.encrypted
                        && !caller.key_allows_verified(&origin, Action::Decrypt, &ownership)
            })
        {
            return Err(ApiError::Forbidden(
                "Rule input sources exceed editor authority".into(),
            ));
        }
    }
    if existing_rule.is_adhoc && (action_params_changed || action_changed) {
        validate_rule_params_with_registry(
            &mut tx,
            &action.r#ref,
            Some(action.pack),
            action.param_schema.as_ref(),
            request
                .action_params
                .as_ref()
                .unwrap_or(&existing_rule.action_params),
        )
        .await?;
    }
    if trigger_params_changed || trigger_ref_changed {
        validate_rule_params_with_registry(
            &mut tx,
            &trigger.r#ref,
            trigger.pack,
            trigger.param_schema.as_ref(),
            request
                .trigger_params
                .as_ref()
                .unwrap_or(&existing_rule.trigger_params),
        )
        .await?;
    }

    let enabled_after_update = request.enabled.unwrap_or(existing_rule.enabled);
    let was_enabled = existing_rule.enabled;
    let became_enabled = !was_enabled && enabled_after_update;
    let became_disabled = was_enabled && !enabled_after_update;
    let sensor_placement = if placement_changed {
        let placement = RuleSensorPlacementInput {
            selector: request
                .sensor_worker_selector
                .clone()
                .unwrap_or_else(|| existing_rule.sensor_worker_selector.clone()),
            tolerations: request
                .sensor_worker_tolerations
                .clone()
                .unwrap_or_else(|| existing_rule.sensor_worker_tolerations.clone()),
            affinity: request
                .sensor_worker_affinity
                .clone()
                .unwrap_or_else(|| existing_rule.sensor_worker_affinity.clone()),
        };
        parse_rule_sensor_placement(
            &placement.selector,
            &placement.tolerations,
            &placement.affinity,
        )?;
        Some(placement)
    } else {
        None
    };
    let trigger_config_changed =
        trigger_ref_changed || trigger_params_changed || sensor_placement.is_some();
    let admission_changed = trigger_ref_changed || sensor_placement.is_some() || became_enabled;
    let input_change = !existing_rule.is_adhoc && input_fields_changed;
    let policy_change = !existing_rule.is_adhoc && behavioral_edit;
    if input_change {
        // An authorized managed behavior edit retains this purpose-specific
        // ceiling. It neither borrows the editor's Key grants nor recaptures
        // mutable input permission sets under a new runtime policy.
        attune_common::repositories::rule_authority::RuleAuthorityRepository::current(
            &mut tx,
            &existing_rule,
        )
        .await?
        .ok_or_else(|| ApiError::Conflict("Managed rule input authority is unavailable".into()))?;
    }

    // Create update input
    let update_input = UpdateRuleInput {
        label: request.label,
        description: request.description.map(Patch::Set),
        action: request.action_ref.as_ref().map(|_| action.id),
        action_ref: request.action_ref,
        trigger: request.trigger_ref.as_ref().map(|_| trigger.id),
        trigger_ref: request.trigger_ref,
        conditions: request.conditions,
        action_params: request.action_params,
        trigger_params: request.trigger_params,
        trace_tag_template: request.trace_tag_template.map(|template| match template {
            Some(template) => Patch::Set(template),
            None => Patch::Clear,
        }),
        permission_set_refs: request.permission_set_refs.map(|refs| match refs {
            Some(refs) => Patch::Set(refs),
            None => Patch::Clear,
        }),
        enabled: request.enabled,
        ..Default::default()
    };

    let mut rule = RuleRepository::update(&mut *tx, existing_rule.id, update_input).await?;
    if let Some(sensor_placement) = sensor_placement {
        rule =
            RuleRepository::update_sensor_placement(&mut *tx, existing_rule.id, sensor_placement)
                .await?;
    }
    if admission_changed {
        let requirement = if rule.enabled {
            SensorAdmissionRequirement::Live
        } else {
            SensorAdmissionRequirement::Structural
        };
        reject_sensor_admission(
            SensorAdmissionRepository::assess_rule(&mut tx, rule.id, requirement).await?,
        )?;
    }
    if policy_change {
        let revision = attune_common::repositories::managed_component_readmission::ManagedComponentReadmission::rule(&mut tx, rule.id, identity_id).await?
            .ok_or_else(|| ApiError::Conflict("Managed rule admission is unavailable".into()))?;
        let binding = attune_common::runtime_authority::InvocationBinding::Rule {
            rule_ref: rule.r#ref.clone(),
            action_ref: rule.action_ref.clone(),
        };
        let target = attune_common::repositories::managed_executable::ManagedExecutableRepository::resolve_invocation(&mut tx, &revision.policy, &binding).await?;
        let has_input_schema = target.executable.action.param_schema.is_some()
            || target
                .executable
                .workflow_definition
                .as_ref()
                .is_some_and(|workflow| {
                    workflow.param_schema.is_some()
                        || workflow
                            .definition
                            .get("parameters")
                            .is_some_and(|schema| !schema.is_null())
                });
        if has_input_schema {
            let schemas = attune_common::repositories::schema_contract::SchemaContractRepository::materialize_action_pair(&mut tx, &target).await?;
            let contract = attune_common::value_schema::CompiledContract::new(&schemas.input)
                .map_err(|_| {
                    ApiError::ValidationError("Invalid admitted rule input contract".into())
                })?;
            contract
                .validate_rule_secret_templates(&rule.action_params)
                .map_err(|error| {
                    ApiError::ValidationError(format!(
                        "Rule secret parameters require whole Key templates: {error}"
                    ))
                })?;
            contract
                .apply_defaults(&rule.action_params)
                .and_then(|defaulted| contract.validate_authoring(&defaulted))
                .map_err(|error| {
                    ApiError::ValidationError(format!("Invalid admitted rule parameters: {error}"))
                })?;
        }
    }
    tx.commit().await?;

    if let Some(publisher) = state.get_publisher().await {
        if became_disabled || (was_enabled && trigger_ref_changed) {
            let payload = RuleDisabledPayload {
                rule_id: rule.id,
                rule_ref: rule.r#ref.clone(),
                trigger_ref: if trigger_ref_changed {
                    existing_rule.trigger_ref.clone()
                } else {
                    rule.trigger_ref.clone()
                },
            };

            let envelope =
                MessageEnvelope::new(MessageType::RuleDisabled, payload).with_source("api-service");

            if let Err(e) = publisher.publish_envelope(&envelope).await {
                warn!(
                    "Failed to publish RuleDisabled message for updated rule {}: {}",
                    rule.r#ref, e
                );
            } else {
                info!(
                    "Published RuleDisabled message for updated rule {}",
                    rule.r#ref
                );
            }
        }

        if became_enabled || (rule.enabled && trigger_config_changed) {
            let payload = RuleEnabledPayload {
                rule_id: rule.id,
                rule_ref: rule.r#ref.clone(),
                trigger_ref: rule.trigger_ref.clone(),
                trigger_params: Some(rule.trigger_params.clone()),
            };

            let envelope =
                MessageEnvelope::new(MessageType::RuleEnabled, payload).with_source("api-service");

            if let Err(e) = publisher.publish_envelope(&envelope).await {
                warn!(
                    "Failed to publish RuleEnabled message for updated rule {}: {}",
                    rule.r#ref, e
                );
            } else {
                info!(
                    "Published RuleEnabled message for updated rule {}",
                    rule.r#ref
                );
            }
        }
    }

    if became_disabled || (was_enabled && trigger_ref_changed) {
        if let Err(e) = notify_rule_lifecycle_changed(
            &state.db,
            "rule.disabled",
            rule.id,
            &rule.r#ref,
            if trigger_ref_changed {
                &existing_rule.trigger_ref
            } else {
                &rule.trigger_ref
            },
            false,
        )
        .await
        {
            warn!(
                "Failed to emit notifier rule.disabled update for rule {}: {}",
                rule.r#ref, e
            );
        }
    }

    if became_enabled || (rule.enabled && trigger_config_changed) {
        if let Err(e) = notify_rule_lifecycle_changed(
            &state.db,
            "rule.enabled",
            rule.id,
            &rule.r#ref,
            &rule.trigger_ref,
            true,
        )
        .await
        {
            warn!(
                "Failed to emit notifier rule.enabled update for rule {}: {}",
                rule.r#ref, e
            );
        }
    }

    let response = ApiResponse::with_message(RuleResponse::from(rule), "Rule updated successfully");

    Ok((StatusCode::OK, Json(response)))
}

/// Delete a rule
#[utoipa::path(
    delete,
    path = "/api/v1/rules/{ref}",
    tag = "rules",
    params(
        ("ref" = String, Path, description = "Rule reference")
    ),
    responses(
        (status = 200, description = "Rule deleted successfully", body = SuccessResponse),
        (status = 404, description = "Rule not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn delete_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(rule_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    if !matches!(
        user.claims.token_type,
        crate::auth::jwt::TokenType::Access | crate::auth::jwt::TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "This token type cannot administer rules".into(),
        ));
    }

    // Check if rule exists
    let rule = RuleRepository::find_by_ref(&state.db, &rule_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_id = Some(rule.id);
    ctx.managing_pack_id =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
            &state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            rule.id,
        )
        .await?;
    ctx.target_ref = Some(rule.r#ref.clone());
    ctx.pack_ref = Some(rule.pack_ref.clone());
    authz
        .authorize(
            &user,
            AuthorizationCheck {
                resource: Resource::Rules,
                action: Action::Delete,
                context: ctx,
            },
        )
        .await?;

    let mut tx = state.db.begin().await?;
    // The delete trigger requires exclusive graph admission before sensor admission.
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(&mut tx)
        .await?;
    SensorAdmissionRepository::lock_mutations(&mut tx).await?;
    let deleted = RuleRepository::delete(&mut *tx, rule.id).await?;

    if !deleted {
        return Err(ApiError::NotFound(format!("Rule '{}' not found", rule_ref)));
    }
    tx.commit().await?;

    if let Some(publisher) = state.get_publisher().await {
        let payload = RuleDeletedPayload {
            rule_id: rule.id,
            rule_ref: rule.r#ref.clone(),
            trigger_id: rule.trigger,
            trigger_ref: rule.trigger_ref.clone(),
        };

        let envelope =
            MessageEnvelope::new(MessageType::RuleDeleted, payload).with_source("api-service");

        if let Err(e) = publisher.publish_envelope(&envelope).await {
            warn!(
                "Failed to publish RuleDeleted message for rule {}: {}",
                rule.r#ref, e
            );
        } else {
            info!("Published RuleDeleted message for rule {}", rule.r#ref);
        }
    }

    if let Err(e) = notify_rule_lifecycle_changed(
        &state.db,
        "rule.deleted",
        rule.id,
        &rule.r#ref,
        &rule.trigger_ref,
        false,
    )
    .await
    {
        warn!(
            "Failed to emit notifier rule.deleted update for rule {}: {}",
            rule.r#ref, e
        );
    }

    let response = SuccessResponse::new(format!("Rule '{}' deleted successfully", rule_ref));

    Ok((StatusCode::OK, Json(response)))
}

/// Enable a rule
#[utoipa::path(
    post,
    path = "/api/v1/rules/{ref}/enable",
    tag = "rules",
    params(
        ("ref" = String, Path, description = "Rule reference")
    ),
    responses(
        (status = 200, description = "Rule enabled successfully", body = ApiResponse<RuleResponse>),
        (status = 404, description = "Rule not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn enable_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(rule_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let mut tx = state.db.begin().await?;
    // Graph admission must precede the sensor fence and lifecycle owner locks.
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
    SensorAdmissionRepository::lock_mutations(&mut tx).await?;
    // Check if rule exists
    let existing_rule = RuleRepository::find_by_ref(&mut *tx, &rule_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;

    super::lifecycle_authorization::existing(
        &state,
        &mut tx,
        &user,
        attune_common::repositories::runtime_target::RuntimeTarget::Component(
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            existing_rule.id,
        ),
        Action::Update,
    )
    .await?;

    // Update rule to enabled
    let update_input = UpdateRuleInput {
        enabled: Some(true),
        ..Default::default()
    };

    let rule = RuleRepository::update(&mut *tx, existing_rule.id, update_input).await?;
    reject_sensor_admission(
        SensorAdmissionRepository::assess_rule(&mut tx, rule.id, SensorAdmissionRequirement::Live)
            .await?,
    )?;
    tx.commit().await?;

    // Publish RuleEnabled message to notify sensor service
    if let Some(publisher) = state.get_publisher().await {
        let payload = RuleEnabledPayload {
            rule_id: rule.id,
            rule_ref: rule.r#ref.clone(),
            trigger_ref: rule.trigger_ref.clone(),
            trigger_params: Some(rule.trigger_params.clone()),
        };

        let envelope =
            MessageEnvelope::new(MessageType::RuleEnabled, payload).with_source("api-service");

        if let Err(e) = publisher.publish_envelope(&envelope).await {
            warn!(
                "Failed to publish RuleEnabled message for rule {}: {}",
                rule.r#ref, e
            );
        } else {
            info!("Published RuleEnabled message for rule {}", rule.r#ref);
        }
    }
    if let Err(e) = notify_rule_lifecycle_changed(
        &state.db,
        "rule.enabled",
        rule.id,
        &rule.r#ref,
        &rule.trigger_ref,
        true,
    )
    .await
    {
        warn!(
            "Failed to emit notifier rule.enabled update for rule {}: {}",
            rule.r#ref, e
        );
    }

    let response = ApiResponse::with_message(RuleResponse::from(rule), "Rule enabled successfully");

    Ok((StatusCode::OK, Json(response)))
}

/// Disable a rule
#[utoipa::path(
    post,
    path = "/api/v1/rules/{ref}/disable",
    tag = "rules",
    params(
        ("ref" = String, Path, description = "Rule reference")
    ),
    responses(
        (status = 200, description = "Rule disabled successfully", body = ApiResponse<RuleResponse>),
        (status = 404, description = "Rule not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn disable_rule(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(rule_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let mut tx = state.db.begin().await?;
    // Graph admission must precede the sensor fence and lifecycle owner locks.
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
    SensorAdmissionRepository::lock_mutations(&mut tx).await?;
    // Check if rule exists
    let existing_rule = RuleRepository::find_by_ref(&mut *tx, &rule_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Rule '{}' not found", rule_ref)))?;

    super::lifecycle_authorization::existing(
        &state,
        &mut tx,
        &user,
        attune_common::repositories::runtime_target::RuntimeTarget::Component(
            attune_common::repositories::runtime_target::ComponentTarget::Rule,
            existing_rule.id,
        ),
        Action::Update,
    )
    .await?;

    // Update rule to disabled
    let update_input = UpdateRuleInput {
        enabled: Some(false),
        ..Default::default()
    };

    let rule = RuleRepository::update(&mut *tx, existing_rule.id, update_input).await?;
    tx.commit().await?;

    // Publish RuleDisabled message to notify sensor service
    if let Some(publisher) = state.get_publisher().await {
        let payload = RuleDisabledPayload {
            rule_id: rule.id,
            rule_ref: rule.r#ref.clone(),
            trigger_ref: rule.trigger_ref.clone(),
        };

        let envelope =
            MessageEnvelope::new(MessageType::RuleDisabled, payload).with_source("api-service");

        if let Err(e) = publisher.publish_envelope(&envelope).await {
            warn!(
                "Failed to publish RuleDisabled message for rule {}: {}",
                rule.r#ref, e
            );
        } else {
            info!("Published RuleDisabled message for rule {}", rule.r#ref);
        }
    }
    if let Err(e) = notify_rule_lifecycle_changed(
        &state.db,
        "rule.disabled",
        rule.id,
        &rule.r#ref,
        &rule.trigger_ref,
        false,
    )
    .await
    {
        warn!(
            "Failed to emit notifier rule.disabled update for rule {}: {}",
            rule.r#ref, e
        );
    }

    let response =
        ApiResponse::with_message(RuleResponse::from(rule), "Rule disabled successfully");

    Ok((StatusCode::OK, Json(response)))
}

/// Create rule routes
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/rules", get(list_rules).post(create_rule))
        .route("/rules/enabled", get(list_enabled_rules))
        .route(
            "/rules/{ref}",
            get(get_rule).put(update_rule).delete(delete_rule),
        )
        .route("/rules/{ref}/enable", post(enable_rule))
        .route("/rules/{ref}/disable", post(disable_rule))
        .route("/packs/{pack_ref}/rules", get(list_rules_by_pack))
        .route("/actions/{action_ref}/rules", get(list_rules_by_action))
        .route("/triggers/{trigger_ref}/rules", get(list_rules_by_trigger))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::middleware::AuthenticatedUser;
    use attune_common::auth::jwt::Claims;

    #[test]
    fn sensor_rule_list_identifies_exhausted_rules_without_losing_pagination() {
        let params = PaginationParams {
            page: 1,
            page_size: 2,
        };
        let mut accept_partial = HeaderMap::new();
        accept_partial.insert(
            ACCEPT_PARTIAL_SENSOR_RULES,
            HeaderValue::from_static("true"),
        );
        let (status, headers, Json(response)) = rule_list_response(
            RuleSearchResult {
                rows: Vec::new(),
                total: 3,
            },
            &params,
            SensorRuleOmissions {
                exhausted: vec![21, 22],
                unavailable: vec![23],
            },
            accepts_partial_sensor_rules(&accept_partial),
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[SENSOR_RULE_DELIVERY_EXHAUSTED], "21,22");
        assert_eq!(headers[SENSOR_RULE_DELIVERY_UNAVAILABLE], "23");
        assert!(response.items.is_empty());
        assert!(response.pagination.has_next);
        assert_eq!(response.pagination.total_items, Some(3));
        let (status, headers, _) = rule_list_response(
            RuleSearchResult {
                rows: Vec::new(),
                total: 0,
            },
            &params,
            SensorRuleOmissions::default(),
            false,
        );
        assert_eq!(status, StatusCode::OK);
        assert!(!headers.contains_key(SENSOR_RULE_DELIVERY_EXHAUSTED));
        let (status, headers, _) = rule_list_response(
            RuleSearchResult {
                rows: Vec::new(),
                total: 1,
            },
            &params,
            SensorRuleOmissions {
                exhausted: vec![21],
                ..Default::default()
            },
            false,
        );
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(headers[SENSOR_RULE_DELIVERY_EXHAUSTED], "21");
    }

    #[test]
    fn test_rule_routes_structure() {
        // Just verify the router can be constructed
        let _router = routes();
    }

    fn sensor_user(trigger_types: serde_json::Value) -> AuthenticatedUser {
        AuthenticatedUser {
            claims: Claims {
                sub: "1".to_string(),
                login: "sensor.demo".to_string(),
                iat: 1,
                exp: 2,
                token_type: TokenType::Sensor,
                scope: Some("sensor".to_string()),
                metadata: Some(serde_json::json!({
                    "trigger_types": trigger_types
                })),
            },
        }
    }

    #[test]
    fn sensor_tokens_require_explicit_trigger_scope_for_rule_listings() {
        let result = ensure_sensor_trigger_scope_for_rule_listing(
            &sensor_user(serde_json::json!(["core.timer"])),
            None,
        );
        assert!(matches!(result, Err(ApiError::Forbidden(_))));
    }

    #[test]
    fn sensor_tokens_reject_out_of_scope_trigger_rule_listings() {
        let result = ensure_sensor_trigger_scope_for_rule_listing(
            &sensor_user(serde_json::json!(["core.timer"])),
            Some("core.webhook"),
        );
        assert!(matches!(result, Err(ApiError::Forbidden(_))));
    }

    #[test]
    fn sensor_tokens_allow_in_scope_trigger_rule_listings() {
        let result = ensure_sensor_trigger_scope_for_rule_listing(
            &sensor_user(serde_json::json!(["core.timer"])),
            Some("core.timer"),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn sensor_tokens_cannot_use_non_trigger_scoped_rule_endpoints() {
        let result = ensure_sensor_trigger_scoped_rule_endpoint(
            &sensor_user(serde_json::json!(["core.timer"])),
            "/api/v1/rules/enabled",
        );

        match result {
            Err(ApiError::Forbidden(message)) => {
                assert!(message.contains("trigger-scoped endpoints"));
                assert!(message.contains("/api/v1/rules?trigger_ref="));
            }
            other => panic!("expected forbidden error, got {other:?}"),
        }
    }

    #[test]
    fn sensor_tokens_can_read_rule_details_only_within_trigger_scope() {
        let allowed = ensure_sensor_trigger_scope_for_rule_read(
            &sensor_user(serde_json::json!(["core.timer"])),
            "core.demo_rule",
            "core.timer",
        );
        assert!(allowed.is_ok());

        let forbidden = ensure_sensor_trigger_scope_for_rule_read(
            &sensor_user(serde_json::json!(["core.timer"])),
            "core.demo_rule",
            "core.webhook",
        );
        match forbidden {
            Err(ApiError::Forbidden(message)) => {
                assert!(message.contains("core.demo_rule"));
                assert!(message.contains("core.webhook"));
                assert!(message.contains("Allowed trigger_refs: core.timer"));
            }
            other => panic!("expected forbidden error, got {other:?}"),
        }
    }

    #[test]
    fn non_sensor_tokens_preserve_existing_rule_list_access() {
        let user = AuthenticatedUser {
            claims: Claims {
                sub: "1".to_string(),
                login: "testuser".to_string(),
                iat: 1,
                exp: 2,
                token_type: TokenType::Access,
                scope: None,
                metadata: None,
            },
        };

        assert!(ensure_sensor_trigger_scope_for_rule_listing(&user, None).is_ok());
        assert!(ensure_sensor_trigger_scope_for_rule_listing(&user, Some("core.timer")).is_ok());
        assert!(ensure_sensor_trigger_scoped_rule_endpoint(&user, "/api/v1/rules/enabled").is_ok());
        assert!(
            ensure_sensor_trigger_scope_for_rule_read(&user, "core.rule", "core.timer").is_ok()
        );
    }
}
