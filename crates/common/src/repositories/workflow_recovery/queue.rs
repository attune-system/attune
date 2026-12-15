//! Transfer a still-held managed queue dispatch to a clean-entry workflow recovery.
use super::*;
use crate::{
    models::{WorkQueueConfig, WorkQueueDispatch, WorkQueueDispatchStatus, WorkQueueItemStatus},
    repositories::{
        accepted_batch_dependency::{
            AcceptedBatchDependencyRepository, QueueDispatchRebinding, MAX_ACCEPTED_BATCH_ITEMS,
        },
        runtime_authority::RuntimeAdmissionRecord,
        work_queue::{
            CreateWorkQueueDispatchInput, UpdateWorkQueueDispatchInput, UpdateWorkQueueItemInput,
            WorkQueueDispatchRepository, WorkQueueItemRepository, WorkQueueRepository,
        },
        Create, Patch, Update,
    },
    runtime_authority::{InvocationBinding, RequestAttribution},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct QueueRecoverySource {
    queue: Id,
    dispatch: Id,
    item: Id,
    attempt: i32,
    retry_limit: u32,
    pub(super) expires_at: DateTime<Utc>,
    lease_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_dispatch: Option<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional_items: Vec<QueueRecoveryItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct QueueRecoveryItem {
    item: Id,
    attempt: i32,
}

pub(super) struct QueueHandoff {
    pub token: Uuid,
    dispatch: Id,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ManifestDispatch {
    queue: Id,
    dispatch: Option<Id>,
    retry_limit: u32,
}

#[derive(sqlx::FromRow)]
struct Lease {
    id: Id,
    queue: Id,
    lease_token: Option<Uuid>,
    lease_expires_at: Option<DateTime<Utc>>,
    attempt_count: i32,
}

fn active(dispatch: &WorkQueueDispatch) -> bool {
    matches!(
        dispatch.status,
        WorkQueueDispatchStatus::Leased | WorkQueueDispatchStatus::Dispatched
    )
}

async fn lock_items(conn: &mut PgConnection, execution: Id) -> Result<Vec<Lease>> {
    Ok(sqlx::query_as(
        "SELECT id,queue,lease_token,lease_expires_at,attempt_count FROM work_queue_item
         WHERE leased_execution=$1 AND status='leased' ORDER BY id LIMIT $2 FOR UPDATE",
    )
    .bind(execution)
    .bind(MAX_ACCEPTED_BATCH_ITEMS as i64 + 1)
    .fetch_all(conn)
    .await?)
}

/// The queue completion path takes queue, item and dispatch locks before
/// observing its source execution. Recovery uses the same order.
pub(super) async fn lock_source(conn: &mut PgConnection, execution: Id) -> Result<bool> {
    if let Some(dispatch) =
        WorkQueueDispatchRepository::find_by_execution(&mut *conn, execution).await?
    {
        WorkQueueRepository::find_by_id_for_share(conn, dispatch.queue).await?;
        lock_items(conn, execution).await?;
        WorkQueueDispatchRepository::find_by_execution_for_update(conn, execution).await?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) async fn prove(
    conn: &mut PgConnection,
    execution: &Execution,
    dispatch: Option<&WorkQueueDispatch>,
    admitted: Option<&QueueRecoverySource>,
    record: &RuntimeAdmissionRecord,
    key: &str,
) -> std::result::Result<QueueRecoverySource, RecoveryProofError> {
    use RecoveryUnavailable::{AuthorityUnavailable, QueueLeaseUnavailable, UnsupportedSource};
    let unavailable = || RecoveryProofError::Unavailable(QueueLeaseUnavailable);
    let (
        InvocationBinding::Queue {
            queue_ref,
            action_ref,
        },
        RequestAttribution::QueueBatch {
            queue_ref: attributed,
            items,
        },
    ) = (&record.authority.binding, &record.authority.attribution)
    else {
        return Err(UnsupportedSource.into());
    };
    if items.is_empty()
        || items.len() > MAX_ACCEPTED_BATCH_ITEMS
        || queue_ref != attributed
        || action_ref != &execution.action_ref
    {
        return Err(UnsupportedSource.into());
    }
    let manifests: Vec<(Id, Value)> = sqlx::query_as(
        "SELECT item,proof FROM runtime_accepted_batch_item
         WHERE admission=$1 ORDER BY item LIMIT $2 FOR SHARE",
    )
    .bind(record.id)
    .bind(MAX_ACCEPTED_BATCH_ITEMS as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    if !manifests.iter().map(|(item, _)| item).eq(items.keys()) {
        return Err(AuthorityUnavailable.into());
    }
    let mut control = None;
    let mut members = Vec::with_capacity(manifests.len());
    for (item, proof) in manifests {
        AcceptedBatchDependencyRepository::authenticate_queue_member(
            conn, record.id, item, &proof, key,
        )
        .await
        .map_err(authority_error)?;
        let payload = &proof["queue_payload"];
        let dispatch_id = match (
            proof["template"]["batch_mode"].as_str(),
            &payload["dispatch"],
        ) {
            (Some("single"), Value::Null) if items.len() == 1 => None,
            (Some("batch"), value) => Some(
                value
                    .as_i64()
                    .filter(|id| *id > 0)
                    .ok_or(AuthorityUnavailable)?,
            ),
            _ => return Err(UnsupportedSource.into()),
        };
        let config: WorkQueueConfig = serde_json::from_value(proof["template"]["config"].clone())
            .map_err(|_| AuthorityUnavailable)?;
        let accepted = ManifestDispatch {
            queue: payload["queue"].as_i64().ok_or(AuthorityUnavailable)?,
            dispatch: dispatch_id,
            retry_limit: config
                .dispatch
                .and_then(|dispatch| dispatch.retry_limit)
                .unwrap_or_default(),
        };
        if control
            .replace(accepted)
            .is_some_and(|prior| prior != accepted)
        {
            return Err(AuthorityUnavailable.into());
        }
        let attempt = payload["context"]["attempt_count"]
            .as_i64()
            .and_then(|attempt| i32::try_from(attempt).ok())
            .ok_or(AuthorityUnavailable)?;
        members.push(QueueRecoveryItem { item, attempt });
    }
    let control = control.ok_or(AuthorityUnavailable)?;
    if let Some(admitted) = admitted {
        if !admitted.members().eq(members)
            || admitted.queue != control.queue
            || admitted.recorded_dispatch != control.dispatch
            || admitted
                .recorded_dispatch
                .is_some_and(|id| id != admitted.dispatch)
            || admitted.retry_limit != control.retry_limit
        {
            return Err(AuthorityUnavailable.into());
        }
        return Ok(admitted.clone());
    }
    let dispatch = dispatch
        .filter(|dispatch| {
            active(dispatch)
                && dispatch.queue == control.queue
                && dispatch.queue_ref == *queue_ref
                && Some(dispatch.leased_item_count) == i32::try_from(members.len()).ok()
                && control.dispatch.is_none_or(|id| id == dispatch.id)
        })
        .ok_or_else(unavailable)?;
    let queue = WorkQueueRepository::find_by_id_for_share(conn, control.queue)
        .await?
        .filter(|queue| {
            !queue.is_adhoc
                && queue.retired_at.is_none()
                && queue.pack == Some(record.authority.owner.pack_id)
                && queue.r#ref == *queue_ref
        })
        .ok_or(AuthorityUnavailable)?;
    let leases = lock_items(conn, execution.id).await?;
    if load_handoff(conn, execution.id)
        .await?
        .is_some_and(|(incoming, token)| !incoming.matches_leases(&leases, token))
    {
        return Err(unavailable());
    }
    let first = leases.first().ok_or_else(unavailable)?;
    let token = first.lease_token.ok_or_else(unavailable)?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await?;
    let expires_at = first
        .lease_expires_at
        .filter(|expires| *expires > now)
        .ok_or_else(unavailable)?;
    let mut members = members.into_iter();
    let first = members.next().ok_or(AuthorityUnavailable)?;
    let source = QueueRecoverySource {
        queue: queue.id,
        dispatch: dispatch.id,
        item: first.item,
        attempt: first.attempt,
        retry_limit: control.retry_limit,
        expires_at,
        lease_digest: crate::value_schema::digest(&token).map_err(|_| unavailable())?,
        recorded_dispatch: control.dispatch,
        additional_items: members.collect(),
    };
    if !source.matches_leases(&leases, token) {
        return Err(unavailable());
    }
    Ok(source)
}

/// Hold the successor's queue lease through workflow initialization or first
/// child admission. Once admitted, the child follows ordinary queue dispatch.
pub(super) async fn start_allowed(conn: &mut PgConnection, execution: Id) -> Result<bool> {
    let Some((source, token)) = load_handoff(conn, execution).await? else {
        return Ok(true);
    };
    let Some(queue) = WorkQueueRepository::find_by_id_for_share(conn, source.queue).await? else {
        return Ok(false);
    };
    let (items, dispatch) = lock_successor(conn, execution, &source).await?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await?;
    Ok(queue.retired_at.is_none()
        && dispatch.is_some()
        && source.matches_leases(&items, token)
        && source.expires_at > now)
}

async fn load_handoff(
    conn: &mut PgConnection,
    execution: Id,
) -> Result<Option<(QueueRecoverySource, Uuid)>> {
    let handoff: Option<(sqlx::types::Json<QueueRecoverySource>, Uuid)> = sqlx::query_as(
        "SELECT queue_source,queue_lease FROM workflow_recovery
         WHERE execution=$1 AND recovery_retained AND queue_source IS NOT NULL",
    )
    .bind(execution)
    .fetch_optional(conn)
    .await?;
    Ok(handoff.map(|(source, token)| (source.0, token)))
}

async fn lock_successor(
    conn: &mut PgConnection,
    execution: Id,
    source: &QueueRecoverySource,
) -> Result<(Vec<Lease>, Option<WorkQueueDispatch>)> {
    let items = lock_items(conn, execution).await?;
    let dispatch = WorkQueueDispatchRepository::find_by_execution_for_update(conn, execution)
        .await?
        .filter(|dispatch| {
            active(dispatch)
                && dispatch.queue == source.queue
                && Some(dispatch.leased_item_count)
                    == i32::try_from(1 + source.additional_items.len()).ok()
        });
    Ok((items, dispatch))
}

/// Release only the lease still owned by a recovery that could not start.
/// The caller has locked the queue and verified that no child was admitted.
pub(super) async fn release_failed_start(conn: &mut PgConnection, execution: Id) -> Result<()> {
    let Some((source, token)) = load_handoff(conn, execution).await? else {
        return Ok(());
    };
    let (items, dispatch) = lock_successor(conn, execution, &source).await?;
    let Some(dispatch) = dispatch else {
        return Ok(());
    };
    for member in source.members().filter(|&member| {
        items
            .binary_search_by_key(&member.item, |lease| lease.id)
            .ok()
            .is_some_and(|index| source.matches_lease(member, &items[index], token))
    }) {
        let status = if i64::from(member.attempt) <= i64::from(source.retry_limit) {
            WorkQueueItemStatus::Retry
        } else {
            WorkQueueItemStatus::Failed
        };
        WorkQueueItemRepository::update(
            &mut *conn,
            member.item,
            UpdateWorkQueueItemInput {
                status: Some(status),
                leased_execution: Some(Patch::Clear),
                lease_token: Some(Patch::Clear),
                lease_expires_at: Some(Patch::Clear),
                last_error: Some(Patch::Set(serde_json::json!({
                    "code": "workflow_recovery_queue_lease_unavailable",
                    "execution_id": execution,
                    "dispatch_id": dispatch.id,
                }))),
                ack_summary: Some(Patch::Set(serde_json::json!({
                    "status": "retry", "effective_status": status,
                }))),
                ..Default::default()
            },
        )
        .await?;
    }
    WorkQueueDispatchRepository::update(
        conn,
        dispatch.id,
        UpdateWorkQueueDispatchInput {
            status: Some(WorkQueueDispatchStatus::Failed),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

impl QueueRecoverySource {
    fn members(&self) -> impl Iterator<Item = QueueRecoveryItem> + '_ {
        std::iter::once(QueueRecoveryItem {
            item: self.item,
            attempt: self.attempt,
        })
        .chain(self.additional_items.iter().copied())
    }

    fn matches_leases(&self, items: &[Lease], token: Uuid) -> bool {
        items.len() == 1 + self.additional_items.len()
            && self
                .members()
                .zip(items)
                .all(|(member, lease)| self.matches_lease(member, lease, token))
    }

    fn matches_lease(&self, member: QueueRecoveryItem, lease: &Lease, token: Uuid) -> bool {
        member.item == lease.id
            && member.attempt == lease.attempt_count
            && lease.queue == self.queue
            && lease.lease_token == Some(token)
            && lease.lease_expires_at == Some(self.expires_at)
    }

    pub(super) fn rebinding<'a>(
        &self,
        handoff: &QueueHandoff,
        key: &'a str,
    ) -> Option<QueueDispatchRebinding<'a>> {
        self.recorded_dispatch.map(|source| QueueDispatchRebinding {
            source,
            target: handoff.dispatch,
            key,
        })
    }

    pub(super) async fn transfer(
        &self,
        conn: &mut PgConnection,
        source: Id,
        target: Id,
    ) -> Result<QueueHandoff> {
        let unavailable =
            || Error::ExecutionContention("Queue lease is no longer available for recovery".into());
        let items = lock_items(conn, source).await?;
        let old_token = items
            .first()
            .and_then(|item| item.lease_token)
            .ok_or_else(unavailable)?;
        if !self.matches_leases(&items, old_token)
            || crate::value_schema::digest(&old_token).map_err(|_| unavailable())?
                != self.lease_digest
        {
            return Err(unavailable());
        }
        let count = i32::try_from(items.len()).map_err(|_| unavailable())?;
        let dispatch = WorkQueueDispatchRepository::find_by_execution_for_update(conn, source)
            .await?
            .filter(|dispatch| {
                active(dispatch)
                    && dispatch.id == self.dispatch
                    && dispatch.queue == self.queue
                    && dispatch.leased_item_count == count
            })
            .ok_or_else(unavailable)?;
        let token = Uuid::new_v4();
        let ids = self.members().map(|member| member.item).collect::<Vec<_>>();
        let transferred = sqlx::query(
            "UPDATE work_queue_item SET leased_execution=$2, lease_token=$3, updated=clock_timestamp()
             WHERE id=ANY($1) AND status='leased' AND leased_execution=$4 AND lease_token=$5
               AND lease_expires_at>clock_timestamp()",
        ).bind(ids).bind(target).bind(token).bind(source).bind(old_token).execute(&mut *conn).await?;
        if transferred.rows_affected() != count as u64 {
            return Err(unavailable());
        }
        sqlx::query("UPDATE work_queue_dispatch SET status='released' WHERE id=$1")
            .bind(dispatch.id)
            .execute(&mut *conn)
            .await?;
        let replacement = WorkQueueDispatchRepository::create(
            conn,
            CreateWorkQueueDispatchInput {
                id: None,
                queue: self.queue,
                queue_ref: dispatch.queue_ref,
                execution: target,
                status: WorkQueueDispatchStatus::Leased,
                leased_item_count: count,
            },
        )
        .await?;
        Ok(QueueHandoff {
            token,
            dispatch: replacement.id,
        })
    }
}
