//! Current Access authority at dequeue, after actual socket readiness.
use super::*;
use crate::authorization_connection::AuthorizationConnection;
use sqlx::Connection;

const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
pub(super) async fn allowed(
    pool: &PgPool,
    auth: &WebSocketAuthContext,
    message: &ClientMessage,
) -> bool {
    authorize_frame(pool, auth, message).await.is_ok()
}

pub(super) async fn authorize_frame(
    pool: &PgPool,
    auth: &WebSocketAuthContext,
    message: &ClientMessage,
) -> anyhow::Result<Option<ExecutionNotificationRow>> {
    let notification = match message {
        ClientMessage::Notification(notification) => Some(notification),
        _ => None,
    };
    let timing = HotPath::new(notification, auth);
    let start = hot_path::start();
    let result = tokio::time::timeout(AUTHORIZATION_TIMEOUT, async {
        let mut owner = timing
            .measure("access_acquire", AuthorizationConnection::acquire(pool))
            .await?;
        // PostgreSQL may keep running a blocked command after client disconnect.
        // Bound server-side work as well as the lifetime of this future.
        let mut tx = timing
            .measure(
                "access_begin",
                owner
                    .connection()
                    .begin_with("BEGIN; SET LOCAL statement_timeout = '5s'"),
            )
            .await?;
        let execution = match authorize(&mut tx, auth, notification, &timing).await {
            Ok(execution) => {
                tx.commit().await?;
                execution
            }
            Err(error) => {
                tx.rollback().await?;
                owner.release_clean();
                return Err(error);
            }
        };
        owner.release_clean();
        // No application await follows this check before start_send.
        if is_token_expired(auth.token_exp, chrono::Utc::now().timestamp()) {
            return Err(anyhow::anyhow!("Access token expired"));
        }
        Ok(execution)
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    if result.is_err() {
        timing.record("access_denied", start);
    }
    result
}

async fn authorize(
    tx: &mut PgConnection,
    auth: &WebSocketAuthContext,
    notification: Option<&Notification>,
    timing: &HotPath<'_>,
) -> anyhow::Result<Option<ExecutionNotificationRow>> {
    // Control frames only inspect IAM. They never resolve a graph-dependent
    // target or proceed to another lock class after the permission reads.
    if notification.is_some() {
        timing
            .measure(
                "access_schema_lock",
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    &mut *tx,
                ),
            )
            .await?;
    }
    let iam_start = hot_path::start();
    let queue_target = notification.and_then(|notification| {
        queue_visibility_target(&notification.entity_type, notification.entity_id)
    });
    let (identity, queue_roles) = if queue_target.is_some() {
        // A directly assigned pack_owner grant can depend on a declared
        // role even when that role has no permission-set assignment.
        let (identity, roles) = timing
            .measure(
                "access_queue_membership_locks",
                IamOwnershipRepository::lock_pack_owner_memberships_and_identity(
                    &mut *tx,
                    auth.identity_id,
                ),
            )
            .await?;
        (identity, Some(roles))
    } else {
        let identity = timing
            .measure(
                "access_identity_lock",
                IdentityRepository::find_by_id_for_share(&mut *tx, auth.identity_id),
            )
            .await?
            .filter(|identity| !identity.frozen)
            .ok_or_else(|| anyhow::anyhow!("Access identity unavailable"))?;
        (identity, None)
    };
    let mut sets = timing
        .measure(
            "access_direct_grant_locks",
            PermissionSetRepository::find_by_identity_for_share(&mut *tx, auth.identity_id),
        )
        .await?;
    sets.extend(
        timing
            .measure(
                "access_role_grant_locks",
                PermissionSetRepository::find_by_identity_roles_for_share(
                    &mut *tx,
                    auth.identity_id,
                ),
            )
            .await?,
    );
    let mut seen = std::collections::HashSet::new();
    sets.retain(|set| seen.insert(set.id));
    let mut current = auth.clone();
    current.grants = attune_common::delegation::grants_from_sets(sets)?;
    current.identity_attributes = match identity.attributes {
        serde_json::Value::Object(attributes) => attributes.into_iter().collect(),
        _ => HashMap::new(),
    };
    timing.record("access_iam", iam_start);
    if let Some(notification) = notification {
        // These are metadata target locks, not native result disclosure.
        // Keep current identity/assignment/set locks through the target wait.
        use attune_common::repositories::runtime_target::{RuntimeTarget, RuntimeTargetRepository};
        let target = match notification.entity_type.as_str() {
            "execution" => Some(RuntimeTarget::Execution(notification.entity_id)),
            "artifact" => Some(RuntimeTarget::Artifact(notification.entity_id)),
            "inquiry" => Some(RuntimeTarget::Inquiry(notification.entity_id)),
            _ => None,
        };
        if let Some(target) = target {
            timing
                .measure(
                    "access_target_lock",
                    RuntimeTargetRepository::resolve_after_graph_selection(
                        &mut *tx,
                        target,
                        auth.identity_id,
                    ),
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("Notification target unavailable"))?;
        }
        if notification.entity_type == "execution" {
            let execution = timing
                .measure(
                    "access_visibility",
                    readable_execution_notification(&current, tx, notification),
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("Current notification grant unavailable"))?;
            return Ok(Some(execution));
        }
        let queue = if let Some(target) = queue_target {
            Some(
                timing
                    .measure(
                        "access_target_lock",
                        WorkQueueRepository::lock_visibility_target(&mut *tx, target),
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Notification queue unavailable"))?,
            )
        } else {
            None
        };
        let locked_queue = queue
            .as_ref()
            .zip(queue_roles.as_deref())
            .map(|(queue, roles)| LockedQueueVisibility { queue, roles });
        if !timing
            .measure(
                "access_visibility",
                notification_readable_on(notification, &current, &mut *tx, locked_queue),
            )
            .await?
        {
            return Err(anyhow::anyhow!("Current notification grant unavailable"));
        }
    }
    Ok(None)
}
