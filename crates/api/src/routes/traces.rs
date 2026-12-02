//! Trace report API route.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};

use attune_common::audit::AuditRepository;
use attune_common::rbac::{Action as RbacAction, AuthorizationContext, Grant, Resource};
use attune_common::repositories::{
    event::{EnforcementRepository, EventRepository},
    execution::{ExecutionRepository, ExecutionWithRefs},
    iam_ownership::IamOwnershipRepository,
    identity::IdentityRepository,
    work_queue::{WorkQueueDispatchRepository, WorkQueueItemRepository, WorkQueueRepository},
    FindById,
};
use attune_common::trace_tag::normalize_trace_tag;

use crate::auth::{
    jwt::TokenType,
    middleware::{AuthenticatedUser, RequireAuth},
};
use crate::authz::{AuthorizationService, AuthorizationSnapshot};
use crate::dto::{
    event::EventSummary,
    execution::ExecutionSummary,
    trace::{TraceEnforcementSummary, TraceReportResponse, TraceWorkQueueDispatchSummary},
    work_queue::WorkQueueItemResponse,
    ApiResponse,
};
use crate::middleware::{ApiError, ApiResult};
use crate::state::AppState;

const MANUAL_ORIGIN_LOOKUP_BUDGET: Duration = Duration::from_millis(250);

#[utoipa::path(
    get,
    path = "/api/v1/traces/{trace_tag}",
    tag = "traces",
    params(
        ("trace_tag" = String, Path, description = "Exact trace tag to report")
    ),
    responses(
        (status = 200, description = "Trace activity report", body = ApiResponse<TraceReportResponse>),
        (status = 400, description = "Invalid trace tag"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_trace_report(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(trace_tag): Path<String>,
) -> ApiResult<impl IntoResponse> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "Trace reports are only available to access or execution identities".to_string(),
        ));
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let grants = authz.effective_grants(&user).await?;

    let can_read_executions = has_resource_read_grant(&grants, Resource::Executions);
    let can_read_enforcements = has_resource_read_grant(&grants, Resource::Enforcements);
    let can_read_events = has_resource_read_grant(&grants, Resource::Events);

    let identity = IdentityRepository::find_by_id(&state.db, identity_id)
        .await?
        .ok_or_else(|| ApiError::Unauthorized("Identity not found".to_string()))?;
    let identity_attributes = match identity.attributes {
        serde_json::Value::Object(map) => map.into_iter().collect(),
        _ => HashMap::new(),
    };

    let normalized = normalize_trace_tag(&trace_tag)
        .map_err(|e| ApiError::BadRequest(format!("Invalid trace_tag: {e}")))?;

    let executions = ExecutionRepository::list_by_trace_tag(&state.db, &normalized).await?;
    let execution_ids: Vec<i64> = executions.iter().map(|execution| execution.id).collect();

    let mut ancestor_cache: HashMap<Option<i64>, Vec<i64>> = HashMap::new();
    let ancestors =
        if can_read_executions && !has_unconstrained_read_grant(&grants, Resource::Executions) {
            ExecutionRepository::ancestor_executor_ids_by_ids(&state.db, &execution_ids).await?
        } else {
            HashMap::new()
        };
    for execution in &executions {
        ancestor_cache.insert(
            execution.parent,
            ancestors.get(&execution.id).cloned().unwrap_or_default(),
        );
    }
    let execution_packs = if grants.iter().any(|grant| {
        grant.resource == Resource::Executions
            && grant
                .constraints
                .as_ref()
                .is_some_and(|scope| scope.managing_pack_id.is_some())
    }) {
        attune_common::repositories::iam_ownership::IamOwnershipRepository::execution_packs(
            &state.db,
            &execution_ids,
        )
        .await?
    } else {
        HashMap::new()
    };
    let mut visible_execution_ids = HashSet::new();
    let mut visible_execution_rows = Vec::new();

    if can_read_executions {
        let global_execution_read = has_unconstrained_read_grant(&grants, Resource::Executions);
        for execution in &executions {
            let allowed = if global_execution_read {
                true
            } else {
                execution_visible_for_trace(
                    &state,
                    &grants,
                    identity_id,
                    &identity_attributes,
                    execution,
                    &mut ancestor_cache,
                    execution_packs.get(&execution.id).copied(),
                )
                .await?
            };

            if allowed {
                visible_execution_ids.insert(execution.id);
                visible_execution_rows.push(execution.clone());
            }
        }
    }

    let mut seen_enforcement_ids = HashSet::new();
    let mut fetched_enforcements = Vec::new();
    for enforcement_id in executions
        .iter()
        .filter_map(|execution| execution.enforcement)
    {
        if !seen_enforcement_ids.insert(enforcement_id) {
            continue;
        }
        if let Some(enforcement) =
            EnforcementRepository::find_by_id(&state.db, enforcement_id).await?
        {
            fetched_enforcements.push(enforcement);
        }
    }

    let mut visible_enforcement_ids = HashSet::new();
    let rule_owners = if grants.iter().any(|grant| {
        grant.resource == Resource::Enforcements
            && grant
                .constraints
                .as_ref()
                .is_some_and(|scope| scope.managing_pack_id.is_some())
    }) {
        let ids = fetched_enforcements
            .iter()
            .filter_map(|row| row.rule)
            .collect::<Vec<_>>();
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_refs_and_packs(&state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Rule, &ids).await?.into_iter()
            .map(|(id, reference, pack)| ((id,reference),pack)).collect::<HashMap<_,_>>()
    } else {
        HashMap::new()
    };
    let mut visible_enforcements = Vec::new();
    if can_read_enforcements {
        let global_enforcement_read = has_unconstrained_read_grant(&grants, Resource::Enforcements);
        for enforcement in &fetched_enforcements {
            let allowed = if global_enforcement_read {
                true
            } else {
                enforcement_visible_for_trace(
                    &grants,
                    identity_id,
                    &identity_attributes,
                    enforcement,
                    enforcement.rule.and_then(|id| {
                        rule_owners
                            .get(&(id, enforcement.rule_ref.clone()))
                            .copied()
                            .flatten()
                    }),
                )
            };
            if allowed {
                visible_enforcement_ids.insert(enforcement.id);
                visible_enforcements.push(enforcement.clone());
            }
        }
    }

    let mut seen_event_ids = HashSet::new();
    let mut fetched_events = Vec::new();
    for event_id in fetched_enforcements
        .iter()
        .filter_map(|enforcement| enforcement.event)
    {
        if !seen_event_ids.insert(event_id) {
            continue;
        }
        if let Some(event) = EventRepository::find_by_id(&state.db, event_id).await? {
            fetched_events.push(event);
        }
    }

    let mut visible_event_ids = HashSet::new();
    let mut trigger_owners = HashMap::new();
    let local_event_scope = grants.iter().any(|grant| {
        grant.resource == Resource::Events
            && grant
                .constraints
                .as_ref()
                .is_some_and(|scope| scope.managing_pack_id.is_some())
    });
    if local_event_scope {
        let ids = fetched_events
            .iter()
            .filter_map(|row| row.trigger)
            .collect::<Vec<_>>();
        for (id, reference, pack) in attune_common::repositories::iam_ownership::IamOwnershipRepository::component_refs_and_packs(&state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Trigger, &ids).await? {trigger_owners.insert((id,reference),pack);}
    }
    let mut visible_events = Vec::new();
    if can_read_events {
        let global_event_read = has_unconstrained_read_grant(&grants, Resource::Events);
        for event in fetched_events {
            let allowed = if global_event_read {
                true
            } else {
                event_visible_for_trace(
                    &grants,
                    identity_id,
                    &identity_attributes,
                    &event,
                    event.trigger.and_then(|id| {
                        trigger_owners
                            .get(&(id, event.trigger_ref.clone()))
                            .copied()
                            .flatten()
                    }),
                )
            };
            if allowed {
                visible_event_ids.insert(event.id);
                visible_events.push(event);
            }
        }
    }

    // Include origin event even when no enforcement/execution was created yet.
    if can_read_events {
        let global_event_read = has_unconstrained_read_grant(&grants, Resource::Events);
        if let Some((prefix, id)) = parse_default_trace_id(&normalized) {
            if let Some(event) = EventRepository::find_by_id(&state.db, id).await? {
                if local_event_scope {
                    if let Some(trigger) = event.trigger {
                        if !trigger_owners.contains_key(&(trigger, event.trigger_ref.clone())) {
                            for (id, reference, pack) in attune_common::repositories::iam_ownership::IamOwnershipRepository::component_refs_and_packs(&state.db,
                            attune_common::repositories::runtime_target::ComponentTarget::Trigger, &[trigger]).await? {trigger_owners.insert((id,reference),pack);}
                        }
                    }
                }
                let allowed = global_event_read
                    || event_visible_for_trace(
                        &grants,
                        identity_id,
                        &identity_attributes,
                        &event,
                        event.trigger.and_then(|id| {
                            trigger_owners
                                .get(&(id, event.trigger_ref.clone()))
                                .copied()
                                .flatten()
                        }),
                    );
                if event.trigger_ref == prefix && allowed && visible_event_ids.insert(event.id) {
                    visible_events.push(event);
                }
            }
        }
    }

    let visible_execution_id_list = visible_execution_ids.iter().copied().collect::<Vec<_>>();
    let can_read_queue_items = has_resource_read_grant(&grants, Resource::QueueItems)
        || has_resource_read_grant(&grants, Resource::Queues);
    let (queue_dispatches, queue_items) = if can_read_queue_items {
        let dispatches =
            WorkQueueDispatchRepository::list_by_executions(&state.db, &visible_execution_id_list)
                .await?;
        let mut items =
            WorkQueueItemRepository::list_by_related_executions(&state.db, &execution_ids).await?;

        // Include the origin item even before a dispatch or execution exists.
        if let Some((prefix, id)) = parse_default_trace_id(&normalized) {
            if !items.iter().any(|item| item.id == id) {
                if let Some(item) = WorkQueueItemRepository::find_by_id(&state.db, id).await? {
                    if item.queue_ref == prefix {
                        items.push(item);
                    }
                }
            }
        }
        let queue_ids = dispatches
            .iter()
            .map(|dispatch| dispatch.queue)
            .chain(items.iter().map(|item| item.queue))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let visible_queues = visible_queues_for_trace(
            &state,
            &user,
            identity_id,
            &identity_attributes,
            &grants,
            &queue_ids,
        )
        .await?;
        let queue_dispatches = dispatches
            .into_iter()
            .filter(|dispatch| visible_queues.contains(&dispatch.queue))
            .map(TraceWorkQueueDispatchSummary::from)
            .collect::<Vec<_>>();
        let mut queue_items = Vec::new();
        for item in items {
            if !visible_queues.contains(&item.queue) {
                continue;
            }
            let mut response = WorkQueueItemResponse::from(item);
            response.requested_by_execution = response
                .requested_by_execution
                .filter(|id| visible_execution_ids.contains(id));
            response.leased_execution = response
                .leased_execution
                .filter(|id| visible_execution_ids.contains(id));
            response.requested_by_enforcement = response
                .requested_by_enforcement
                .filter(|id| visible_enforcement_ids.contains(id));
            queue_items.push(response);
        }
        (queue_dispatches, queue_items)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut origins = Vec::new();
    if !visible_events.is_empty() {
        origins.push("event".to_string());
    }
    if !queue_items.is_empty() || !queue_dispatches.is_empty() {
        origins.push("work_queue_item".to_string());
    }
    if visible_enforcements.is_empty() && queue_dispatches.is_empty() && queue_items.is_empty() {
        // Positive evidence avoids inferring origins from hidden queue rows.
        if let Some(first) = visible_execution_rows.first() {
            match tokio::time::timeout(
                MANUAL_ORIGIN_LOOKUP_BUDGET,
                AuditRepository::has_manual_execution_request(
                    &state.db,
                    &visible_execution_id_list,
                    first.created,
                    MANUAL_ORIGIN_LOOKUP_BUDGET,
                ),
            )
            .await
            {
                Ok(Ok(true)) => origins.push("manual_execution".to_string()),
                Ok(Ok(false)) | Err(_) => {}
                Ok(Err(error)) => tracing::warn!(%error, "Could not determine manual trace origin"),
            }
        }
    }

    let mut execution_summaries = Vec::with_capacity(visible_execution_rows.len());
    for execution in visible_execution_rows {
        let mut summary = ExecutionSummary::from(execution);
        if summary
            .parent
            .is_some_and(|parent_id| !visible_execution_ids.contains(&parent_id))
        {
            summary.parent = None;
        }
        if summary
            .original_execution
            .is_some_and(|original_id| !visible_execution_ids.contains(&original_id))
        {
            summary.original_execution = None;
        }
        if summary
            .enforcement
            .is_some_and(|enforcement_id| !visible_enforcement_ids.contains(&enforcement_id))
        {
            summary.enforcement = None;
            summary.rule_ref = None;
            summary.trigger_ref = None;
        }
        execution_summaries.push(summary);
    }

    let mut enforcement_summaries = Vec::with_capacity(visible_enforcements.len());
    for enforcement in visible_enforcements {
        let mut summary = TraceEnforcementSummary::from(enforcement);
        if summary
            .event
            .is_some_and(|event_id| !visible_event_ids.contains(&event_id))
        {
            summary.event = None;
        }
        enforcement_summaries.push(summary);
    }

    let response = TraceReportResponse {
        trace_tag: normalized,
        origins,
        executions: execution_summaries,
        enforcements: enforcement_summaries,
        events: visible_events.into_iter().map(EventSummary::from).collect(),
        queue_dispatches,
        queue_items,
    };

    Ok((StatusCode::OK, Json(ApiResponse::new(response))))
}

/// Resolve the trace's distinct queue targets and grant scopes in batches.
async fn visible_queues_for_trace(
    state: &AppState,
    user: &AuthenticatedUser,
    identity_id: i64,
    identity_attributes: &HashMap<String, serde_json::Value>,
    grants: &[Grant],
    queue_ids: &[i64],
) -> ApiResult<HashSet<i64>> {
    if queue_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let grants = grants
        .iter()
        .filter(|grant| matches!(grant.resource, Resource::Queues | Resource::QueueItems))
        .cloned()
        .collect::<Vec<_>>();
    let resolved_grants = IamOwnershipRepository::resolve_pack_owner_grants(
        &state.db,
        identity_id,
        grants.clone(),
        user.claims.token_type == TokenType::Access,
    )
    .await?;
    let snapshot = AuthorizationSnapshot {
        identity_id,
        identity_attributes: identity_attributes.clone(),
        grants: resolved_grants,
    };
    let caller_packs = super::work_queues::execution_caller_pack_refs(user);
    Ok(
        WorkQueueRepository::list_visibility_targets(&state.db, queue_ids)
            .await?
            .into_iter()
            .filter(|target| {
                super::work_queues::queue_item_readable_from_snapshot(
                    target,
                    &grants,
                    &snapshot,
                    &caller_packs,
                )
            })
            .map(|target| target.id)
            .collect(),
    )
}

fn has_resource_read_grant(grants: &[Grant], resource: Resource) -> bool {
    grants
        .iter()
        .any(|grant| grant.resource == resource && grant.actions.contains(&RbacAction::Read))
}

fn has_unconstrained_read_grant(grants: &[Grant], resource: Resource) -> bool {
    grants.iter().any(|grant| {
        grant.resource == resource
            && grant.actions.contains(&RbacAction::Read)
            && grant.constraints.is_none()
    })
}

async fn execution_visible_for_trace(
    state: &Arc<AppState>,
    grants: &[Grant],
    identity_id: i64,
    identity_attributes: &HashMap<String, serde_json::Value>,
    execution: &ExecutionWithRefs,
    ancestor_cache: &mut HashMap<Option<i64>, Vec<i64>>,
    managing_pack_id: Option<i64>,
) -> ApiResult<bool> {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.managing_pack_id = managing_pack_id;
    ctx.identity_attributes = identity_attributes.clone();
    ctx.target_id = Some(execution.id);
    ctx.target_ref = Some(execution.action_ref.clone());
    ctx.pack_ref = execution
        .action_ref
        .split_once('.')
        .map(|(pack, _)| pack.to_string());
    ctx.owner_identity_id = execution.executor;
    ctx.execution_owner_identity_id = execution.executor;
    ctx.execution_ancestor_identity_ids =
        execution_ancestor_identity_ids_for_trace(state, execution.parent, ancestor_cache).await?;

    Ok(AuthorizationService::is_allowed(
        grants,
        Resource::Executions,
        RbacAction::Read,
        &ctx,
    ))
}

async fn execution_ancestor_identity_ids_for_trace(
    state: &Arc<AppState>,
    parent_id: Option<i64>,
    cache: &mut HashMap<Option<i64>, Vec<i64>>,
) -> ApiResult<Vec<i64>> {
    if let Some(cached) = cache.get(&parent_id) {
        return Ok(cached.clone());
    }

    let mut identities = Vec::new();
    let mut current_parent = parent_id;
    let mut guard = 0u32;
    while let Some(current_id) = current_parent {
        guard += 1;
        if guard > 64 {
            break;
        }
        let Some(parent) = ExecutionRepository::find_by_id(&state.db, current_id).await? else {
            break;
        };
        if let Some(executor) = parent.executor {
            identities.push(executor);
        }
        current_parent = parent.parent;
    }
    identities.sort_unstable();
    identities.dedup();
    cache.insert(parent_id, identities.clone());
    Ok(identities)
}

fn enforcement_visible_for_trace(
    grants: &[Grant],
    identity_id: i64,
    identity_attributes: &HashMap<String, serde_json::Value>,
    enforcement: &attune_common::models::event::Enforcement,
    managing_pack_id: Option<i64>,
) -> bool {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.managing_pack_id = managing_pack_id;
    ctx.identity_attributes = identity_attributes.clone();
    ctx.target_id = Some(enforcement.id);
    ctx.target_ref = Some(enforcement.rule_ref.clone());
    ctx.pack_ref = enforcement
        .rule_ref
        .split_once('.')
        .map(|(pack, _)| pack.to_string());

    AuthorizationService::is_allowed(grants, Resource::Enforcements, RbacAction::Read, &ctx)
}

fn event_visible_for_trace(
    grants: &[Grant],
    identity_id: i64,
    identity_attributes: &HashMap<String, serde_json::Value>,
    event: &attune_common::models::event::Event,
    managing_pack_id: Option<i64>,
) -> bool {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.managing_pack_id = managing_pack_id;
    ctx.identity_attributes = identity_attributes.clone();
    ctx.target_id = Some(event.id);
    ctx.target_ref = Some(event.trigger_ref.clone());
    ctx.pack_ref = event
        .trigger_ref
        .split_once('.')
        .map(|(pack, _)| pack.to_string());

    AuthorizationService::is_allowed(grants, Resource::Events, RbacAction::Read, &ctx)
}

fn parse_default_trace_id(trace_tag: &str) -> Option<(&str, i64)> {
    let (prefix, id) = trace_tag.rsplit_once('.')?;
    let parsed_id = id.parse::<i64>().ok()?;
    if prefix.is_empty() {
        return None;
    }
    Some((prefix, parsed_id))
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/traces/{trace_tag}", get(get_trace_report))
}
