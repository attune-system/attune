//! Integration tests for work queue repositories.

use attune_common::{
    models::{
        ActionReferenceVisibility, WorkQueueBatchMode, WorkQueueDispatchStatus,
        WorkQueueItemStatus, WorkQueueUpdateStrategy,
    },
    repositories::{
        work_queue::{
            CreateWorkQueueDispatchInput, CreateWorkQueueInput, CreateWorkQueueItemInput,
            LeaseWorkQueueItemsInput, ReleaseWorkQueueLeaseInput, UpdateWorkQueueDispatchInput,
            UpdateWorkQueueInput, WorkQueueDispatchRepository, WorkQueueDispatchSearchFilters,
            WorkQueueItemRepository, WorkQueueItemSearchFilters, WorkQueueRepository,
        },
        Create, Delete, FindByRef, Update,
    },
};
use chrono::{Duration, Utc};
use serde_json::json;
use uuid::Uuid;

mod helpers;
use helpers::{create_test_pool, ActionFixture, PackFixture};

async fn create_queue_fixture() -> (
    attune_common::test_database::TestDatabase,
    attune_common::models::work_queue::WorkQueue,
) {
    let pool = create_test_pool().await.expect("test pool");
    let queue = create_queue(&pool).await;
    (pool, queue)
}

async fn create_queue(pool: &sqlx::PgPool) -> attune_common::models::work_queue::WorkQueue {
    let pack = PackFixture::new_unique("queue_repo")
        .create(pool)
        .await
        .expect("pack");
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "dispatch")
        .create(pool)
        .await
        .expect("action");

    WorkQueueRepository::create(
        pool,
        CreateWorkQueueInput {
            r#ref: format!("{}.inbox", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            is_adhoc: false,
            label: "Inbox".to_string(),
            description: Some("Repository test queue".to_string()),
            enabled: true,
            accepting_new_items: true,
            dispatch_action: Some(action.id),
            dispatch_action_ref: action.r#ref.clone(),
            default_priority: 3,
            allow_pending_update: true,
            update_strategy: WorkQueueUpdateStrategy::MergePatch,
            batch_mode: WorkQueueBatchMode::Batch,
            item_schema: json!({
                "order_id": { "type": "integer", "required": true }
            }),
            action_params: json!({
                "items": "{{ items }}",
                "queue": "{{ queue }}"
            }),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({
                "dispatch": {
                    "batch_size": { "source": "literal", "value": 2 }
                },
                "ack_contract": { "version": 2 }
            }),
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: Vec::new(),
        },
    )
    .await
    .expect("queue")
}

#[tokio::test]
async fn batch_requester_separation_is_opt_in_and_does_not_depend_on_human_activity() {
    for separate in [false, true] {
        for unattributed_anchor in [false, true] {
            let (db, queue) = create_queue_fixture().await;
            let alice = helpers::IdentityFixture::new_unique("alice")
                .create(&db)
                .await
                .unwrap();
            let bob = helpers::IdentityFixture::new_unique("bob")
                .create(&db)
                .await
                .unwrap();
            let anchor = if unattributed_anchor {
                None
            } else {
                Some(alice.id)
            };
            let other = if unattributed_anchor {
                Some(alice.id)
            } else {
                None
            };
            for (index, requester) in [anchor, Some(bob.id), anchor, other, other, Some(bob.id)]
                .into_iter()
                .enumerate()
            {
                WorkQueueItemRepository::create(
                    &db,
                    CreateWorkQueueItemInput {
                        queue: queue.id,
                        queue_ref: queue.r#ref.clone(),
                        item_key: Some(index.to_string()),
                        priority: 10,
                        status: WorkQueueItemStatus::Queued,
                        payload: json!({"order_id":index}),
                        metadata: json!({}),
                        trace_tag: None,
                        enqueue_source: "api".into(),
                        requested_by_identity: requester,
                        requested_by_execution: None,
                        requested_by_enforcement: None,
                        leased_execution: None,
                        lease_token: None,
                        lease_expires_at: None,
                        attempt_count: 0,
                        last_error: None,
                        ack_summary: None,
                    },
                )
                .await
                .unwrap();
            }
            attune_common::repositories::identity::IdentityRepository::update(
                &db,
                alice.id,
                attune_common::repositories::identity::UpdateIdentityInput {
                    frozen: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let lease_token = Uuid::new_v4();
            let items = WorkQueueItemRepository::lease_next_batch(
                &db,
                LeaseWorkQueueItemsInput {
                    separate_requesters: separate,
                    queue: queue.id,
                    ready_statuses: vec![WorkQueueItemStatus::Queued],
                    limit: 6,
                    batch_coalescing: None,
                    leased_execution: None,
                    lease_token,
                    lease_expires_at: Utc::now() + Duration::minutes(5),
                },
            )
            .await
            .unwrap();
            assert!(sqlx::query(
                "UPDATE work_queue_item SET historical_requester_identity = $1 WHERE id = $2"
            )
            .bind(bob.id)
            .bind(items[0].id)
            .execute(&*db)
            .await
            .is_err());
            assert_eq!(items.len(), if separate { 2 } else { 6 });
            assert_eq!(items[0].requested_by_identity, anchor);
            if separate {
                assert!(items
                    .iter()
                    .all(|item| item.requested_by_identity == anchor));
            } else {
                assert!(items
                    .iter()
                    .any(|item| item.requested_by_identity == Some(bob.id)));
            }
            WorkQueueItemRepository::release_lease(
                &db,
                ReleaseWorkQueueLeaseInput {
                    lease_token,
                    new_status: WorkQueueItemStatus::Queued,
                    leased_execution: None,
                    last_error: None,
                    ack_summary: None,
                },
            )
            .await
            .unwrap();
            attune_common::repositories::identity::IdentityRepository::delete(&db, alice.id)
                .await
                .unwrap();
            attune_common::repositories::identity::IdentityRepository::delete(&db, bob.id)
                .await
                .unwrap();
            let retained = WorkQueueItemRepository::lease_next_batch(
                &db,
                LeaseWorkQueueItemsInput {
                    separate_requesters: separate,
                    queue: queue.id,
                    ready_statuses: vec![WorkQueueItemStatus::Queued],
                    limit: 6,
                    batch_coalescing: None,
                    leased_execution: None,
                    lease_token: Uuid::new_v4(),
                    lease_expires_at: Utc::now() + Duration::minutes(5),
                },
            )
            .await
            .unwrap();
            assert_eq!(retained.len(), if separate { 2 } else { 6 });
            assert!(retained
                .iter()
                .all(|item| item.requested_by_identity.is_none()));
            if separate {
                assert_eq!(
                    retained
                        .iter()
                        .map(|item| item.item_key.as_deref())
                        .collect::<Vec<_>>(),
                    vec![Some("0"), Some("2")]
                );
            }
            db.cleanup().await.unwrap();
        }
    }
}

#[tokio::test]
async fn queue_item_admission_binding_survives_schema_changes_and_rejects_replacement() {
    use attune_common::{
        repositories::{
            component_lifecycle::PackProjectionIds,
            executable_snapshot::ExecutableSnapshotRepository,
            pack_release::{CreatePackReleaseInput, PackReleaseRepository},
            schema_contract::SchemaContractRepository,
        },
        value_schema::{SchemaContext, SourceIdentity, ValueSchemaBinding},
    };
    let (db, queue) = create_queue_fixture().await;
    let mut transaction = db.begin().await.unwrap();
    let release = PackReleaseRepository::create_or_get(
        &mut transaction,
        CreatePackReleaseInput {
            pack: queue.pack.unwrap(),
            pack_ref: queue.pack_ref.clone().unwrap(),
            version: "1.0.0".into(),
            digest: "a".repeat(64),
            object_key: "owned/queue-binding".into(),
            provider_version: "1".into(),
            content_path: "owned/queue-binding".into(),
            archive_size: 1,
            manifest: json!({"dependencies": {}}),
        },
    )
    .await
    .unwrap();
    PackReleaseRepository::activate_projected(
        &mut transaction,
        queue.pack.unwrap(),
        release.id,
        &PackProjectionIds {
            actions: vec![queue.dispatch_action.unwrap()],
            work_queues: vec![queue.id],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let source = WorkQueueRepository::item_schema_source(&mut transaction, queue.id)
        .await
        .unwrap();
    assert!(matches!(source, SourceIdentity::Released { .. }));
    let contract = SchemaContractRepository::materialize(
        &mut transaction,
        source,
        SchemaContext::FlatDocument,
        &queue.item_schema,
    )
    .await
    .unwrap();
    let binding = ValueSchemaBinding {
        authored_schema: queue.item_schema.clone(),
        contract,
    };
    let snapshot = ExecutableSnapshotRepository::resolve_for_action(
        &mut *transaction,
        queue.dispatch_action.unwrap(),
    )
    .await
    .unwrap();
    let item = WorkQueueItemRepository::create_bound_pinned(
        &mut *transaction,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: None,
            priority: 0,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"order_id": 1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "test".into(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
        &snapshot,
        &binding,
    )
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    let schema_change = UpdateWorkQueueInput {
        item_schema: Some(json!({"order_id": {"type": "string"}})),
        ..Default::default()
    };
    assert!(
        WorkQueueRepository::update(&db, queue.id, schema_change.clone())
            .await
            .is_err(),
        "a queued accepted item must block a schema change"
    );
    let cancelled = WorkQueueItemRepository::update_if_statuses(
        &db,
        item.id,
        &[WorkQueueItemStatus::Queued],
        attune_common::repositories::work_queue::UpdateWorkQueueItemInput {
            status: Some(WorkQueueItemStatus::Cancelled),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        cancelled.unwrap().status,
        WorkQueueItemStatus::Cancelled,
        "drain only this fixture's accepted item"
    );
    WorkQueueRepository::update(&db, queue.id, schema_change)
        .await
        .unwrap();
    let item = WorkQueueItemRepository::find_by_queue_and_id(&db, queue.id, item.id)
        .await
        .unwrap()
        .unwrap();
    let stored = item.payload_binding().unwrap();
    assert_eq!(
        stored.contract.binding_digest,
        binding.contract.binding_digest
    );
    attune_common::value_schema::CompiledContract::new(&stored.contract)
        .unwrap()
        .validate(&item.payload)
        .unwrap();
    assert!(
        sqlx::query("UPDATE work_queue_item SET schema_binding = '{}' WHERE id = $1")
            .bind(item.id)
            .execute(&db)
            .await
            .is_err()
    );
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn work_queue_repository_crud_and_search_round_trip() {
    let (pool, queue) = create_queue_fixture().await;

    let found = WorkQueueRepository::find_by_ref(&pool, &queue.r#ref)
        .await
        .expect("find queue")
        .expect("queue should exist");
    assert_eq!(found.id, queue.id);
    assert_eq!(found.dispatch_action_ref, queue.dispatch_action_ref);
    assert!(found.accepting_new_items);
    assert_eq!(found.item_schema["order_id"]["type"], "integer");
    assert_eq!(found.action_params["items"], "{{ items }}");

    let search = WorkQueueRepository::search(
        &pool,
        &attune_common::repositories::work_queue::WorkQueueSearchFilters {
            pack_ref: queue.pack_ref.clone(),
            enabled: Some(true),
            limit: 10,
            offset: 0,
            ..Default::default()
        },
    )
    .await
    .expect("search queues");
    assert_eq!(search.total, 1);
    assert_eq!(search.rows[0].r#ref, queue.r#ref);

    let updated = WorkQueueRepository::update(
        &pool,
        queue.id,
        UpdateWorkQueueInput {
            label: Some("Inbox Updated".to_string()),
            enabled: Some(false),
            accepting_new_items: Some(false),
            default_priority: Some(7),
            item_schema: Some(json!({
                "order_id": { "type": "string" }
            })),
            action_params: Some(json!({
                "batch": "{{ items }}"
            })),
            ..Default::default()
        },
    )
    .await
    .expect("update queue");
    assert_eq!(updated.label, "Inbox Updated");
    assert!(!updated.enabled);
    assert!(!updated.accepting_new_items);
    assert_eq!(updated.default_priority, 7);
    assert_eq!(updated.item_schema["order_id"]["type"], "string");
    assert_eq!(updated.action_params["batch"], "{{ items }}");

    let deleted = WorkQueueRepository::delete(&pool, queue.id)
        .await
        .expect("delete queue");
    assert!(deleted);
    assert!(WorkQueueRepository::find_by_ref(&pool, &queue.r#ref)
        .await
        .expect("find deleted queue")
        .is_none());
}

#[tokio::test]
async fn work_queue_item_repository_leases_releases_and_reclaims_items() {
    let (pool, queue) = create_queue_fixture().await;

    let high = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("high".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"id": "high"}),
            metadata: json!({"source": "api"}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("high item");
    let retry = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("retry".to_string()),
            priority: 25,
            status: WorkQueueItemStatus::Retry,
            payload: json!({"id": "retry"}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 1,
            last_error: Some(json!({"message": "try again"})),
            ack_summary: None,
        },
    )
    .await
    .expect("retry item");
    let low = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("low".to_string()),
            priority: 1,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"id": "low"}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("low item");

    let lease_token = Uuid::new_v4();
    let lease_expires_at = Utc::now() + Duration::minutes(5);
    let mut held = pool.begin().await.expect("lock first dispatch item");
    let original = WorkQueueItemRepository::lock_next_dispatch_item(&mut held, queue.id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.id, high.id);
    let mut alternate = pool.begin().await.expect("lock another dispatch item");
    let anchor = WorkQueueItemRepository::lock_next_dispatch_item(&mut alternate, queue.id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(anchor.id, retry.id);
    let selected = WorkQueueItemRepository::lease_batch_from_dispatch_item(
        &mut alternate,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry],
            limit: 1,
            batch_coalescing: None,
            leased_execution: None,
            lease_token,
            lease_expires_at,
        },
        anchor.id,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        selected.iter().map(|item| item.id).collect::<Vec<_>>(),
        [retry.id]
    );
    alternate.rollback().await.unwrap();
    held.rollback().await.unwrap();

    let leased = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry],
            limit: 2,
            batch_coalescing: None,
            leased_execution: None,
            lease_token,
            lease_expires_at,
        },
    )
    .await
    .expect("lease items");

    assert_eq!(leased.len(), 2);
    assert_eq!(leased[0].id, high.id);
    assert_eq!(leased[1].id, retry.id);
    assert!(leased
        .iter()
        .all(|item| item.status == WorkQueueItemStatus::Leased));
    assert_eq!(leased[0].attempt_count, 1);
    assert_eq!(leased[1].attempt_count, 2);

    let attached = WorkQueueItemRepository::attach_execution_to_lease(&pool, lease_token, 4242)
        .await
        .expect("attach execution");
    assert_eq!(attached, 2);

    let released = WorkQueueItemRepository::release_lease(
        &pool,
        ReleaseWorkQueueLeaseInput {
            lease_token,
            new_status: WorkQueueItemStatus::Completed,
            leased_execution: None,
            last_error: None,
            ack_summary: Some(json!({"status": "completed"})),
        },
    )
    .await
    .expect("release lease");
    assert_eq!(released.len(), 2);
    assert!(released
        .iter()
        .all(|item| item.status == WorkQueueItemStatus::Completed));
    assert!(released.iter().all(|item| item.lease_token.is_none()));
    assert!(released.iter().all(|item| item.lease_expires_at.is_none()));
    assert_eq!(
        released[0]
            .ack_summary
            .as_ref()
            .and_then(|summary| summary.get("status"))
            .and_then(|value| value.as_str()),
        Some("completed")
    );

    let expired_token = Uuid::new_v4();
    let _expired = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 1,
            batch_coalescing: None,
            leased_execution: Some(5150),
            lease_token: expired_token,
            lease_expires_at: Utc::now() - Duration::minutes(1),
        },
    )
    .await
    .expect("lease low item");

    let reclaimed = WorkQueueItemRepository::reclaim_expired_leases(
        &pool,
        Utc::now(),
        Some(queue.id),
        WorkQueueItemStatus::Retry,
    )
    .await
    .expect("reclaim expired lease");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].id, low.id);
    assert_eq!(reclaimed[0].status, WorkQueueItemStatus::Retry);
    assert!(reclaimed[0].lease_token.is_none());

    let retry_rows = WorkQueueItemRepository::search(
        &pool,
        &WorkQueueItemSearchFilters {
            queue: Some(queue.id),
            statuses: Some(vec![WorkQueueItemStatus::Retry]),
            limit: 10,
            offset: 0,
            ..Default::default()
        },
    )
    .await
    .expect("search retry rows");
    assert_eq!(retry_rows.total, 1);
    assert_eq!(retry_rows.rows[0].id, low.id);
}

#[tokio::test]
async fn anchored_queue_leasing_drains_backlog_within_the_accepted_batch_limit() {
    use attune_common::repositories::accepted_batch_dependency::MAX_ACCEPTED_BATCH_ITEMS;

    let (db, queue) = create_queue_fixture().await;
    let requested_size = MAX_ACCEPTED_BATCH_ITEMS as i64 + 5;
    let item_ids: Vec<i64> = sqlx::query_scalar(
        "INSERT INTO work_queue_item(queue, queue_ref, payload, enqueue_source)
         SELECT $1, $2, '{\"order_id\":1}'::jsonb, 'test' FROM generate_series(1,$3::bigint)
         RETURNING id",
    )
    .bind(queue.id)
    .bind(&queue.r#ref)
    .bind(requested_size)
    .fetch_all(&*db)
    .await
    .unwrap();
    let mut leased_ids = Vec::new();
    for expected_count in [MAX_ACCEPTED_BATCH_ITEMS, 5] {
        let mut tx = db.begin().await.unwrap();
        let anchor = WorkQueueItemRepository::lock_next_dispatch_item(&mut tx, queue.id, None)
            .await
            .unwrap()
            .unwrap();
        let items = WorkQueueItemRepository::lease_batch_from_dispatch_item(
            &mut tx,
            LeaseWorkQueueItemsInput {
                separate_requesters: false,
                queue: queue.id,
                ready_statuses: vec![WorkQueueItemStatus::Queued],
                limit: requested_size,
                batch_coalescing: None,
                leased_execution: None,
                lease_token: Uuid::new_v4(),
                lease_expires_at: Utc::now() + Duration::minutes(5),
            },
            anchor.id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(items.len(), expected_count);
        leased_ids.extend(items.into_iter().map(|item| item.id));
        tx.commit().await.unwrap();
    }
    assert_eq!(leased_ids, item_ids);
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn work_queue_item_repository_coalesces_within_same_priority_band() {
    let (pool, queue) = create_queue_fixture().await;

    let group_member_1 = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("first group member");
    let _user = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("user-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "User"}, "id": 2}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("user");
    let group_member_2 = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-2".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 3}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("second group member");
    let _lower_priority_group_member = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-3".to_string()),
            priority: 40,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 4}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("lower priority group member");

    let leased = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 3,
            batch_coalescing: Some(attune_common::models::WorkQueueBatchCoalescingConfig {
                enabled: true,
                group_by_path: Some("attributes.sobject_type".to_string()),
                across_priorities: false,
            }),
            leased_execution: None,
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
    )
    .await
    .expect("lease coalesced batch");

    assert_eq!(leased.len(), 2);
    assert_eq!(leased[0].id, group_member_1.id);
    assert_eq!(leased[1].id, group_member_2.id);
}

#[tokio::test]
async fn work_queue_item_repository_can_coalesce_across_priorities() {
    let (pool, queue) = create_queue_fixture().await;

    let group_member_1 = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("first group member");
    let _user = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("user-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "User"}, "id": 2}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("user");
    let group_member_2 = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-2".to_string()),
            priority: 40,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 3}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("second group member");
    let group_member_3 = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-3".to_string()),
            priority: 30,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 4}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("third group member");

    let leased = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 3,
            batch_coalescing: Some(attune_common::models::WorkQueueBatchCoalescingConfig {
                enabled: true,
                group_by_path: Some("attributes.sobject_type".to_string()),
                across_priorities: true,
            }),
            leased_execution: None,
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
    )
    .await
    .expect("lease coalesced batch");

    assert_eq!(leased.len(), 3);
    assert_eq!(leased[0].id, group_member_1.id);
    assert_eq!(leased[1].id, group_member_2.id);
    assert_eq!(leased[2].id, group_member_3.id);
}

#[tokio::test]
async fn work_queue_item_repository_returns_partial_batch_when_only_partial_group_matches() {
    let (pool, queue) = create_queue_fixture().await;

    let group_member = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("gm-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "GroupMember"}, "id": 1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("group member");
    let _user = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("user-1".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"attributes": {"sobject_type": "User"}, "id": 2}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("user");

    let leased = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 3,
            batch_coalescing: Some(attune_common::models::WorkQueueBatchCoalescingConfig {
                enabled: true,
                group_by_path: Some("attributes.sobject_type".to_string()),
                across_priorities: false,
            }),
            leased_execution: None,
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
    )
    .await
    .expect("lease partial coalesced batch");

    assert_eq!(leased.len(), 1);
    assert_eq!(leased[0].id, group_member.id);
}

#[tokio::test]
async fn work_queue_item_repository_falls_back_to_fifo_when_group_value_is_missing() {
    let (pool, queue) = create_queue_fixture().await;

    let first = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("first".to_string()),
            priority: 50,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"id": 1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("first item");
    let second = WorkQueueItemRepository::create(
        &pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some("second".to_string()),
            priority: 40,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"id": 2, "attributes": {"sobject_type": "User"}}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .expect("second item");

    let leased = WorkQueueItemRepository::lease_next_batch(
        &pool,
        LeaseWorkQueueItemsInput {
            separate_requesters: false,
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 2,
            batch_coalescing: Some(attune_common::models::WorkQueueBatchCoalescingConfig {
                enabled: true,
                group_by_path: Some("attributes.sobject_type".to_string()),
                across_priorities: true,
            }),
            leased_execution: None,
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
    )
    .await
    .expect("lease fallback batch");

    assert_eq!(leased.len(), 2);
    assert_eq!(leased[0].id, first.id);
    assert_eq!(leased[1].id, second.id);
}

#[tokio::test]
async fn active_dispatch_count_is_queue_scoped_and_tracks_terminal_transitions() {
    let (db, queue) = create_queue_fixture().await;
    assert_eq!(
        WorkQueueDispatchRepository::count_active_for_queue(&db, queue.id)
            .await
            .unwrap(),
        0
    );
    // A second queue in the same database makes cross-queue leakage observable.
    let other = create_queue(&db).await;
    let mut active_ids = Vec::new();
    for (index, status) in [
        WorkQueueDispatchStatus::Leased,
        WorkQueueDispatchStatus::Dispatched,
        WorkQueueDispatchStatus::Completed,
        WorkQueueDispatchStatus::Failed,
        WorkQueueDispatchStatus::Released,
        WorkQueueDispatchStatus::Cancelled,
    ]
    .into_iter()
    .enumerate()
    {
        for target in [&queue, &other] {
            let dispatch = WorkQueueDispatchRepository::create(
                &db,
                CreateWorkQueueDispatchInput {
                    id: None,
                    queue: target.id,
                    queue_ref: target.r#ref.clone(),
                    execution: target.id * 100 + index as i64,
                    status,
                    leased_item_count: 1,
                },
            )
            .await
            .unwrap();
            if target.id == queue.id
                && matches!(
                    status,
                    WorkQueueDispatchStatus::Leased | WorkQueueDispatchStatus::Dispatched
                )
            {
                active_ids.push(dispatch.id);
            }
        }
    }
    let search = WorkQueueDispatchRepository::search(
        &db,
        &WorkQueueDispatchSearchFilters {
            queue: Some(queue.id),
            statuses: Some(vec![
                WorkQueueDispatchStatus::Leased,
                WorkQueueDispatchStatus::Dispatched,
            ]),
            limit: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(search.rows.len(), 1);
    assert_eq!(search.total, 2);
    assert_eq!(
        WorkQueueDispatchRepository::count_active_for_queue(&db, queue.id)
            .await
            .unwrap(),
        search.total
    );
    for (index, dispatch) in active_ids.into_iter().enumerate() {
        WorkQueueDispatchRepository::update(
            &db,
            dispatch,
            UpdateWorkQueueDispatchInput {
                status: Some(WorkQueueDispatchStatus::Completed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            WorkQueueDispatchRepository::count_active_for_queue(&db, queue.id)
                .await
                .unwrap(),
            1 - index as u64
        );
    }
    assert_eq!(
        WorkQueueDispatchRepository::count_active_for_queue(&db, other.id)
            .await
            .unwrap(),
        2
    );
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn work_queue_dispatch_repository_tracks_active_and_terminal_dispatches() {
    let (pool, queue) = create_queue_fixture().await;

    let dispatch = WorkQueueDispatchRepository::create(
        &pool,
        CreateWorkQueueDispatchInput {
            id: None,
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            execution: 9001,
            status: WorkQueueDispatchStatus::Leased,
            leased_item_count: 2,
        },
    )
    .await
    .expect("create dispatch");

    let found = WorkQueueDispatchRepository::find_by_execution(&pool, dispatch.execution)
        .await
        .expect("find dispatch")
        .expect("dispatch exists");
    assert_eq!(found.id, dispatch.id);

    let active = WorkQueueDispatchRepository::list_active(&pool)
        .await
        .expect("list active");
    assert!(active.iter().any(|row| row.id == dispatch.id));

    let filtered = WorkQueueDispatchRepository::search(
        &pool,
        &WorkQueueDispatchSearchFilters {
            queue: Some(queue.id),
            statuses: Some(vec![WorkQueueDispatchStatus::Leased]),
            limit: 10,
            offset: 0,
            ..Default::default()
        },
    )
    .await
    .expect("search dispatches");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.rows[0].id, dispatch.id);

    let (publish, recover) = tokio::join!(
        WorkQueueDispatchRepository::mark_dispatched_if_leased(&pool, dispatch.id),
        WorkQueueDispatchRepository::mark_dispatched_if_leased(&pool, dispatch.id),
    );
    assert_ne!(publish.unwrap(), recover.unwrap());

    let updated = WorkQueueDispatchRepository::update(
        &pool,
        dispatch.id,
        UpdateWorkQueueDispatchInput {
            status: Some(WorkQueueDispatchStatus::Completed),
            leased_item_count: Some(2),
        },
    )
    .await
    .expect("update dispatch");
    assert_eq!(updated.status, WorkQueueDispatchStatus::Completed);
    assert!(
        !WorkQueueDispatchRepository::mark_dispatched_if_leased(&pool, dispatch.id)
            .await
            .unwrap()
    );
    assert_eq!(
        WorkQueueDispatchRepository::find_by_execution(&pool, dispatch.execution)
            .await
            .unwrap()
            .unwrap()
            .status,
        WorkQueueDispatchStatus::Completed
    );

    let active_after = WorkQueueDispatchRepository::list_active(&pool)
        .await
        .expect("list active after completion");
    assert!(!active_after.iter().any(|row| row.id == dispatch.id));
}

#[tokio::test]
async fn manual_step_excludes_items_from_an_older_enqueue_transaction() {
    let (db, queue) = create_queue_fixture().await;
    WorkQueueRepository::update(
        &db,
        queue.id,
        UpdateWorkQueueInput {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let input = |priority| CreateWorkQueueItemInput {
        queue: queue.id,
        queue_ref: queue.r#ref.clone(),
        item_key: None,
        priority,
        status: WorkQueueItemStatus::Queued,
        payload: json!({"order_id": priority}),
        metadata: json!({}),
        trace_tag: None,
        enqueue_source: "test".into(),
        requested_by_identity: None,
        requested_by_execution: None,
        requested_by_enforcement: None,
        leased_execution: None,
        lease_token: None,
        lease_expires_at: None,
        attempt_count: 0,
        last_error: None,
        ack_summary: None,
    };
    let head = WorkQueueItemRepository::create(&db, input(1))
        .await
        .unwrap();
    let mut later_enqueue = db.begin().await.unwrap();
    let (enqueue_pid, enqueue_started_at): (i32, chrono::DateTime<Utc>) =
        sqlx::query_as("SELECT pg_backend_pid(), NOW()")
            .fetch_one(&mut *later_enqueue)
            .await
            .unwrap();

    let mut step = db.begin().await.unwrap();
    WorkQueueRepository::find_by_id_for_update(&mut step, queue.id)
        .await
        .unwrap()
        .unwrap();
    let step_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *step)
        .await
        .unwrap();
    let later_input = input(100);
    let enqueue = tokio::spawn(async move {
        let item = WorkQueueItemRepository::create(&mut *later_enqueue, later_input).await?;
        later_enqueue.commit().await?;
        Ok::<_, attune_common::Error>(item)
    });
    let blocked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(step_pid)
                .bind(enqueue_pid)
                .fetch_one(&mut *step)
                .await
                .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    let last_allocated: i64 = sqlx::query_scalar("SELECT last_value FROM work_queue_item_id_seq")
        .fetch_one(&mut *step)
        .await
        .unwrap();
    let through_item = WorkQueueItemRepository::latest_ready_item_id(&mut step, queue.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(through_item, head.id);
    assert!(
        WorkQueueRepository::request_manual_dispatch(&mut step, queue.id, through_item)
            .await
            .unwrap()
    );
    step.commit().await.unwrap();
    let late = enqueue.await.unwrap().unwrap();
    blocked.expect("enqueue should wait for the manual step's queue lock");
    assert_eq!(
        last_allocated, head.id,
        "the queue lock must precede ID allocation"
    );
    assert!(late.id > through_item);
    assert_eq!(late.created, enqueue_started_at);

    let mut tx = db.begin().await.unwrap();
    let leased = WorkQueueItemRepository::lease_next_manual_batch(
        &mut tx,
        LeaseWorkQueueItemsInput {
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 2,
            batch_coalescing: None,
            separate_requesters: false,
            leased_execution: None,
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
        through_item,
    )
    .await
    .unwrap();
    assert_eq!(
        leased.iter().map(|item| item.id).collect::<Vec<_>>(),
        [head.id]
    );
    tx.rollback().await.unwrap();
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn readiness_hints_only_include_selected_queues_with_dispatchable_statuses() {
    let (db, empty) = create_queue_fixture().await;
    let mut selected = vec![empty.id];
    let mut expected = Vec::new();
    for status in [
        WorkQueueItemStatus::Queued,
        WorkQueueItemStatus::Retry,
        WorkQueueItemStatus::Leased,
        WorkQueueItemStatus::Completed,
        WorkQueueItemStatus::Failed,
        WorkQueueItemStatus::Skipped,
        WorkQueueItemStatus::Cancelled,
    ] {
        let queue = create_queue(&db).await;
        selected.push(queue.id);
        if matches!(
            status,
            WorkQueueItemStatus::Queued | WorkQueueItemStatus::Retry
        ) {
            expected.push(queue.id);
        }
        WorkQueueItemRepository::create(
            &db,
            CreateWorkQueueItemInput {
                queue: queue.id,
                queue_ref: queue.r#ref.clone(),
                item_key: None,
                priority: 0,
                status,
                payload: json!({"order_id": 1}),
                metadata: json!({}),
                trace_tag: None,
                enqueue_source: "api".into(),
                requested_by_identity: None,
                requested_by_execution: None,
                requested_by_enforcement: None,
                leased_execution: None,
                lease_token: (status == WorkQueueItemStatus::Leased).then(Uuid::new_v4),
                lease_expires_at: (status == WorkQueueItemStatus::Leased)
                    .then(|| Utc::now() + Duration::minutes(5)),
                attempt_count: 0,
                last_error: None,
                ack_summary: None,
            },
        )
        .await
        .unwrap();
    }
    let mut ready = WorkQueueItemRepository::queues_with_ready_items(&db, &selected)
        .await
        .unwrap();
    ready.sort_unstable();
    expected.sort_unstable();
    assert_eq!(ready, expected);
    assert!(
        WorkQueueItemRepository::queues_with_ready_items(&db, &[empty.id])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(WorkQueueItemRepository::queues_with_ready_items(&db, &[])
        .await
        .unwrap()
        .is_empty());

    // This is not a remembered empty result: the next snapshot sees new work.
    sqlx::query("UPDATE work_queue_item SET status = 'retry', lease_token = NULL, lease_expires_at = NULL WHERE queue = $1")
        .bind(selected[3])
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        WorkQueueItemRepository::queues_with_ready_items(&db, &[selected[3]])
            .await
            .unwrap(),
        vec![selected[3]]
    );
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn queue_ack_metadata_keeps_public_siblings_and_reclaims_superseded_ciphertext() {
    use attune_common::repositories::{
        execution_secret_value::ExecutionSecretValueRepository as Secrets,
        work_queue::UpdateWorkQueueItemInput,
        work_queue_output::{
            WorkQueueOutputRepository as Outputs, ENTITY_QUEUE_ITEM_ACK_SUMMARY,
            ENTITY_QUEUE_ITEM_LAST_ERROR, ENTITY_QUEUE_ITEM_RESULT,
        },
        Patch,
    };
    use attune_common::secret_values::{
        prepare_secret_values, restore_secret_values, SecretSource, SecretValueInput,
        ENTITY_EXECUTION_RESULT,
    };
    let (db, queue) = create_queue_fixture().await;
    let key = "queue-ack-projection-owned-fixture-key";
    let item = WorkQueueItemRepository::create(
        &db,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref,
            item_key: None,
            priority: 0,
            status: WorkQueueItemStatus::Queued,
            payload: json!({"order_id":1}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "test".into(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await
    .unwrap();
    // Secret entity IDs intentionally have no runtime FK; this owned synthetic
    // source exercises projection storage independently of admission fixtures.
    let source_id = item.id;
    let secret_path = "/queue_ack/items/0/summary/token";
    let provenance = SecretSource::ParameterSchema {
        path: secret_path.into(),
    }
    .provenance();
    let input = SecretValueInput {
        json_path: secret_path.into(),
        value: json!("private-ack-token"),
        source_kind: "provenance".into(),
        source_ref: Some(serde_json::to_string(&provenance).unwrap()),
    };
    let mut tx = db.begin().await.unwrap();
    Secrets::upsert_many_with_conn(
        &mut tx,
        ENTITY_EXECUTION_RESULT,
        source_id,
        &prepare_secret_values(vec![input], key).unwrap(),
    )
    .await
    .unwrap();
    let prepared = Outputs::prepare_item_metadata(
        &mut tx,
        source_id,
        0,
        WorkQueueItemStatus::Completed,
        json!({"status":"completed","summary":{"token":"private-ack-token","count":3}}),
        None,
        Some(key),
    )
    .await
    .unwrap();
    assert_eq!(prepared.summary["summary"]["count"], 3);
    assert!(attune_common::secret_values::is_redaction_marker(
        &prepared.summary["summary"]["token"]
    ));
    assert!(!prepared.summary.to_string().contains("private-ack-token"));
    WorkQueueItemRepository::update(
        &mut *tx,
        item.id,
        UpdateWorkQueueItemInput {
            status: Some(WorkQueueItemStatus::Completed),
            ack_summary: Some(Patch::Set(prepared.summary.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Outputs::persist_item_metadata(&mut tx, item.id, &prepared)
        .await
        .unwrap();
    let stored = Secrets::find_stored_by_entity(&mut *tx, ENTITY_QUEUE_ITEM_ACK_SUMMARY, item.id)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].json_path, "/summary/token");
    assert_eq!(
        restore_secret_values(prepared.summary.clone(), &stored, key).unwrap()["summary"]["token"],
        "private-ack-token"
    );
    assert_eq!(
        Secrets::find_stored_by_entity(&mut *tx, ENTITY_QUEUE_ITEM_RESULT, item.id)
            .await
            .unwrap()
            .len(),
        1
    );
    WorkQueueItemRepository::update(
        &mut *tx,
        item.id,
        UpdateWorkQueueItemInput {
            ack_summary: Some(Patch::Set(
                json!({"status":"completed","summary":{"count":4}}),
            )),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        Secrets::find_stored_by_entity(&mut *tx, ENTITY_QUEUE_ITEM_ACK_SUMMARY, item.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        Secrets::find_stored_by_entity(&mut *tx, ENTITY_QUEUE_ITEM_RESULT, item.id)
            .await
            .unwrap()
            .is_empty()
    );
    // Re-materialize to verify owned queue deletion also clears all projections.
    Outputs::persist_item_metadata(&mut tx, item.id, &prepared)
        .await
        .unwrap();
    WorkQueueItemRepository::delete(&mut *tx, item.id)
        .await
        .unwrap();
    for kind in [
        ENTITY_QUEUE_ITEM_ACK_SUMMARY,
        ENTITY_QUEUE_ITEM_LAST_ERROR,
        ENTITY_QUEUE_ITEM_RESULT,
    ] {
        assert!(Secrets::find_stored_by_entity(&mut *tx, kind, item.id)
            .await
            .unwrap()
            .is_empty());
    }
    tx.commit().await.unwrap();
    db.cleanup().await.unwrap();
}
