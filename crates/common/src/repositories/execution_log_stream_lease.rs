use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ExecutionLogStreamAdmission {
    Acquired {
        lease_id: Uuid,
        expires_at: DateTime<Utc>,
    },
    GlobalLimit,
    IdentityLimit,
}

pub struct ExecutionLogStreamLeaseRepository;

impl ExecutionLogStreamLeaseRepository {
    pub async fn acquire(
        pool: &PgPool,
        identity_id: i64,
        global_limit: usize,
        per_identity_limit: usize,
        lease_seconds: u64,
    ) -> Result<ExecutionLogStreamAdmission> {
        let global_limit = i64::try_from(global_limit)
            .map_err(|_| Error::validation("execution log stream global limit is too large"))?;
        let per_identity_limit = i64::try_from(per_identity_limit).map_err(|_| {
            Error::validation("execution log stream per-identity limit is too large")
        })?;
        let lease_seconds = i32::try_from(lease_seconds)
            .map_err(|_| Error::validation("execution log stream lease duration is too large"))?;
        let lease_id = Uuid::new_v4();
        loop {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "DELETE FROM execution_log_stream_lease WHERE expires_at <= clock_timestamp()",
            )
            .execute(&mut *tx)
            .await?;

            // Every first hole is zero or immediately follows an occupied slot.
            // Only a lowered limit can leave occupied slots beyond the new range.
            // In that case count all occupants before admitting into a hole.
            let (global_slot, identity_slot): (Option<i64>, Option<i64>) = sqlx::query_as(
                "WITH global_candidates AS (
                     SELECT 0::bigint AS slot UNION ALL
                     SELECT global_slot + 1 FROM execution_log_stream_lease WHERE global_slot < $1
                 ), identity_candidates AS (
                     SELECT 0::bigint AS slot UNION ALL
                     SELECT identity_slot + 1 FROM execution_log_stream_lease
                     WHERE identity_id = $2 AND identity_slot < $3
                 )
                 SELECT
                     (SELECT min(slot) FROM global_candidates
                      WHERE slot < $1
                        AND NOT EXISTS (SELECT 1 FROM execution_log_stream_lease WHERE global_slot = slot)
                        AND CASE WHEN EXISTS (SELECT 1 FROM execution_log_stream_lease WHERE global_slot >= $1)
                                 THEN (SELECT count(*) FROM execution_log_stream_lease) < $1
                                 ELSE TRUE END),
                     (SELECT min(slot) FROM identity_candidates
                      WHERE slot < $3
                        AND NOT EXISTS (SELECT 1 FROM execution_log_stream_lease WHERE identity_id = $2 AND identity_slot = slot)
                        AND CASE WHEN EXISTS (SELECT 1 FROM execution_log_stream_lease WHERE identity_id = $2 AND identity_slot >= $3)
                                 THEN (SELECT count(*) FROM execution_log_stream_lease WHERE identity_id = $2) < $3
                                 ELSE TRUE END)",
            )
            .bind(global_limit)
            .bind(identity_id)
            .bind(per_identity_limit)
            .fetch_one(&mut *tx)
            .await?;

            let (Some(global_slot), Some(identity_slot)) = (global_slot, identity_slot) else {
                tx.commit().await?;
                return Ok(if global_slot.is_none() {
                    ExecutionLogStreamAdmission::GlobalLimit
                } else {
                    ExecutionLogStreamAdmission::IdentityLimit
                });
            };

            let expires_at = sqlx::query_scalar(
                "INSERT INTO execution_log_stream_lease
                     (id, identity_id, global_slot, identity_slot, expires_at)
                 VALUES ($1, $2, $3, $4, clock_timestamp() + make_interval(secs => $5))
                 ON CONFLICT DO NOTHING
                 RETURNING expires_at",
            )
            .bind(lease_id)
            .bind(identity_id)
            .bind(global_slot)
            .bind(identity_slot)
            .bind(lease_seconds)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;

            if let Some(expires_at) = expires_at {
                return Ok(ExecutionLogStreamAdmission::Acquired {
                    lease_id,
                    expires_at,
                });
            }
            // A concurrent transaction claimed one of the two slots. Recompute
            // both from a fresh snapshot without holding either slot.
        }
    }

    pub async fn renew(pool: &PgPool, lease_id: Uuid, lease_seconds: u64) -> Result<bool> {
        let lease_seconds = i32::try_from(lease_seconds)
            .map_err(|_| Error::validation("execution log stream lease duration is too large"))?;
        let result = sqlx::query(
            "UPDATE execution_log_stream_lease \
             SET expires_at = clock_timestamp() + make_interval(secs => $2), renewed = clock_timestamp() \
             WHERE id = $1 AND expires_at > clock_timestamp()",
        )
        .bind(lease_id)
        .bind(lease_seconds)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn release(pool: &PgPool, lease_id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM execution_log_stream_lease WHERE id = $1")
            .bind(lease_id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn active_count(pool: &PgPool) -> Result<i64> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM execution_log_stream_lease WHERE expires_at > clock_timestamp()",
        )
        .fetch_one(pool)
        .await
        .map_err(Into::into)
    }
}
