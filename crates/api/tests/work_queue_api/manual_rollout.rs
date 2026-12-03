//! Exercise managed dispatch with fixture-owned consumer observations.

use super::*;
use attune_common::{
    execution_authority::consumer_contract::{
        ConsumerRole, ContractSnapshot, ExpectedMember, ExpectedMembership,
        RecordedAuthorityConsumerContract, CONTRACT_VERSION,
    },
    models::WorkQueueItemStatus,
    mq::{Connection, MessageQueueConfig, Publisher, PublisherConfig},
    platform_catalog::{CATALOG_REVISION, COMPATIBILITY_EPOCH},
    repositories::{
        ad_hoc_queue_admission::AdHocQueueSource,
        recorded_consumer_observations::RecordedConsumerIdentity,
        work_queue::WorkQueueDispatchSearchFilters,
    },
    runtime_authority::HumanAttribution,
};
use attune_executor::queue_dispatcher::WorkQueueDispatcher;
use chrono::{TimeDelta, Utc};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

// This test supplies the observation SQL's output at its DB boundary. The
// real consumer still checks the identity, membership and freshness.
pub(super) async fn install_observations(
    ctx: &TestContext,
) -> Result<(RecordedConsumerIdentity, RecordedConsumerIdentity)> {
    let snapshot = ContractSnapshot {
        contract_version: CONTRACT_VERSION,
        catalog_epoch: COMPATIBILITY_EPOCH,
        catalog_revision: CATALOG_REVISION,
        release_digest: "a".repeat(64),
        rollout_generation: Uuid::new_v4(),
    };
    let members: Vec<_> = [
        ConsumerRole::Api,
        ConsumerRole::Executor,
        ConsumerRole::Notifier,
        ConsumerRole::Worker,
    ]
    .into_iter()
    .map(|role| ExpectedMember {
        role,
        instance: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        required_mask: role.allowed_gate_mask(),
    })
    .collect();
    let executor = &members[1];
    let worker = &members[3];
    let current = serde_json::from_value(json!({
        "snapshot": snapshot, "instance": executor.instance, "boot": executor.boot
    }))?;
    let stale = serde_json::from_value(json!({
        "snapshot": snapshot, "instance": executor.instance, "boot": Uuid::new_v4()
    }))?;
    let now = Utc::now();
    let observations: Vec<_> = members
        .iter()
        .map(|member| RecordedAuthorityConsumerContract {
            role: member.role,
            instance: member.instance,
            boot: member.boot,
            snapshot: snapshot.clone(),
            gate_mask: member.required_mask,
            observed: now,
            expires: now + TimeDelta::seconds(30),
        })
        .collect();
    let evidence = json!({
        "caller": executor,
        "worker_targets": [{"worker_id": 1, "instance": worker.instance, "boot": worker.boot}],
        "expected": ExpectedMembership { snapshot, members },
        "observations": observations,
        "now": now,
        "revision": 1
    });
    sqlx::raw_sql(
        "CREATE TABLE manual_step_test_observation (evidence JSONB NOT NULL);
         CREATE SEQUENCE manual_step_test_checks;
         CREATE FUNCTION current_recorded_consumer_evidence(claim UUID) RETURNS JSONB
         LANGUAGE plpgsql AS $$
         BEGIN
             IF claim IS NOT NULL THEN PERFORM nextval('manual_step_test_checks'); END IF;
             RETURN (SELECT evidence FROM manual_step_test_observation);
         END $$;",
    )
    .execute(&ctx.pool)
    .await?;
    sqlx::query("INSERT INTO manual_step_test_observation (evidence) VALUES ($1)")
        .bind(evidence)
        .execute(&ctx.pool)
        .await?;
    Ok((current, stale))
}

#[tokio::test]
#[ignore = "requires a run-owned RabbitMQ vhost via ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL"]
async fn managed_step_waits_for_a_current_executor_boot() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let admin = register_queue_admin(&ctx).await;
    let actor_id = attune_common::auth::jwt::validate_token(&admin, &ctx.state.jwt_config)?
        .sub
        .parse()?;
    let actor = IdentityRepository::find_by_id(&ctx.pool, actor_id)
        .await?
        .unwrap();
    let queue = create_queue_with_visibility(
        &ctx,
        "managed_step",
        "inbox",
        ActionReferenceVisibility::Public,
        vec![],
    )
    .await;
    let item = pre_admitted_queue::pre_admitted_item(
        &ctx,
        &queue,
        None,
        json!({}),
        AdHocQueueSource::Human(HumanAttribution {
            identity_id: actor_id,
            login: actor.login,
        }),
    )
    .await?;
    let queue_url = format!("/api/v1/queues/{}", queue.r#ref);
    assert_eq!(
        ctx.put(&queue_url, json!({"enabled": false}), Some(&admin))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.post(&format!("{queue_url}/step"), json!(null), Some(&admin))
            .await?
            .status(),
        StatusCode::CONFLICT
    );

    let connection =
        Connection::connect(&std::env::var("ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL")?).await?;
    connection
        .setup_common_infrastructure(&MessageQueueConfig::default())
        .await?;
    let publisher = Arc::new(
        Publisher::new(
            &connection,
            PublisherConfig {
                confirm_publish: true,
                timeout_secs: 5,
                exchange: "attune.executions".into(),
            },
        )
        .await?,
    );
    let (current, stale) = install_observations(&ctx).await?;
    // Current aggregate evidence alone is insufficient, including during a
    // rollout with an older executor that has no capability observation.
    let rejected = ctx
        .post(&format!("{queue_url}/step"), json!(null), Some(&admin))
        .await?;
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = rejected.json().await?;
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("No compatible executor"));
    assert!(
        WorkQueueRepository::manual_dispatch_item_limit(&ctx.pool, queue.id)
            .await?
            .is_none()
    );
    // Simulate a previously accepted request that has outlived its consumer.
    let mut tx = ctx.pool.begin().await?;
    WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id)
        .await?
        .unwrap();
    assert!(WorkQueueRepository::request_manual_dispatch(&mut tx, queue.id, item.id).await?);
    tx.commit().await?;
    let run = |identity| {
        let dispatcher = WorkQueueDispatcher::new(
            ctx.pool.clone(),
            publisher.clone(),
            ctx.state.config.security.encryption_key.clone(),
            Some(Arc::new(identity)),
        );
        tokio::spawn(async move { dispatcher.start().await })
    };
    let stale_dispatcher = run(stale);
    let checked = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if sqlx::query_scalar::<_, bool>("SELECT last_value >= 2 FROM manual_step_test_checks")
                .fetch_one(&ctx.pool)
                .await?
            {
                // Wait for the attempt to release the queue lock before
                // checking its effects. The sequence advances before the
                // identity check has finished.
                let mut tx = ctx.pool.begin().await?;
                WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id)
                    .await?
                    .unwrap();
                let pending =
                    WorkQueueRepository::manual_dispatch_item_limit(&mut *tx, queue.id).await?;
                let status = WorkQueueItemRepository::find_by_id(&mut *tx, item.id)
                    .await?
                    .unwrap()
                    .status;
                tx.commit().await?;
                return Ok::<_, attune_common::Error>((pending, status));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    stale_dispatcher.abort();
    assert!(stale_dispatcher.await.unwrap_err().is_cancelled());
    assert_eq!(checked??, (Some(item.id), WorkQueueItemStatus::Queued));
    let waiting: serde_json::Value = ctx.get(&queue_url, Some(&admin)).await?.json().await?;
    assert_eq!(
        waiting["data"]["manual_dispatch_waiting_for_rollout"],
        false
    );
    assert_eq!(
        waiting["data"]["manual_dispatch_waiting_for_executor"],
        true
    );

    let current_dispatcher = run(current);
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let rows = WorkQueueDispatchRepository::search(
                &ctx.pool,
                &WorkQueueDispatchSearchFilters {
                    queue: Some(queue.id),
                    limit: 10,
                    ..Default::default()
                },
            )
            .await?
            .rows;
            if rows
                .first()
                .is_some_and(|row| row.status == WorkQueueDispatchStatus::Dispatched)
            {
                return Ok::<_, attune_common::Error>(rows.len());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    current_dispatcher.abort();
    assert!(current_dispatcher.await.unwrap_err().is_cancelled());
    connection.close().await?;
    let pending = WorkQueueRepository::manual_dispatch_item_limit(&ctx.pool, queue.id).await?;
    ctx.cleanup().await?;
    assert_eq!(result??, 1);
    assert_eq!(pending, None);
    Ok(())
}
