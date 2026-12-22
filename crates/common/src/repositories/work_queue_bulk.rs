//! Durable, status-only outcomes for execution-scoped bulk API delivery.
use sqlx::PgConnection;

use crate::{
    models::{
        Id, WorkQueueAck, WorkQueueAckItem, WorkQueueAckItemStatus, WorkQueueItem,
        WORK_QUEUE_ITEM_SELECT_COLUMNS,
    },
    Error, Result,
};

pub struct WorkQueueBulkRepository;

impl WorkQueueBulkRepository {
    pub async fn enable_api_delivery(
        connection: &mut PgConnection,
        dispatch: Id,
        retry_limit: u32,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO work_queue_bulk_api_dispatch (dispatch, retry_limit) VALUES ($1, $2)",
        )
        .bind(dispatch)
        .bind(i64::from(retry_limit))
        .execute(connection)
        .await?;
        Ok(())
    }

    pub async fn uses_api_delivery(connection: &mut PgConnection, dispatch: Id) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM work_queue_bulk_api_dispatch WHERE dispatch=$1)",
        )
        .bind(dispatch)
        .fetch_one(connection)
        .await?)
    }

    /// The outer option distinguishes inline delivery from a bulk dispatch
    /// recorded before the retry budget was stored.
    pub async fn api_retry_limit(
        connection: &mut PgConnection,
        dispatch: Id,
    ) -> Result<Option<Option<u32>>> {
        let stored: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT retry_limit FROM work_queue_bulk_api_dispatch WHERE dispatch=$1",
        )
        .bind(dispatch)
        .fetch_optional(connection)
        .await?;
        stored
            .map(|limit| {
                limit
                    .map(|value| {
                        u32::try_from(value)
                            .map_err(|_| Error::invalid_state("Invalid bulk retry limit"))
                    })
                    .transpose()
            })
            .transpose()
    }

    /// The caller retains the queue lock and revalidates the active dispatch
    /// and execution credential before delivering any item data.
    pub async fn pending_items(
        connection: &mut PgConnection,
        queue: Id,
        execution: Id,
        dispatch: Id,
        after: Id,
        limit: u32,
    ) -> Result<Vec<WorkQueueItem>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORK_QUEUE_ITEM_SELECT_COLUMNS} FROM work_queue_item item
             WHERE queue=$1 AND leased_execution=$2 AND status='leased'
               AND lease_token IS NOT NULL AND lease_expires_at > clock_timestamp()
               AND id > $4 AND NOT EXISTS (
                   SELECT 1 FROM work_queue_bulk_api_outcome outcome
                   WHERE outcome.dispatch=$3 AND outcome.item=item.id
               )
             ORDER BY id LIMIT $5 FOR SHARE OF item"
        ))
        .bind(queue)
        .bind(execution)
        .bind(dispatch)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(connection)
        .await?)
    }

    /// Hold the exact live lease while authorizing and accepting the outcome.
    pub async fn lock_item(
        connection: &mut PgConnection,
        queue: Id,
        execution: Id,
        item: Id,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, Id>(
            "SELECT id FROM work_queue_item
             WHERE id=$1 AND queue=$2 AND leased_execution=$3 AND status='leased'
               AND lease_token IS NOT NULL AND lease_expires_at > clock_timestamp()
             FOR SHARE",
        )
        .bind(item)
        .bind(queue)
        .bind(execution)
        .fetch_optional(connection)
        .await?
        .is_some())
    }

    /// Outcomes are immutable. An exact retry can safely succeed again.
    pub async fn submit_outcome(
        connection: &mut PgConnection,
        dispatch: Id,
        item: Id,
        status: WorkQueueAckItemStatus,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO work_queue_bulk_api_outcome (dispatch,item,status)
             VALUES ($1,$2,$3) ON CONFLICT (dispatch,item) DO NOTHING",
        )
        .bind(dispatch)
        .bind(item)
        .bind(status)
        .execute(&mut *connection)
        .await?;
        let retained: WorkQueueAckItemStatus = sqlx::query_scalar(
            "SELECT status FROM work_queue_bulk_api_outcome WHERE dispatch=$1 AND item=$2",
        )
        .bind(dispatch)
        .bind(item)
        .fetch_one(connection)
        .await?;
        if retained != status {
            return Err(Error::invalid_state(
                "A different outcome is already recorded for this item",
            ));
        }
        Ok(())
    }

    /// Called while the terminal execution's dispatch and item leases are
    /// locked. Unreported items follow the same retry policy as explicit retries.
    pub async fn completion_ack(
        connection: &mut PgConnection,
        dispatch: Id,
        expected_items: &[Id],
        version: i32,
    ) -> Result<WorkQueueAck> {
        let outcomes: std::collections::BTreeMap<_, _> = sqlx::query_as::<
            _,
            (Id, WorkQueueAckItemStatus),
        >(
            "SELECT item,status FROM work_queue_bulk_api_outcome WHERE dispatch=$1 ORDER BY item",
        )
        .bind(dispatch)
        .fetch_all(connection)
        .await?
        .into_iter()
        .collect();
        Ok(WorkQueueAck {
            version,
            items: expected_items
                .iter()
                .map(|&id| WorkQueueAckItem {
                    id,
                    status: outcomes
                        .get(&id)
                        .copied()
                        .unwrap_or(WorkQueueAckItemStatus::Retry),
                    summary: None,
                    error: None,
                })
                .collect(),
        })
    }
}
