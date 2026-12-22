//! Paged delivery and status-only acknowledgements for the current bulk lease.

use super::*;
use crate::dto::work_queue::{
    BulkDispatchItem, BulkDispatchOutcome, BulkDispatchPage, BulkDispatchPageQuery,
};
use attune_common::{
    models::{WorkQueueDispatch, WorkQueueDispatchStatus},
    repositories::{
        delegated_execution::DelegatedExecutionRepository,
        runtime_authority::ApprovalEffectFence,
        runtime_target::{RuntimeTarget, RuntimeTargetRepository},
        work_queue::WorkQueueDispatchRepository,
        work_queue_bulk::WorkQueueBulkRepository,
    },
};
use sqlx::{Postgres, Transaction};

struct BulkDispatchRequest {
    transaction: Transaction<'static, Postgres>,
    queue: WorkQueue,
    dispatch: WorkQueueDispatch,
}

impl BulkDispatchRequest {
    async fn begin(
        state: &Arc<AppState>,
        user: &AuthenticatedUser,
        action: RbacAction,
    ) -> ApiResult<Self> {
        let execution = user.execution_id().ok_or_else(|| {
            ApiError::Forbidden("Bulk dispatch delivery requires an execution credential".into())
        })?;
        let dispatch = WorkQueueDispatchRepository::find_by_execution(&state.db, execution)
            .await?
            .ok_or_else(unavailable)?;
        let queue = WorkQueueRepository::find_by_id(&state.db, dispatch.queue)
            .await?
            .ok_or_else(unavailable)?;
        preflight_item(state, user, action, &queue).await?;

        let mut transaction = state.db.begin().await?;
        SchemaTypeRepository::lock_selection(&mut transaction).await?;
        lock_unchanged_input_edit_queue(&mut transaction, &queue).await?;
        Ok(Self {
            transaction,
            queue,
            dispatch,
        })
    }

    /// The queue and selected item leases are held before checking the running
    /// execution attempt, in the same order as queue completion.
    async fn authorize(
        &mut self,
        user: &AuthenticatedUser,
        target: RuntimeTarget,
        action: RbacAction,
    ) -> ApiResult<Option<ApprovalEffectFence>> {
        let conn = &mut *self.transaction;
        let dispatch =
            WorkQueueDispatchRepository::find_by_execution(&mut *conn, self.dispatch.execution)
                .await?
                .filter(|row| {
                    row.id == self.dispatch.id
                        && row.queue == self.queue.id
                        && matches!(
                            row.status,
                            WorkQueueDispatchStatus::Leased | WorkQueueDispatchStatus::Dispatched
                        )
                })
                .ok_or_else(unavailable)?;
        if !WorkQueueBulkRepository::uses_api_delivery(conn, dispatch.id).await? {
            return Err(unavailable());
        }
        if let Some(authority) = user.recorded_runtime_authority(conn).await? {
            let resolved = RuntimeTargetRepository::resolve(
                conn,
                target,
                authority.credential_binding().sponsor_identity_id,
            )
            .await?
            .ok_or_else(unavailable)?;
            if !authority.allows_target(&resolved, action) {
                return Err(ApiError::Forbidden(
                    "Bulk dispatch item operation denied".into(),
                ));
            }
            authority.ensure_fresh_on(conn).await?;
            Ok(Some(authority.effect_fence().clone()))
        } else {
            DelegatedExecutionRepository::validate_claims(conn, &user.claims)
                .await?
                .filter(|(execution, _)| *execution == dispatch.execution)
                .ok_or_else(unavailable)?;
            Ok(None)
        }
    }

    async fn finish(mut self, fence: Option<ApprovalEffectFence>) -> ApiResult<()> {
        if let Some(fence) = fence {
            fence.ensure_fresh_on(&mut self.transaction).await?;
        }
        self.transaction.commit().await?;
        Ok(())
    }
}

fn unavailable() -> ApiError {
    ApiError::NotFound("Active API bulk dispatch or item unavailable".into())
}

#[utoipa::path(
    get,
    path = "/api/v1/queue-dispatches/current/items",
    operation_id = "list_current_bulk_dispatch_items",
    tag = "queues",
    params(BulkDispatchPageQuery),
    responses((status = 200, description = "Unacknowledged items from the caller's bulk dispatch", body = ApiResponse<BulkDispatchPage>)),
    security(("bearer_auth" = []))
)]
pub(crate) async fn list_items(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Query(query): Query<BulkDispatchPageQuery>,
) -> ApiResult<Json<ApiResponse<BulkDispatchPage>>> {
    let mut request = BulkDispatchRequest::begin(&state, &user, RbacAction::Read).await?;
    let limit = query.limit.unwrap_or(16).clamp(1, 32);
    let mut items = WorkQueueBulkRepository::pending_items(
        &mut request.transaction,
        request.queue.id,
        request.dispatch.execution,
        request.dispatch.id,
        query.after.unwrap_or_default(),
        limit + 1,
    )
    .await?;
    let fence = request
        .authorize(
            &user,
            RuntimeTarget::QueueItems(request.queue.id),
            RbacAction::Read,
        )
        .await?;
    let has_more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let next_after = items.last().filter(|_| has_more).map(|item| item.id);
    let mut response = Vec::with_capacity(items.len());
    for item in &items {
        response.push(BulkDispatchItem {
            id: item.id,
            priority: item.priority,
            payload: restore_queue_payload(
                &state,
                &user,
                &mut request.transaction,
                &request.queue,
                item,
            )
            .await?,
        });
    }
    request.finish(fence).await?;
    Ok(Json(ApiResponse::new(BulkDispatchPage {
        items: response,
        next_after,
    })))
}

#[utoipa::path(
    put,
    path = "/api/v1/queue-dispatches/current/items/{item_id}/outcome",
    operation_id = "set_current_bulk_dispatch_item_outcome",
    tag = "queues",
    params(("item_id" = i64, Path, description = "Leased item ID")),
    request_body = BulkDispatchOutcome,
    responses(
        (status = 204, description = "Outcome recorded"),
        (status = 409, description = "A different outcome is already recorded")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn put_outcome(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(item_id): Path<i64>,
    Json(outcome): Json<BulkDispatchOutcome>,
) -> ApiResult<StatusCode> {
    let mut request = BulkDispatchRequest::begin(&state, &user, RbacAction::Update).await?;
    if !WorkQueueBulkRepository::lock_item(
        &mut request.transaction,
        request.queue.id,
        request.dispatch.execution,
        item_id,
    )
    .await?
    {
        return Err(unavailable());
    }
    let fence = request
        .authorize(&user, RuntimeTarget::QueueItem(item_id), RbacAction::Update)
        .await?;
    WorkQueueBulkRepository::submit_outcome(
        &mut request.transaction,
        request.dispatch.id,
        item_id,
        outcome.status,
    )
    .await
    .map_err(|error| match error {
        attune_common::Error::InvalidState(message) => ApiError::Conflict(message),
        other => other.into(),
    })?;
    request.finish(fence).await?;
    Ok(StatusCode::NO_CONTENT)
}
