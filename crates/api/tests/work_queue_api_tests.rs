use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use helpers::{create_test_pack, Result, TestContext};
use serde_json::json;
use tower::ServiceExt;

use attune_common::{
    models::{
        ActionReferenceVisibility, ExecutionStatus, WorkQueueBatchMode, WorkQueueDispatchStatus,
        WorkQueueUpdateStrategy,
    },
    repositories::{
        action::{ActionRepository, CreateActionInput},
        component_lifecycle::PackProjectionIds,
        execution::{CreateExecutionInput, ExecutionRepository},
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
            PermissionAssignmentRepository, PermissionSetRepository, UpdateIdentityInput,
        },
        work_queue::{
            CreateWorkQueueDispatchInput, CreateWorkQueueInput, CreateWorkQueueItemInput,
            UpdateWorkQueueItemInput, WorkQueueDispatchRepository, WorkQueueItemRepository,
            WorkQueueRepository,
        },
        Create, FindById, FindByRef, Update,
    },
};

mod helpers;
#[path = "work_queue_api/manual_rollout.rs"]
mod manual_rollout;
#[path = "recorded_consumers/pre_admitted_queue.rs"]
mod pre_admitted_queue;

async fn create_pack_with_action(
    ctx: &TestContext,
    pack_ref: &str,
    action_ref: &str,
) -> (
    attune_common::models::Pack,
    attune_common::models::action::Action,
) {
    let pack = create_test_pack(&ctx.pool, pack_ref)
        .await
        .expect("create test pack");
    let action = ActionRepository::create(
        &ctx.pool,
        CreateActionInput {
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            output_policy: Default::default(),
            output_format: Default::default(),
            r#ref: action_ref.to_string(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: format!("Action {}", action_ref),
            description: Some("Queue dispatch action".to_string()),
            entrypoint: Some("main.py".to_string()),
            runtime: None,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: serde_json::json!({}),
            worker_selector: serde_json::json!({}),
            worker_tolerations: serde_json::json!([]),
            worker_affinity: serde_json::json!({}),
            param_schema: None,
            out_schema: None,
            is_adhoc: false,
            accesses_mcp: false,
            default_execution_permission_set_refs: Vec::new(),
            reference_visibility: Default::default(),
            reference_allowed_pack_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            log_retention_policy: None,
            log_retention_limit: None,
            stdout_log_inline_max_bytes: None,
            timeout_seconds: None,
        },
    )
    .await
    .expect("create test action");
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            ..PackProjectionIds::default()
        },
    )
    .await
    .expect("activate test pack release");
    admit_dispatch_fixture(
        ctx,
        &pack,
        attune_common::runtime_authority::InvocationBinding::Action {
            action_ref: action.r#ref.clone(),
        },
    )
    .await
    .expect("admit published dispatch action");

    (pack, action)
}

async fn register_scoped_user(
    ctx: &TestContext,
    login: &str,
    grants: serde_json::Value,
) -> Result<String> {
    let response = ctx
        .post(
            "/auth/register",
            json!({
                "login": login,
                "password": "TestPassword123!",
                "display_name": format!("Queue Visibility User {}", login),
            }),
            None,
        )
        .await?;

    assert!(
        response.status() == StatusCode::OK || response.status() == StatusCode::CREATED,
        "expected 200/201 from /auth/register, got {}",
        response.status()
    );
    let body: serde_json::Value = response.json().await?;
    let token = body["data"]["access_token"]
        .as_str()
        .expect("missing access token")
        .to_string();

    let identity = IdentityRepository::find_by_login(&ctx.pool, login)
        .await?
        .expect("registered identity should exist");
    let permset = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!("test.queue_visibility_{}", uuid::Uuid::new_v4().simple()),
            pack: None,
            pack_ref: None,
            label: Some("Queue visibility test grants".to_string()),
            description: None,
            grants,
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: permset.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    attune_api::authz::AuthorizationService::invalidate_permission_set_caches().await;

    Ok(token)
}

async fn register_queue_admin(ctx: &TestContext) -> String {
    register_scoped_user(
        ctx,
        &format!("queue_admin_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {"resource": "queues", "actions": ["read", "create", "update", "delete"]},
            {"resource": "queue_items", "actions": ["read", "create", "update", "delete"]},
            // Human acceptance through an ad hoc queue also invokes its target action.
            {"resource": "actions", "actions": ["execute"]}
        ]),
    )
    .await
    .expect("queue admin token")
}

async fn create_queue_with_visibility(
    ctx: &TestContext,
    pack_ref: &str,
    queue_name: &str,
    visibility: ActionReferenceVisibility,
    allowed_pack_refs: Vec<String>,
) -> attune_common::models::work_queue::WorkQueue {
    let (pack, action) = create_pack_with_action(
        ctx,
        pack_ref,
        &format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple()),
    )
    .await;

    let queue = WorkQueueRepository::create(
        &ctx.pool,
        CreateWorkQueueInput {
            r#ref: format!("{}.{}", pack.r#ref, queue_name),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            is_adhoc: false,
            label: format!("Queue {}", queue_name),
            description: None,
            enabled: true,
            accepting_new_items: true,
            dispatch_action: Some(action.id),
            dispatch_action_ref: action.r#ref,
            default_priority: 0,
            allow_pending_update: true,
            update_strategy: WorkQueueUpdateStrategy::Replace,
            batch_mode: WorkQueueBatchMode::Single,
            item_schema: json!({}),
            action_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({}),
            reference_visibility: visibility,
            reference_allowed_pack_refs: allowed_pack_refs,
        },
    )
    .await
    .expect("create queue");
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            work_queues: vec![queue.id],
            ..Default::default()
        },
    )
    .await
    .expect("activate queue schema source");
    admit_queue_fixture(ctx, &pack, &queue)
        .await
        .expect("admit managed queue");
    queue
}

async fn admit_queue_fixture(
    ctx: &TestContext,
    pack: &attune_common::models::Pack,
    queue: &attune_common::models::work_queue::WorkQueue,
) -> Result<i64> {
    admit_dispatch_fixture(
        ctx,
        pack,
        attune_common::runtime_authority::InvocationBinding::Queue {
            queue_ref: queue.r#ref.clone(),
            action_ref: queue.dispatch_action_ref.clone(),
        },
    )
    .await
}

async fn admit_dispatch_fixture(
    ctx: &TestContext,
    pack: &attune_common::models::Pack,
    binding: attune_common::runtime_authority::InvocationBinding,
) -> Result<i64> {
    use attune_common::{
        repositories::{
            executable_snapshot::ExecutableSnapshotRepository,
            runtime_authority::RuntimeAuthorityRepository,
        },
        runtime_authority::{InvocationPolicy, RuntimePolicy},
    };
    use std::collections::BTreeMap;
    let mut tx = ctx.pool.begin().await?;
    let owner = RuntimeAuthorityRepository::ensure_owner(&mut tx, pack.id).await?;
    let snapshot =
        ExecutableSnapshotRepository::resolve_for_action_ref(&mut *tx, binding.action_ref())
            .await?;
    let policy = RuntimeAuthorityRepository::capture_policy(
        &mut tx,
        &RuntimePolicy {
            owner,
            release_id: snapshot.release.id,
            release_digest: snapshot.release.digest.clone(),
            concrete_targets: BTreeMap::new(),
            invocations: vec![InvocationPolicy {
                binding,
                target_release_id: snapshot.release.id,
                target_release_digest: snapshot.release.digest.clone(),
                permission_sets: BTreeMap::new(),
                standard_access: false,
                foreign_workflow_policy: None,
                metadata_revision: None,
                source_id: None,
                dispatch_template_digest: None,
            }],
        },
    )
    .await?;
    RuntimeAuthorityRepository::activate_policy(&mut tx, policy.id).await?;
    tx.commit().await?;
    Ok(policy.id)
}

#[tokio::test]
async fn queue_requester_grouping_round_trips_through_create_inspect_and_update() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let token = register_queue_admin(&ctx).await;
    let (_, action) =
        create_pack_with_action(&ctx, "batch_grouping", "batch_grouping.dispatch").await;
    let path = "/api/v1/queues/adhoc.batch_grouping";
    let response = ctx.post("/api/v1/queues", json!({"ref":"adhoc.batch_grouping", "label":"Batch grouping",
        "dispatch_action_ref":action.r#ref, "batch_mode":"batch", "config":{"dispatch":{"separate_requesters":true}}
    }), Some(&token)).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["data"]["config"]["dispatch"]["separate_requesters"],
        true
    );
    for separate in [false, true] {
        let response = ctx
            .put(
                path,
                json!({"config":{"dispatch":{"separate_requesters":separate}}}),
                Some(&token),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let response = ctx.get(path, Some(&token)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await?;
        assert_eq!(
            body["data"]["config"]["dispatch"]["separate_requesters"],
            separate
        );
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn queue_bulk_dispatch_pins_both_actions_and_leases_the_whole_pending_backlog() -> Result<()>
{
    exercise_bulk_dispatch(None, false, false).await
}

#[tokio::test]
#[ignore = "requires a run-owned RabbitMQ vhost via ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL"]
async fn queue_bulk_dispatch_publishes_one_execution_for_the_whole_backlog() -> Result<()> {
    let broker_url = std::env::var("ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL")?;
    exercise_bulk_dispatch(Some(&broker_url), false, false).await
}

#[tokio::test]
#[ignore = "requires a run-owned RabbitMQ vhost via ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL"]
async fn queue_bulk_dispatch_delivers_api_items_and_accepts_per_item_outcomes() -> Result<()> {
    let broker_url = std::env::var("ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL")?;
    exercise_bulk_dispatch(Some(&broker_url), true, false).await
}

#[tokio::test]
#[ignore = "requires a run-owned RabbitMQ vhost via ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL"]
async fn queue_manual_bulk_run_ignores_threshold_on_a_disabled_queue() -> Result<()> {
    let broker_url = std::env::var("ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL")?;
    exercise_bulk_dispatch(Some(&broker_url), false, true).await
}

async fn exercise_bulk_dispatch(
    broker_url: Option<&str>,
    api_delivery: bool,
    manual: bool,
) -> Result<()> {
    use attune_common::{
        models::{WorkQueueBulkDispatchConfig, WorkQueueItemStatus},
        repositories::work_queue::LeaseWorkQueueItemsInput,
    };
    use chrono::{Duration, Utc};
    use uuid::Uuid;

    let ctx = TestContext::new().await?.with_auth().await?;
    let suffix = Uuid::new_v4().simple();
    let login = format!("bulk_operator_{suffix}");
    let admin = register_scoped_user(
        &ctx,
        &login,
        json!([
            {"resource": "queues", "actions": ["create", "read", "update"]},
            {"resource": "queue_items", "actions": ["create", "read", "update"]},
            {"resource": "actions", "actions": ["execute"]},
        ]),
    )
    .await?;
    let token = Some(admin.as_str());
    let queue_ref = format!("adhoc.backlog_{suffix}");
    let permission_refs = if api_delivery {
        let set = PermissionSetRepository::create(
            &ctx.pool,
            CreatePermissionSetInput {
                r#ref: format!("test.bulk_results_{suffix}"),
                pack: None,
                pack_ref: None,
                label: None,
                description: None,
                grants: json!([{
                    "resource": "queue_items", "actions":["read","update"],
                    "constraints": {"refs": [queue_ref]}
                }]),
            },
        )
        .await?;
        vec![set.r#ref]
    } else {
        Vec::new()
    };
    let primary_pack = format!("primary_{suffix}");
    let bulk_pack = format!("bulk_{suffix}");
    let (_, primary) =
        create_pack_with_action(&ctx, &primary_pack, &format!("{primary_pack}.consume")).await;
    let (_, bulk_action) =
        create_pack_with_action(&ctx, &bulk_pack, &format!("{bulk_pack}.consume")).await;
    let bulk = WorkQueueBulkDispatchConfig {
        action_ref: bulk_action.r#ref,
        threshold: if manual { 4 } else { 2 },
        max_items_per_run: None,
        delivery: if api_delivery {
            attune_common::models::WorkQueueBulkDelivery::Api
        } else {
            Default::default()
        },
        action_params: serde_json::from_value(if api_delivery {
            json!({"queue":"orders"})
        } else {
            json!({"backlog":"{{ items }}","source":"orders"})
        })?,
    };
    if api_delivery {
        let preview = ctx.post(
            "/api/v1/queues/bulk-permissions/preview",
            json!({"queue_ref":queue_ref,"action_ref":bulk.action_ref,"permission_set_refs":[]}),
            token,
        ).await?;
        assert_eq!(preview.status(), StatusCode::OK);
        assert_eq!(
            preview.json::<serde_json::Value>().await?["data"]["missing"],
            json!(["queue_items:read", "queue_items:update"])
        );
        let denied = ctx
            .post(
                "/api/v1/queues",
                json!({"ref":queue_ref, "label":"Backlog", "dispatch_action_ref":primary.r#ref,
                "permission_set_refs":[], "config":{"dispatch":{"bulk":bulk}}}),
                token,
            )
            .await?;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    }
    let create = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "label": "Backlog",
                "enabled": !manual,
                "dispatch_action_ref": primary.r#ref,
                "permission_set_refs": permission_refs,
                "config": { "dispatch": { "bulk": bulk, "retry_limit": 3 } }
            }),
            token,
        )
        .await?;
    assert_eq!(
        create.status(),
        StatusCode::CREATED,
        "{}",
        create.text().await?
    );
    let patch = ctx
        .put(
            &format!("/api/v1/queues/{queue_ref}"),
            json!({"config_patch":{"dispatch":{"retry_limit":4}}}),
            token,
        )
        .await?;
    assert_eq!(patch.status(), StatusCode::OK, "{}", patch.text().await?);
    let patched = patch.json::<serde_json::Value>().await?;
    assert_eq!(
        patched["data"]["config"]["dispatch"]["bulk"],
        serde_json::to_value(&bulk)?
    );
    assert_eq!(patched["data"]["config"]["dispatch"]["retry_limit"], 4);
    let queue = WorkQueueRepository::find_by_ref(&ctx.pool, &queue_ref)
        .await?
        .unwrap();

    let lease = || LeaseWorkQueueItemsInput {
        queue: queue.id,
        separate_requesters: false,
        ready_statuses: vec![WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry],
        limit: 1,
        batch_coalescing: None,
        leased_execution: None,
        lease_token: Uuid::new_v4(),
        lease_expires_at: Utc::now() + Duration::minutes(5),
    };
    let items_url = format!("/api/v1/queues/{queue_ref}/items");
    let primary_only = register_scoped_user(
        &ctx,
        &format!("primary_only_{suffix}"),
        json!([
            {"resource": "queue_items", "actions": ["create"]},
            {"resource": "actions", "actions": ["execute"], "constraints": {"refs": [primary.r#ref]}}
        ]),
    ).await?;
    let denied = ctx
        .post(&items_url, json!({"payload": {}}), Some(&primary_only))
        .await?;
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "{}",
        denied.text().await?
    );
    assert!(WorkQueueItemRepository::list_for_queue(&ctx.pool, queue.id)
        .await?
        .is_empty());
    let enqueue = |priority| {
        ctx.post(
            &items_url,
            json!({"payload":{"priority":priority}, "priority":priority}),
            token,
        )
    };
    let first = enqueue(1).await?;
    assert_eq!(
        first.status(),
        StatusCode::CREATED,
        "{}",
        first.text().await?
    );
    let mut tx = ctx.pool.begin().await?;
    WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id).await?;
    assert!(
        WorkQueueItemRepository::lease_bulk_backlog(&mut tx, lease(), queue.is_adhoc, &bulk)
            .await?
            .is_empty()
    );
    tx.rollback().await?;

    for priority in [3, 2] {
        let response = enqueue(priority).await?;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "{}",
            response.text().await?
        );
    }
    let mut tx = ctx.pool.begin().await?;
    WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id).await?;
    let mut changed = bulk.clone();
    changed
        .action_params
        .insert("source".into(), json!("changed"));
    assert!(WorkQueueItemRepository::lease_bulk_backlog(
        &mut tx,
        lease(),
        queue.is_adhoc,
        &changed
    )
    .await?
    .is_empty());
    let through = if manual {
        WorkQueueItemRepository::latest_ready_item_id(&mut tx, queue.id).await?
    } else {
        None
    };
    let items = WorkQueueItemRepository::lease_bulk_dispatch(
        &mut tx,
        lease(),
        queue.is_adhoc,
        &bulk,
        through,
    )
    .await?;
    assert_eq!(
        items.iter().map(|item| item.priority).collect::<Vec<_>>(),
        [3, 2, 1]
    );
    for item in &items {
        assert_eq!(item.status, WorkQueueItemStatus::Leased);
        assert_eq!(item.attempt_count, 1);
        assert_eq!(
            item.executable_snapshot
                .as_ref()
                .unwrap()
                .pointer("/executable/action/ref")
                .unwrap(),
            &bulk.action_ref
        );
    }
    assert!(WorkQueueItemRepository::lease_next_batch(&mut *tx, lease())
        .await?
        .is_empty());
    tx.rollback().await?;

    let mut tx = ctx.pool.begin().await?;
    let primary_batch = WorkQueueItemRepository::lease_next_batch(&mut *tx, lease()).await?;
    assert_eq!(primary_batch.len(), 1);
    assert_eq!(
        primary_batch[0]
            .executable_snapshot
            .as_ref()
            .unwrap()
            .pointer("/executable/action/ref")
            .unwrap(),
        &primary.r#ref
    );
    tx.rollback().await?;
    if broker_url.is_none() {
        use attune_common::models::WorkQueueBulkDelivery;
        use attune_common::repositories::work_queue::WorkQueueBulkReadiness;
        let mut tx = ctx.pool.begin().await?;
        WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id).await?;
        let mut bounded = bulk.clone();
        bounded.delivery = WorkQueueBulkDelivery::Api;
        bounded.max_items_per_run = Some(113);
        bounded.threshold = 257;
        sqlx::query(
            "WITH example AS (
                SELECT binding.pack_release, binding.executable_snapshot, binding.action_params
                FROM work_queue_item_bulk_executable binding JOIN work_queue_item i ON i.id=binding.item
                WHERE i.queue=$1 ORDER BY i.id LIMIT 1
             ), added AS (
                INSERT INTO work_queue_item (queue,queue_ref,payload,enqueue_source)
                SELECT $1,$2,'{}','test' FROM generate_series(1,260) RETURNING id
             )
             INSERT INTO work_queue_item_bulk_executable (item,pack_release,executable_snapshot,action_params,api_delivery)
             SELECT added.id,example.pack_release,example.executable_snapshot,example.action_params,TRUE
             FROM added CROSS JOIN example",
        ).bind(queue.id).bind(&queue_ref).execute(&mut *tx).await?;
        assert_eq!(
            WorkQueueItemRepository::bulk_backlog_readiness(&mut tx, &queue).await?,
            Some(WorkQueueBulkReadiness::ExceedsLimit)
        );
        let mut first_leased_item = None;
        for size in [113, 113, 34, 0] {
            let leased = WorkQueueItemRepository::lease_bulk_backlog(
                &mut tx,
                lease(),
                queue.is_adhoc,
                &bounded,
            )
            .await?;
            assert_eq!(leased.len(), size);
            if first_leased_item.is_none() {
                first_leased_item = leased.first().map(|item| item.id);
            }
        }
        let retry = first_leased_item.unwrap();
        sqlx::query("UPDATE work_queue_item SET status='retry', lease_token=NULL, lease_expires_at=NULL WHERE id=$1")
            .bind(retry).execute(&mut *tx).await?;
        let resumed =
            WorkQueueItemRepository::lease_bulk_backlog(&mut tx, lease(), queue.is_adhoc, &bounded)
                .await?;
        assert_eq!(
            resumed.iter().map(|item| item.id).collect::<Vec<_>>(),
            [retry]
        );
        tx.rollback().await?;

        let mut tx = ctx.pool.begin().await?;
        WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id).await?;
        bounded.threshold = 50_000;
        bounded.max_items_per_run = Some(1_000);
        sqlx::query(
            "WITH example AS (
                SELECT binding.pack_release, binding.executable_snapshot, binding.action_params
                FROM work_queue_item_bulk_executable binding JOIN work_queue_item i ON i.id=binding.item
                WHERE i.queue=$1 ORDER BY i.id LIMIT 1
             ), added AS (
                INSERT INTO work_queue_item (queue,queue_ref,payload,enqueue_source)
                SELECT $1,$2,'{}','test' FROM generate_series(1,49996) RETURNING id
             )
             INSERT INTO work_queue_item_bulk_executable (item,pack_release,executable_snapshot,action_params,api_delivery)
             SELECT added.id,example.pack_release,example.executable_snapshot,example.action_params,TRUE
             FROM added CROSS JOIN example",
        ).bind(queue.id).bind(&queue_ref).execute(&mut *tx).await?;
        assert!(WorkQueueItemRepository::lease_bulk_backlog(
            &mut tx,
            lease(),
            queue.is_adhoc,
            &bounded
        )
        .await?
        .is_empty());
        // The threshold counts all ready work. The chosen run still contains
        // only the eligible pinned bindings.
        sqlx::query("INSERT INTO work_queue_item (queue,queue_ref,payload,enqueue_source) VALUES ($1,$2,'{}','test')")
            .bind(queue.id).bind(&queue_ref).execute(&mut *tx).await?;
        let first =
            WorkQueueItemRepository::lease_bulk_backlog(&mut tx, lease(), queue.is_adhoc, &bounded)
                .await?;
        let second =
            WorkQueueItemRepository::lease_bulk_backlog(&mut tx, lease(), queue.is_adhoc, &bounded)
                .await?;
        assert_eq!(first.len(), 1_000);
        assert_eq!(second.len(), 1_000);
        assert!(first.last().unwrap().id < second.first().unwrap().id);
        tx.rollback().await?;
    }
    if let Some(broker_url) = broker_url {
        use attune_common::mq::{Connection, MessageQueueConfig, Publisher, PublisherConfig};
        use attune_executor::queue_dispatcher::WorkQueueDispatcher;
        use std::{sync::Arc, time::Duration};

        let connection = Connection::connect(broker_url).await?;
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
        let dispatchers = [0, 1].map(|_| {
            let dispatcher = WorkQueueDispatcher::new(
                ctx.pool.clone(),
                publisher.clone(),
                ctx.state.config.security.encryption_key.clone(),
                None,
            );
            tokio::spawn(async move { dispatcher.start().await })
        });
        let dispatched = tokio::time::timeout(Duration::from_secs(20), async {
            if manual {
                loop {
                    let mut permit = ctx.pool.acquire().await?;
                    if WorkQueueRepository::manual_bulk_executor_available(&mut permit, None)
                        .await?
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let response = ctx
                    .post(
                        &format!("/api/v1/queues/{queue_ref}/run-bulk"),
                        json!(null),
                        token,
                    )
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::ACCEPTED,
                    "{}",
                    response.text().await?
                );
            }
            loop {
                let dispatches = WorkQueueDispatchRepository::search(
                    &ctx.pool,
                    &attune_common::repositories::work_queue::WorkQueueDispatchSearchFilters {
                        queue: Some(queue.id),
                        limit: 10,
                        ..Default::default()
                    },
                )
                .await?
                .rows;
                if dispatches
                    .iter()
                    .any(|dispatch| dispatch.status == WorkQueueDispatchStatus::Dispatched)
                {
                    break Ok::<_, Box<dyn std::error::Error>>(dispatches);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        for dispatcher in dispatchers {
            dispatcher.abort();
            assert!(dispatcher.await.unwrap_err().is_cancelled());
        }
        let dispatched = dispatched??;
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].leased_item_count, 3);
        let execution = ExecutionRepository::find_by_id(&ctx.pool, dispatched[0].execution)
            .await?
            .unwrap();
        assert_eq!(execution.action_ref, bulk.action_ref);
        if api_delivery {
            assert_eq!(execution.config, Some(json!({"queue":"orders"})));
            let outcomes = exercise_bulk_api(&ctx, execution.id, &admin).await?;
            finish_bulk_execution(&ctx, broker_url, &publisher, &execution, queue.id, outcomes)
                .await?;
        } else {
            assert_eq!(
                execution.config,
                Some(
                    json!({"backlog": [{"priority":3}, {"priority":2}, {"priority":1}], "source":"orders"})
                ),
            );
        }
        drop(publisher);
        connection.close().await?;
    }
    ctx.cleanup().await?;
    Ok(())
}

async fn exercise_bulk_api(ctx: &TestContext, execution: i64, admin: &str) -> Result<[i64; 3]> {
    let mut tx = ctx.pool.begin().await?;
    helpers::delegated::start(&mut tx, execution).await?;
    tx.commit().await?;
    let token = helpers::delegated_source::execution_token(ctx, execution).await?;
    let endpoint = "/api/v1/queue-dispatches/current/items";
    assert_eq!(
        ctx.get(endpoint, Some(admin)).await?.status(),
        StatusCode::FORBIDDEN
    );
    let response = ctx
        .get(&format!("{endpoint}?limit=1"), Some(&token))
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    let page: serde_json::Value = response.json().await?;
    let first = page["data"]["items"][0]["id"].as_i64().unwrap();
    assert_eq!(page["data"]["items"][0]["payload"], json!({"priority":1}));
    assert_eq!(page["data"]["next_after"], first);
    let first_outcome = format!("{endpoint}/{first}/outcome");
    for status in ["completed", "completed"] {
        let response = ctx
            .put(&first_outcome, json!({"status":status}), Some(&token))
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "{}",
            response.text().await?
        );
    }
    assert_eq!(
        ctx.put(&first_outcome, json!({"status":"retry"}), Some(&token))
            .await?
            .status(),
        StatusCode::CONFLICT,
    );
    assert_eq!(
        ctx.put(
            &format!("{endpoint}/9223372036854775807/outcome"),
            json!({"status":"completed"}),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND,
    );
    let response = ctx.get(endpoint, Some(&token)).await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    let page: serde_json::Value = response.json().await?;
    let pending = page["data"]["items"].as_array().unwrap();
    assert_eq!(pending.len(), 2);
    let second = pending[0]["id"].as_i64().unwrap();
    let third = pending[1]["id"].as_i64().unwrap();
    assert!(page["data"]["next_after"].is_null());
    let response = ctx
        .put(
            &format!("{endpoint}/{second}/outcome"),
            json!({"status":"failed"}),
            Some(&token),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "{}",
        response.text().await?
    );
    Ok([first, second, third])
}

async fn finish_bulk_execution(
    ctx: &TestContext,
    broker_url: &str,
    publisher: &attune_common::mq::Publisher,
    execution: &attune_common::models::Execution,
    queue: i64,
    items: [i64; 3],
) -> Result<()> {
    use attune_common::{
        models::WorkQueueItemStatus,
        mq::{ExecutionCompletedPayload, MessageEnvelope, MessageType},
        repositories::work_queue::UpdateWorkQueueInput,
    };
    use std::time::Duration;

    let mut live_config = WorkQueueRepository::find_by_id(&ctx.pool, queue)
        .await?
        .unwrap()
        .config;
    live_config["dispatch"]["retry_limit"] = json!(0);
    WorkQueueRepository::update(
        &ctx.pool,
        queue,
        UpdateWorkQueueInput {
            enabled: Some(false),
            config: Some(live_config),
            ..Default::default()
        },
    )
    .await?;
    let running = ExecutionRepository::find_by_id(&ctx.pool, execution.id)
        .await?
        .unwrap();
    ExecutionRepository::transition_worker(
        &ctx.pool,
        execution.id,
        running.worker,
        ExecutionStatus::Failed,
        None,
    )
    .await?;
    let mut config = (*ctx.state.config).clone();
    config.message_queue.as_mut().unwrap().url = broker_url.into();
    let executor = attune_executor::service::ExecutorService::new(config).await?;
    let task = tokio::spawn({
        let executor = executor.clone();
        async move { executor.start().await }
    });
    let result: Result<_> = async {
        let payload = ExecutionCompletedPayload {
            execution_id: execution.id,
            action_id: execution.action.unwrap(),
            action_ref: execution.action_ref.clone(),
            status: "Failed".into(),
            result: None,
            completed_at: chrono::Utc::now(),
        };
        publisher
            .publish_envelope(&MessageEnvelope::new(
                MessageType::ExecutionCompleted,
                payload,
            ))
            .await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let rows = WorkQueueItemRepository::list_for_queue(&ctx.pool, queue).await?;
                if rows
                    .iter()
                    .all(|row| row.status != WorkQueueItemStatus::Leased)
                {
                    return Ok::<_, attune_common::Error>(rows);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|error| format!("bulk completion did not release its leases: {error}"))?
        .map_err(Into::into)
    }
    .await;
    executor.stop().await?;
    tokio::time::timeout(Duration::from_secs(15), task).await???;
    let rows = result?;
    for (item, status) in items.into_iter().zip([
        WorkQueueItemStatus::Completed,
        WorkQueueItemStatus::Failed,
        WorkQueueItemStatus::Retry,
    ]) {
        let row = rows.iter().find(|row| row.id == item).unwrap();
        assert_eq!(row.status, status);
        assert!(row.leased_execution.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn queue_api_bulk_enqueues_items() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");
    let admin_token = register_queue_admin(&ctx).await;
    let token = Some(admin_token.as_str());

    let pack_ref = format!("bulk_enqueue_pack_{}", uuid::Uuid::new_v4().simple());
    let action_ref = format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple());
    let (_pack, action) = create_pack_with_action(&ctx, &pack_ref, &action_ref).await;

    let queue_ref = format!("adhoc.bulk_enqueue_{}", uuid::Uuid::new_v4().simple());
    let create = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "label": "Bulk Enqueue Queue",
                "dispatch_action_ref": action.r#ref,
                "item_schema": {
                    "customer": { "type": "string", "required": true }
                }
            }),
            token,
        )
        .await
        .expect("create queue");
    assert_eq!(create.status(), StatusCode::CREATED);

    let response = ctx
        .post(
            &format!("/api/v1/queues/{}/items/bulk", queue_ref),
            json!({
                "items": [
                    {
                        "item_key": "bulk-1",
                        "priority": 5,
                        "payload": { "customer": "alice" }
                    },
                    {
                        "item_key": "bulk-2",
                        "payload": { "customer": "bob" }
                    }
                ]
            }),
            token,
        )
        .await
        .expect("bulk enqueue queue items");
    assert_eq!(response.status(), StatusCode::CREATED);

    let body: serde_json::Value = response.json().await.expect("bulk enqueue body");
    assert_eq!(body["data"]["created_count"].as_u64(), Some(2));
    assert_eq!(body["data"]["updated_count"].as_u64(), Some(0));
    assert_eq!(body["data"]["items"].as_array().map(Vec::len), Some(2));

    let rejected = ctx
        .post(
            &format!("/api/v1/queues/{}/items/bulk", queue_ref),
            json!({
                "items": [
                    {
                        "item_key": "rolled-back-item",
                        "payload": { "customer": "carol" }
                    },
                    {
                        "item_key": "invalid-trace-tag",
                        "payload": { "customer": "dave" },
                        "trace_tag": "\n"
                    }
                ]
            }),
            token,
        )
        .await
        .expect("reject invalid bulk enqueue");
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

    let queue = WorkQueueRepository::find_by_ref(&ctx.pool, &queue_ref)
        .await
        .expect("find queue")
        .expect("queue exists");
    let rolled_back_items =
        WorkQueueItemRepository::find_pending_by_item_key(&ctx.pool, queue.id, "rolled-back-item")
            .await
            .expect("find rolled-back item");
    assert!(rolled_back_items.is_empty());
}

#[tokio::test]
async fn queue_reference_visibility_filters_discovery_by_referencing_pack() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner_pack = format!("queue_owner_{}", suffix);
    let allowed_pack = format!("queue_allowed_{}", suffix);
    let other_pack = format!("queue_other_{}", suffix);

    let public_queue = create_queue_with_visibility(
        &ctx,
        &format!("{}_public", owner_pack),
        "public_queue",
        ActionReferenceVisibility::Public,
        Vec::new(),
    )
    .await;
    let private_queue = create_queue_with_visibility(
        &ctx,
        &owner_pack,
        "private_queue",
        ActionReferenceVisibility::Private,
        Vec::new(),
    )
    .await;
    let restricted_queue = create_queue_with_visibility(
        &ctx,
        &format!("{}_restricted", owner_pack),
        "restricted_queue",
        ActionReferenceVisibility::Restricted,
        vec![allowed_pack.clone()],
    )
    .await;

    let token = register_scoped_user(
        &ctx,
        &format!("queue_reader_{}", suffix),
        json!([
            {
                "resource": "queues",
                "actions": ["read"]
            }
        ]),
    )
    .await
    .expect("scoped reader");

    let list_default = ctx
        .get("/api/v1/queues", Some(&token))
        .await
        .expect("list queues");
    assert_eq!(list_default.status(), StatusCode::OK);
    let list_default_body: serde_json::Value = list_default.json().await.expect("list body");
    let default_refs: Vec<&str> = list_default_body["items"]
        .as_array()
        .expect("queue array")
        .iter()
        .filter_map(|queue| queue["ref"].as_str())
        .collect();
    assert!(default_refs.contains(&public_queue.r#ref.as_str()));
    assert!(!default_refs.contains(&private_queue.r#ref.as_str()));
    assert!(!default_refs.contains(&restricted_queue.r#ref.as_str()));

    let list_allowed = ctx
        .get(
            &format!("/api/v1/queues?referencing_pack_ref={}", allowed_pack),
            Some(&token),
        )
        .await
        .expect("list allowed queues");
    assert_eq!(list_allowed.status(), StatusCode::OK);
    let list_allowed_body: serde_json::Value = list_allowed.json().await.expect("list body");
    let allowed_refs: Vec<&str> = list_allowed_body["items"]
        .as_array()
        .expect("queue array")
        .iter()
        .filter_map(|queue| queue["ref"].as_str())
        .collect();
    assert!(allowed_refs.contains(&public_queue.r#ref.as_str()));
    assert!(!allowed_refs.contains(&private_queue.r#ref.as_str()));
    assert!(allowed_refs.contains(&restricted_queue.r#ref.as_str()));

    let list_other = ctx
        .get(
            &format!("/api/v1/queues?referencing_pack_ref={}", other_pack),
            Some(&token),
        )
        .await
        .expect("list other queues");
    assert_eq!(list_other.status(), StatusCode::OK);
    let list_other_body: serde_json::Value = list_other.json().await.expect("list body");
    let other_refs: Vec<&str> = list_other_body["items"]
        .as_array()
        .expect("queue array")
        .iter()
        .filter_map(|queue| queue["ref"].as_str())
        .collect();
    assert!(other_refs.contains(&public_queue.r#ref.as_str()));
    assert!(!other_refs.contains(&private_queue.r#ref.as_str()));
    assert!(!other_refs.contains(&restricted_queue.r#ref.as_str()));

    let get_restricted_allowed = ctx
        .get(
            &format!(
                "/api/v1/queues/{}?referencing_pack_ref={}",
                restricted_queue.r#ref, allowed_pack
            ),
            Some(&token),
        )
        .await
        .expect("get restricted queue");
    assert_eq!(get_restricted_allowed.status(), StatusCode::OK);

    let get_restricted_other = ctx
        .get(
            &format!(
                "/api/v1/queues/{}?referencing_pack_ref={}",
                restricted_queue.r#ref, other_pack
            ),
            Some(&token),
        )
        .await
        .expect("get restricted queue as other pack");
    assert_eq!(get_restricted_other.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_queue_items_require_operation_grants() -> Result<()> {
    use attune_common::auth::jwt::{generate_worker_token, validate_token};

    let ctx = TestContext::new().await?.with_auth().await?;
    let access = register_queue_admin(&ctx).await;
    let actor = validate_token(&access, &ctx.state.jwt_config)?
        .sub
        .parse()?;
    let worker = generate_worker_token(actor, "queue-worker", &ctx.state.jwt_config, Some(300))?;
    let (_pack, action) = create_pack_with_action(
        &ctx,
        "public_queue_fixture",
        "public_queue_fixture.dispatch",
    )
    .await;
    let queue_ref = "adhoc.public_items";
    ctx.post(
        "/api/v1/queues",
        json!({
            "ref": queue_ref,
            "label": "Public items",
            "dispatch_action_ref": action.r#ref,
            "item_schema": {"record": {"type": "string"}}
        }),
        Some(&access),
    )
    .await?
    .assert_status(StatusCode::CREATED);
    let queue_path = format!("/api/v1/queues/{queue_ref}");
    let items_path = format!("{queue_path}/items");
    let enqueue = ctx
        .post(
            &items_path,
            json!({"payload":{"record":"accepted"}}),
            Some(&access),
        )
        .await?
        .assert_status(StatusCode::CREATED);
    let body: serde_json::Value = enqueue.json().await?;
    let item_id = body["data"]["id"].as_i64().ok_or("missing queue item ID")?;
    let item_path = format!("{items_path}/{item_id}");
    let before = WorkQueueItemRepository::find_by_id(&ctx.pool, item_id)
        .await?
        .ok_or("missing accepted queue item")?;
    let service = Some(worker.as_str());
    for path in [&items_path, &item_path] {
        ctx.get(path, service)
            .await?
            .assert_status(StatusCode::FORBIDDEN);
    }
    for (suffix, request) in [
        ("", json!({"payload":{}})),
        ("/bulk", json!({"items":[{"payload":{}}]})),
        ("/query/preview", json!({"selector":{"path":"$"}})),
        (
            "/query/apply",
            json!({"selector":{"path":"$"}, "operation":"reprioritize", "priority":10}),
        ),
    ] {
        ctx.post(&format!("{items_path}{suffix}"), request, service)
            .await?
            .assert_status(StatusCode::FORBIDDEN);
    }
    ctx.put(&item_path, json!({"priority":10}), service)
        .await?
        .assert_status(StatusCode::FORBIDDEN);
    // Definition deletion would also delete the queue's items.
    for path in [&item_path, &queue_path] {
        ctx.delete(path, service)
            .await?
            .assert_status(StatusCode::FORBIDDEN);
    }
    ctx.get(&item_path, Some(&access))
        .await?
        .assert_status(StatusCode::OK);
    let execution = helpers::delegated_source::token(&ctx, actor, &["standard".into()]).await?;
    ctx.get(&item_path, Some(&execution))
        .await?
        .assert_status(StatusCode::FORBIDDEN);
    let trace_path = format!("/api/v1/traces/{queue_ref}.{item_id}");
    for (token, expected) in [(&execution, vec![]), (&access, vec![item_id])] {
        let body = ctx
            .get(&trace_path, Some(token))
            .await?
            .assert_status(StatusCode::OK)
            .json()
            .await?;
        assert_eq!(trace_queue_item_ids(&body), expected);
    }
    let items = WorkQueueItemRepository::list_for_queue(&ctx.pool, before.queue).await?;
    assert_eq!(serde_json::to_value(items)?, json!([before]));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn private_queue_item_submission_requires_constrained_item_grant() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let public_queue = create_queue_with_visibility(
        &ctx,
        &format!("queue_item_public_{}", suffix),
        "inbox",
        ActionReferenceVisibility::Public,
        Vec::new(),
    )
    .await;
    let private_queue = create_queue_with_visibility(
        &ctx,
        &format!("queue_item_private_{}", suffix),
        "inbox",
        ActionReferenceVisibility::Private,
        Vec::new(),
    )
    .await;

    let broad_item_token = register_scoped_user(
        &ctx,
        &format!("queue_item_broad_{}", suffix),
        json!([
            {
                "resource": "queue_items",
                "actions": ["create"]
            }
        ]),
    )
    .await
    .expect("broad queue item user");

    let enqueue_public = ctx
        .post(
            &format!("/api/v1/queues/{}/items", public_queue.r#ref),
            json!({ "payload": { "id": 1 } }),
            Some(&broad_item_token),
        )
        .await
        .expect("enqueue public queue");
    assert_eq!(enqueue_public.status(), StatusCode::NOT_IMPLEMENTED);
    let diagnostic: serde_json::Value = enqueue_public.json().await.expect("readiness diagnostic");
    assert!(diagnostic["error"]
        .as_str()
        .unwrap()
        .contains("Recorded queue sponsorship"));

    let enqueue_private_broad = ctx
        .post(
            &format!("/api/v1/queues/{}/items", private_queue.r#ref),
            json!({ "payload": { "id": 2 } }),
            Some(&broad_item_token),
        )
        .await
        .expect("enqueue private queue with broad grant");
    assert_eq!(enqueue_private_broad.status(), StatusCode::FORBIDDEN);

    let constrained_item_token = register_scoped_user(
        &ctx,
        &format!("queue_item_constrained_{}", suffix),
        json!([
            {
                "resource": "queue_items",
                "actions": ["create"],
                "constraints": {
                    "refs": [private_queue.r#ref]
                }
            }
        ]),
    )
    .await
    .expect("constrained queue item user");

    let enqueue_private_constrained = ctx
        .post(
            &format!("/api/v1/queues/{}/items", private_queue.r#ref),
            json!({ "payload": { "id": 3 } }),
            Some(&constrained_item_token),
        )
        .await
        .expect("enqueue private queue with constrained grant");
    assert_eq!(
        enqueue_private_constrained.status(),
        StatusCode::NOT_IMPLEMENTED
    );
    let diagnostic: serde_json::Value = enqueue_private_constrained
        .json()
        .await
        .expect("readiness diagnostic");
    assert!(diagnostic["error"]
        .as_str()
        .unwrap()
        .contains("Recorded queue sponsorship"));

    let bulk = ctx
        .post(
            &format!("/api/v1/queues/{}/items/bulk", public_queue.r#ref),
            json!({
                "items": [
                    { "item_key": "denied-first", "payload": { "id": 4 } },
                    { "item_key": "denied-second", "payload": { "id": 5 } }
                ]
            }),
            Some(&broad_item_token),
        )
        .await
        .expect("bulk enqueue without coordinated readiness");
    assert_eq!(bulk.status(), StatusCode::NOT_IMPLEMENTED);
    for queue in [&public_queue, &private_queue] {
        assert!(WorkQueueItemRepository::list_for_queue(&ctx.pool, queue.id)
            .await
            .expect("pending items")
            .is_empty());
    }
}

#[tokio::test]
async fn api_created_pack_owned_queue_is_api_managed() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");
    let admin_token = register_queue_admin(&ctx).await;
    let token = Some(admin_token.as_str());

    let pack_ref = format!("queue_api_owned_{}", uuid::Uuid::new_v4().simple());
    let action_ref = format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple());
    let (pack, action) = create_pack_with_action(&ctx, &pack_ref, &action_ref).await;
    let queue_ref = format!("{}.api_queue_{}", pack.r#ref, uuid::Uuid::new_v4().simple());

    let create = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "pack_ref": pack.r#ref,
                "label": "API-managed Queue",
                "dispatch_action_ref": action.r#ref
            }),
            token,
        )
        .await
        .expect("create queue");
    assert_eq!(create.status(), StatusCode::CREATED);
    let create_body: serde_json::Value = create.json().await.expect("create body");
    assert_eq!(create_body["data"]["is_adhoc"], true);
    assert_eq!(create_body["data"]["pack_ref"], pack.r#ref);

    let api_managed = ctx
        .get("/api/v1/queues?is_adhoc=true", token)
        .await
        .expect("list API-managed queues");
    assert_eq!(api_managed.status(), StatusCode::OK);
    let api_managed_body: serde_json::Value = api_managed
        .json()
        .await
        .expect("API-managed queue list body");
    assert!(api_managed_body["items"]
        .as_array()
        .expect("queue list")
        .iter()
        .any(|queue| queue["ref"] == queue_ref));

    let update = ctx
        .put(
            &format!("/api/v1/queues/{}", queue_ref),
            json!({ "label": "Updated API-managed Queue" }),
            token,
        )
        .await
        .expect("update queue");
    assert_eq!(update.status(), StatusCode::OK);
}

#[tokio::test]
async fn queue_api_supports_merge_patch_enqueue_and_pending_item_lifecycle() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");
    let admin_token = register_queue_admin(&ctx).await;
    let token = Some(admin_token.as_str());

    let pack_ref = format!("queue_api_pack_{}", uuid::Uuid::new_v4().simple());
    let action_ref = format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple());
    let (_pack, action) = create_pack_with_action(&ctx, &pack_ref, &action_ref).await;

    let queue_ref = format!("adhoc.queue_{}", uuid::Uuid::new_v4().simple());
    let create = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "label": "API Queue",
                "dispatch_action_ref": action.r#ref,
                "accepting_new_items": true,
                "allow_pending_update": true,
                "update_strategy": "merge_patch",
                "batch_mode": "batch",
                "item_schema": {
                    "customer": { "type": "string", "required": true },
                    "flags": { "type": "object" }
                },
                "config": {
                    "ack_contract": { "version": 2 }
                }
            }),
            token,
        )
        .await
        .expect("create queue");
    assert_eq!(create.status(), StatusCode::CREATED);

    let first_enqueue = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "order-123",
                "priority": 9,
                "payload": {
                    "customer": "alice",
                    "flags": { "first": true }
                },
                "metadata": {
                    "attempt": 1
                }
            }),
            token,
        )
        .await
        .expect("enqueue first item");
    assert_eq!(first_enqueue.status(), StatusCode::CREATED);
    let first_body: serde_json::Value = first_enqueue.json().await.expect("enqueue body");
    let item_id = first_body["data"]["id"].as_i64().expect("queue item id");
    assert_eq!(first_body["data"]["enqueue_source"], "api");

    let merged_enqueue = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "order-123",
                "payload": {
                    "flags": { "first": false, "second": true },
                    "status": "retrying"
                },
                "metadata": {
                    "worker": "api-test"
                }
            }),
            token,
        )
        .await
        .expect("enqueue merge patch item");
    assert_eq!(merged_enqueue.status(), StatusCode::OK);
    let merged_body: serde_json::Value = merged_enqueue.json().await.expect("merge body");
    assert_eq!(merged_body["data"]["id"].as_i64(), Some(item_id));
    assert_eq!(merged_body["data"]["priority"].as_i64(), Some(9));
    assert_eq!(merged_body["data"]["payload"]["customer"], "alice");
    assert_eq!(merged_body["data"]["payload"]["flags"]["first"], false);
    assert_eq!(merged_body["data"]["payload"]["flags"]["second"], true);
    assert_eq!(merged_body["data"]["payload"]["status"], "retrying");
    assert_eq!(merged_body["data"]["metadata"]["attempt"], 1);
    assert_eq!(merged_body["data"]["metadata"]["worker"], "api-test");
    assert_eq!(merged_body["data"]["enqueue_source"], "api");

    let update = ctx
        .put(
            &format!("/api/v1/queues/{}/items/{}", queue_ref, item_id),
            json!({
                "priority": 12,
                "payload": {
                    "customer": "bob"
                },
                "metadata": {
                    "manual": true
                }
            }),
            token,
        )
        .await
        .expect("update queue item");
    assert_eq!(update.status(), StatusCode::OK);
    let update_body: serde_json::Value = update.json().await.expect("update body");
    assert_eq!(update_body["data"]["priority"], 12);
    assert_eq!(update_body["data"]["payload"]["customer"], "bob");
    assert_eq!(update_body["data"]["metadata"]["manual"], true);

    let list = ctx
        .get(
            &format!(
                "/api/v1/queues/{}/items?statuses=queued&statuses=retry",
                queue_ref
            ),
            token,
        )
        .await
        .expect("list queue items");
    assert_eq!(list.status(), StatusCode::OK);
    let list_body: serde_json::Value = list.json().await.expect("list body");
    assert_eq!(list_body["pagination"]["total_items"].as_u64(), Some(1));
    assert_eq!(list_body["items"][0]["id"].as_i64(), Some(item_id));

    let list_comma_separated = ctx
        .get(
            &format!("/api/v1/queues/{}/items?statuses=queued,retry", queue_ref),
            token,
        )
        .await
        .expect("list queue items with comma separated statuses");
    assert_eq!(list_comma_separated.status(), StatusCode::OK);

    let delete = ctx
        .delete(
            &format!("/api/v1/queues/{}/items/{}", queue_ref, item_id),
            token,
        )
        .await
        .expect("delete queue item");
    assert_eq!(delete.status(), StatusCode::OK);

    let get_queue = ctx
        .get(&format!("/api/v1/queues/{}", queue_ref), token)
        .await
        .expect("get queue");
    assert_eq!(get_queue.status(), StatusCode::OK);
    let queue_body: serde_json::Value = get_queue.json().await.expect("queue body");
    assert_eq!(queue_body["data"]["batch_mode"], "batch");
    assert_eq!(
        queue_body["data"]["item_schema"]["customer"]["type"],
        "string"
    );
}

#[tokio::test]
async fn queue_api_supports_jsonpath_preview_and_bulk_operations() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");
    let admin_token = register_queue_admin(&ctx).await;
    let token = Some(admin_token.as_str());

    let pack_ref = format!("queue_selector_pack_{}", uuid::Uuid::new_v4().simple());
    let action_ref = format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple());
    let (_pack, action) = create_pack_with_action(&ctx, &pack_ref, &action_ref).await;

    let queue_ref = format!("adhoc.selector_{}", uuid::Uuid::new_v4().simple());
    let create = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "label": "Selector Queue",
                "dispatch_action_ref": action.r#ref,
                "item_schema": {
                    "customer": { "type": "string", "required": true },
                    "flags": { "type": "object" }
                }
            }),
            token,
        )
        .await
        .expect("create queue");
    assert_eq!(create.status(), StatusCode::CREATED);

    let alice_one = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "alice-1",
                "priority": 5,
                "payload": { "customer": "alice", "flags": { "source": "first" } }
            }),
            token,
        )
        .await
        .expect("enqueue alice one");
    assert_eq!(alice_one.status(), StatusCode::CREATED);
    let alice_one_body: serde_json::Value = alice_one.json().await.expect("alice one body");
    let alice_one_id = alice_one_body["data"]["id"].as_i64().expect("alice one id");

    let alice_two = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "alice-2",
                "priority": 1,
                "payload": { "customer": "alice", "flags": { "source": "second" } }
            }),
            token,
        )
        .await
        .expect("enqueue alice two");
    assert_eq!(alice_two.status(), StatusCode::CREATED);
    let alice_two_body: serde_json::Value = alice_two.json().await.expect("alice two body");
    let alice_two_id = alice_two_body["data"]["id"].as_i64().expect("alice two id");

    let bob = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "bob-1",
                "priority": 10,
                "payload": { "customer": "bob" }
            }),
            token,
        )
        .await
        .expect("enqueue bob");
    assert_eq!(bob.status(), StatusCode::CREATED);
    let bob_body: serde_json::Value = bob.json().await.expect("bob body");
    let bob_id = bob_body["data"]["id"].as_i64().expect("bob id");

    let bob_item = WorkQueueItemRepository::find_by_id(&ctx.pool, bob_id)
        .await
        .expect("find bob")
        .expect("bob item");
    let completed_bob = WorkQueueItemRepository::update(
        &ctx.pool,
        bob_item.id,
        UpdateWorkQueueItemInput {
            status: Some(attune_common::models::WorkQueueItemStatus::Completed),
            ..Default::default()
        },
    )
    .await
    .expect("complete bob");
    assert_eq!(
        completed_bob.status,
        attune_common::models::WorkQueueItemStatus::Completed
    );

    let preview = ctx
        .post(
            &format!("/api/v1/queues/{}/items/query/preview", queue_ref),
            json!({
                "selector": {
                    "path": "$.payload.customer ? (@ == $target)",
                    "vars": { "target": "alice" }
                },
                "limit": 100
            }),
            token,
        )
        .await
        .expect("preview selector");
    assert_eq!(preview.status(), StatusCode::OK);
    let preview_body: serde_json::Value = preview.json().await.expect("preview body");
    assert_eq!(preview_body["data"]["matched_count"].as_u64(), Some(2));
    assert_eq!(preview_body["data"]["preview_count"].as_u64(), Some(2));

    let patch = ctx
        .post(
            &format!("/api/v1/queues/{}/items/query/apply", queue_ref),
            json!({
                "selector": {
                    "path": "$.payload.customer ? (@ == $target)",
                    "vars": { "target": "alice" }
                },
                "operation": "patch_payload",
                "payload_patch": {
                    "flags": { "bulk": true }
                },
                "preview_limit": 100
            }),
            token,
        )
        .await
        .expect("patch selected items");
    assert_eq!(patch.status(), StatusCode::OK);
    let patch_body: serde_json::Value = patch.json().await.expect("patch body");
    assert_eq!(patch_body["data"]["matched_count"].as_u64(), Some(2));
    assert_eq!(patch_body["data"]["affected_count"].as_u64(), Some(2));

    ctx.flush_audit().await.expect("flush bulk operation audit");
    let audit_details: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE event_type = 'queue_items.bulk_operation.applied' ORDER BY created DESC, id DESC LIMIT 1",
    )
    .fetch_one(&ctx.pool)
    .await
    .expect("bulk operation audit details");
    assert_eq!(audit_details["selector_var_count"], 1);
    assert_eq!(audit_details["selector_var_keys"], json!(["target"]));
    assert!(audit_details.get("selector_vars").is_none());
    assert!(!audit_details.to_string().contains("alice"));

    for item_id in [alice_one_id, alice_two_id] {
        let item = WorkQueueItemRepository::find_by_id(&ctx.pool, item_id)
            .await
            .expect("find patched item")
            .expect("patched item");
        assert_eq!(item.payload["customer"], "alice");
        assert_eq!(item.payload["flags"]["bulk"], true);
    }

    let reprioritize = ctx
        .post(
            &format!("/api/v1/queues/{}/items/query/apply", queue_ref),
            json!({
                "selector": {
                    "path": "$.payload.flags.bulk ? (@ == true)",
                    "vars": {}
                },
                "operation": "reprioritize",
                "priority": 42,
                "preview_limit": 100
            }),
            token,
        )
        .await
        .expect("reprioritize selected items");
    assert_eq!(reprioritize.status(), StatusCode::OK);
    let reprioritize_body: serde_json::Value =
        reprioritize.json().await.expect("reprioritize body");
    assert_eq!(
        reprioritize_body["data"]["affected_count"].as_u64(),
        Some(2)
    );

    let cancel = ctx
        .post(
            &format!("/api/v1/queues/{}/items/query/apply", queue_ref),
            json!({
                "selector": {
                    "path": "$.payload.flags.bulk ? (@ == true)",
                    "vars": {}
                },
                "operation": "cancel",
                "preview_limit": 100
            }),
            token,
        )
        .await
        .expect("cancel selected items");
    assert_eq!(cancel.status(), StatusCode::OK);
    let cancel_body: serde_json::Value = cancel.json().await.expect("cancel body");
    assert_eq!(cancel_body["data"]["affected_count"].as_u64(), Some(2));

    for item_id in [alice_one_id, alice_two_id] {
        let item = WorkQueueItemRepository::find_by_id(&ctx.pool, item_id)
            .await
            .expect("find cancelled item")
            .expect("cancelled item");
        assert_eq!(item.priority, 42);
        assert_eq!(
            item.status,
            attune_common::models::WorkQueueItemStatus::Cancelled
        );
    }

    let invalid_selector = ctx
        .post(
            &format!("/api/v1/queues/{}/items/query/preview", queue_ref),
            json!({
                "selector": {
                    "path": "$.payload[",
                    "vars": {}
                }
            }),
            token,
        )
        .await
        .expect("invalid selector");
    assert_eq!(invalid_selector.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn queue_api_allows_pack_queue_labels_and_flags_but_blocks_deletion() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");
    let admin_token = register_queue_admin(&ctx).await;
    let token = Some(admin_token.as_str());

    let pack_ref = format!("queue_pack_{}", uuid::Uuid::new_v4().simple());
    let action_ref = format!("{}.dispatch_{}", pack_ref, uuid::Uuid::new_v4().simple());
    let (pack, action) = create_pack_with_action(&ctx, &pack_ref, &action_ref).await;

    let queue = WorkQueueRepository::create(
        &ctx.pool,
        CreateWorkQueueInput {
            r#ref: format!("{}.ops", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            is_adhoc: false,
            label: "Pack Queue".to_string(),
            description: Some("Pack-managed queue".to_string()),
            enabled: true,
            accepting_new_items: true,
            dispatch_action: Some(action.id),
            dispatch_action_ref: action.r#ref.clone(),
            default_priority: 0,
            allow_pending_update: false,
            update_strategy: WorkQueueUpdateStrategy::Replace,
            batch_mode: WorkQueueBatchMode::Single,
            item_schema: json!({
                "item": { "type": "object", "required": true }
            }),
            action_params: json!({
                "item": "{{ item }}"
            }),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({}),
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: Vec::new(),
        },
    )
    .await
    .expect("create pack queue");
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            work_queues: vec![queue.id],
            ..Default::default()
        },
    )
    .await
    .expect("project the actual managed queue");
    let policy_id = admit_queue_fixture(&ctx, &pack, &queue)
        .await
        .expect("admit managed queue");

    let list = ctx
        .get(&format!("/api/v1/packs/{}/queues", pack.r#ref), token)
        .await
        .expect("list pack queues");
    assert_eq!(list.status(), StatusCode::OK);
    let list_body: serde_json::Value = list.json().await.expect("list body");
    assert!(list_body["items"]
        .as_array()
        .expect("queue list")
        .iter()
        .any(|row| row["ref"] == queue.r#ref));

    let update = ctx
        .put(
            &format!("/api/v1/queues/{}", queue.r#ref),
            json!({
                "label": "Updated pack queue label"
            }),
            token,
        )
        .await
        .expect("update pack queue");
    assert_eq!(update.status(), StatusCode::OK);
    let updated: serde_json::Value = update.json().await.expect("updated queue body");
    assert_eq!(updated["data"]["label"], "Updated pack queue label");
    assert_eq!(
        current_queue_fixture_policy(&ctx, pack.id)
            .await
            .expect("current policy"),
        policy_id
    );

    let accepted = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue.r#ref),
            json!({"payload":{"item":{"id":"retained-item"}}}),
            token,
        )
        .await
        .expect("accept pending item");
    assert_eq!(accepted.status(), StatusCode::NOT_IMPLEMENTED);
    assert!(WorkQueueItemRepository::list_for_queue(&ctx.pool, queue.id)
        .await
        .expect("no new sponsorship")
        .is_empty());
    // Metadata/lifecycle controls still apply to genuinely pre-admitted rows.
    // Populate one using the canonical selector rather than enabling readiness.
    let owner: i64 = attune_common::auth::jwt::validate_token(&admin_token, &ctx.state.jwt_config)
        .unwrap()
        .sub
        .parse()
        .unwrap();
    let actor = IdentityRepository::find_by_id(&ctx.pool, owner)
        .await
        .unwrap()
        .unwrap();
    let item_id = pre_admitted_queue::pre_admitted_item(
        &ctx,
        &queue,
        None,
        json!({"item":{"id":"retained-item"}}),
        attune_common::repositories::ad_hoc_queue_admission::AdHocQueueSource::Human(
            attune_common::runtime_authority::HumanAttribution {
                identity_id: actor.id,
                login: actor.login,
            },
        ),
    )
    .await
    .expect("pre-admitted item")
    .id;
    let before = WorkQueueRepository::find_by_ref(&ctx.pool, &queue.r#ref)
        .await
        .expect("queue")
        .unwrap();
    let rejected = ctx
        .put(
            &format!("/api/v1/queues/{}", queue.r#ref),
            json!({"action_params":{"item":"{{ item.payload }}"}}),
            token,
        )
        .await
        .expect("attempt behavior edit");
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let denied: serde_json::Value = rejected.json().await.expect("behavior edit error");
    assert!(denied["error"]
        .as_str()
        .unwrap()
        .contains("Drain accepted queue items"));
    let after = WorkQueueRepository::find_by_ref(&ctx.pool, &queue.r#ref)
        .await
        .expect("queue")
        .unwrap();
    assert_eq!(after.action_params, before.action_params);
    assert_eq!(after.item_schema, before.item_schema);
    assert_eq!(after.dispatch_action, before.dispatch_action);
    assert_eq!(after.updated, before.updated);
    assert_eq!(
        current_queue_fixture_policy(&ctx, pack.id)
            .await
            .expect("current policy"),
        policy_id
    );
    let retained = WorkQueueItemRepository::find_by_id(&ctx.pool, item_id)
        .await
        .expect("retained item")
        .unwrap();
    assert_eq!(retained.payload, json!({"item":{"id":"retained-item"}}));
    assert_eq!(
        retained.status,
        attune_common::models::WorkQueueItemStatus::Queued
    );

    let toggle_processing = ctx
        .put(
            &format!("/api/v1/queues/{}", queue.r#ref),
            json!({
                "enabled": false,
                "accepting_new_items": false
            }),
            token,
        )
        .await
        .expect("toggle pack queue operational flags");
    assert_eq!(toggle_processing.status(), StatusCode::OK);

    let toggle_body: serde_json::Value = toggle_processing.json().await.expect("toggle body");
    assert_eq!(toggle_body["data"]["enabled"], false);
    assert_eq!(toggle_body["data"]["accepting_new_items"], false);
    assert_eq!(
        current_queue_fixture_policy(&ctx, pack.id)
            .await
            .expect("current policy"),
        policy_id
    );

    let step_url = format!("/api/v1/queues/{}/step", queue.r#ref);
    assert_eq!(
        ctx.app
            .clone()
            .oneshot(
                Request::post(step_url.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let other_manager = register_scoped_user(
        &ctx,
        "other_queue_manager",
        json!([{"resource":"queues","actions":["update"],"constraints":{"pack_refs":["other_pack"]}}]),
    )
    .await
    .expect("manager for another pack");
    assert_eq!(
        ctx.post(&step_url, json!(null), Some(&other_manager))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let scoped_manager = register_scoped_user(
        &ctx,
        "own_queue_manager",
        json!([{"resource":"queues","actions":["update"],"constraints":{"pack_refs":[pack.r#ref]}}]),
    )
    .await
    .expect("manager for this pack");
    let scoped_token = Some(scoped_manager.as_str());
    assert_eq!(
        ctx.post(&step_url, json!(null), scoped_token)
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let (executor, _) = manual_rollout::install_observations(&ctx).await.unwrap();
    let mut observation = ctx.pool.begin().await.unwrap();
    let boot = executor
        .prove_executor_boot(&mut observation)
        .await
        .unwrap();
    WorkQueueRepository::advertise_manual_dispatch(
        &mut observation,
        uuid::Uuid::new_v4(),
        Some(boot),
    )
    .await
    .unwrap();
    observation.commit().await.unwrap();
    let (first, second) = tokio::join!(
        ctx.post(&step_url, json!(null), scoped_token),
        ctx.post(&step_url, json!(null), scoped_token)
    );
    let statuses = [first.unwrap().status(), second.unwrap().status()];
    assert!(statuses.contains(&StatusCode::ACCEPTED), "{statuses:?}");
    assert!(statuses.contains(&StatusCode::CONFLICT), "{statuses:?}");

    let queue_url = format!("/api/v1/queues/{}", queue.r#ref);
    let stepped: serde_json::Value = ctx
        .get(&queue_url, token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stepped["data"]["manual_dispatch_pending"], true);
    assert_eq!(
        stepped["data"]["manual_dispatch_waiting_for_rollout"],
        false
    );
    assert_eq!(
        stepped["data"]["manual_dispatch_waiting_for_executor"],
        false
    );
    assert_eq!(stepped["data"]["enabled"], false);
    assert_eq!(
        ctx.put(&queue_url, json!({"enabled": true}), scoped_token)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.post(&step_url, json!(null), scoped_token)
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        ctx.put(&queue_url, json!({"enabled": false}), scoped_token)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(
        WorkQueueRepository::manual_dispatch_item_limit(&ctx.pool, queue.id)
            .await
            .unwrap()
            .is_none()
    );
    let still_pending = WorkQueueItemRepository::find_by_id(&ctx.pool, item_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_pending.status, retained.status);
    WorkQueueItemRepository::update(
        &ctx.pool,
        item_id,
        UpdateWorkQueueItemInput {
            status: Some(attune_common::models::WorkQueueItemStatus::Cancelled),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ctx.post(&step_url, json!(null), scoped_token)
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    let delete = ctx
        .delete(&format!("/api/v1/queues/{}", queue.r#ref), token)
        .await
        .expect("delete pack queue");
    assert_eq!(delete.status(), StatusCode::FORBIDDEN);
    ctx.cleanup().await.expect("clean up queue test");
}

#[tokio::test]
#[ignore = "requires a run-owned RabbitMQ vhost via ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL"]
async fn disabled_queues_dispatch_one_execution_per_step() -> Result<()> {
    use std::{sync::Arc, time::Duration};

    use attune_common::{
        models::WorkQueueItemStatus,
        mq::{Connection, MessageQueueConfig, Publisher, PublisherConfig},
        repositories::{
            maintenance::MaintenanceRepository,
            work_queue::{LeaseWorkQueueItemsInput, WorkQueueDispatchSearchFilters},
        },
    };
    use attune_executor::queue_dispatcher::WorkQueueDispatcher;

    let broker_url = std::env::var("ATTUNE_TEST_MANUAL_QUEUE_BROKER_URL")?;
    let ctx = TestContext::new().await?.with_auth().await?;
    let admin = register_queue_admin(&ctx).await;
    let token = Some(admin.as_str());
    let (_pack, action) =
        create_pack_with_action(&ctx, "step_fixture", "step_fixture.dispatch").await;
    let rejected = create_queue_with_visibility(
        &ctx,
        "step_recovery_fixture",
        "rejected",
        ActionReferenceVisibility::Public,
        vec![],
    )
    .await;
    let execution = ExecutionRepository::create(
        &ctx.pool,
        CreateExecutionInput {
            action: rejected.dispatch_action,
            action_ref: rejected.dispatch_action_ref.clone(),
            status: ExecutionStatus::Requested,
            ..Default::default()
        },
    )
    .await?;
    // Without a retained admission this managed lease cannot be published.
    // Its retry must leave other queues free to dispatch.
    let rejected_item = create_trace_queue_item(&ctx, &rejected, json!({})).await;
    WorkQueueItemRepository::lease_next_batch(
        &ctx.pool,
        LeaseWorkQueueItemsInput {
            queue: rejected.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued],
            limit: 1,
            batch_coalescing: None,
            separate_requesters: false,
            leased_execution: Some(execution.id),
            lease_token: uuid::Uuid::new_v4(),
            lease_expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(24),
        },
    )
    .await?;
    let rejected_dispatch: i64 = sqlx::query_scalar(
        "INSERT INTO work_queue_dispatch (queue, queue_ref, execution, leased_item_count, updated)
         VALUES ($1, $2, $3, 1, clock_timestamp() - INTERVAL '1 hour') RETURNING id",
    )
    .bind(rejected.id)
    .bind(&rejected.r#ref)
    .bind(execution.id)
    .fetch_one(&ctx.pool)
    .await?;
    let consumer = uuid::Uuid::new_v4();
    let mut queues = Vec::new();
    for (case, mode, batch_size, expected_count) in [
        ("single", "single", 2, 1),
        ("batch", "batch", 2, 2),
        ("large", "batch", 1_000, 1_000),
    ] {
        let queue_ref = format!("step_fixture.{case}");
        let queue_url = format!("/api/v1/queues/{queue_ref}");
        let create = ctx
            .post(
                "/api/v1/queues",
                json!({
                    "ref": queue_ref,
                    "label": queue_ref,
                    "dispatch_action_ref": action.r#ref,
                    "enabled": true,
                    "batch_mode": mode,
                    "config": { "dispatch": {
                        "concurrency": {"source": "literal", "value": 4},
                        "batch_size": {"source": "literal", "value": batch_size}
                    }}
                }),
                token,
            )
            .await?;
        assert_eq!(create.status(), StatusCode::CREATED);
        let enqueue = async |priority: i32| -> Result<i64> {
            let response = ctx
                .post(
                    &format!("{queue_url}/items"),
                    json!({"priority": priority, "payload": {"priority": priority}}),
                    token,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let body: serde_json::Value = response.json().await?;
            Ok(body["data"]["id"].as_i64().unwrap())
        };
        let low = enqueue(1).await?;
        assert_eq!(
            ctx.put(&queue_url, json!({"enabled": false}), token)
                .await?
                .status(),
            StatusCode::OK
        );
        let high = enqueue(3).await?;
        let medium = enqueue(2).await?;
        let mut items = vec![high, medium, low];
        if case == "large" {
            let backlog = vec![json!({"priority": 0, "payload": {}}); batch_size - items.len()];
            let response = ctx
                .post(
                    &format!("{queue_url}/items/bulk"),
                    json!({"items": backlog}),
                    token,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let body: serde_json::Value = response.json().await?;
            items.extend(
                body["data"]["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["id"].as_i64().unwrap()),
            );
        }
        WorkQueueRepository::advertise_manual_dispatch(
            &mut *ctx.pool.acquire().await?,
            consumer,
            None,
        )
        .await?;
        let step = ctx
            .post(&format!("{queue_url}/step"), json!(null), token)
            .await?;
        assert_eq!(step.status(), StatusCode::ACCEPTED);
        let late = enqueue(4).await?;
        items.push(late);
        let queue = WorkQueueRepository::find_by_ref(&ctx.pool, &queue_ref)
            .await?
            .unwrap();
        queues.push((queue.id, expected_count, items));
    }

    let connection = Connection::connect(&broker_url).await?;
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
    // Keep reconciliation blocked while the separate renewal loop reports
    // the same executor twice. The lock is released before waiting on leases.
    let mut recovery_block = ctx.pool.begin().await?;
    sqlx::query("LOCK TABLE work_queue_dispatch IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *recovery_block)
        .await?;
    // Competing polls exercise the shared request/dispatch transaction.
    let dispatchers = [0, 1].map(|_| {
        let dispatcher = WorkQueueDispatcher::new(
            ctx.pool.clone(),
            publisher.clone(),
            ctx.state.config.security.encryption_key.clone(),
            None,
        );
        tokio::spawn(async move { dispatcher.start().await })
    });
    let result = async {
        let renewed = tokio::time::timeout(Duration::from_secs(25), async {
            let (first_consumer, first_expiry) = loop {
                if let Some(observation) =
                    sqlx::query_as::<_, (uuid::Uuid, chrono::DateTime<chrono::Utc>)>(
                        "SELECT consumer, expires_at FROM work_queue_manual_dispatch_consumer
                     WHERE consumer <> $1 ORDER BY consumer LIMIT 1",
                    )
                    .bind(consumer)
                    .fetch_optional(&ctx.pool)
                    .await?
                {
                    break observation;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            loop {
                let renewed: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM work_queue_manual_dispatch_consumer
                     WHERE consumer = $1 AND expires_at > $2)",
                )
                .bind(first_consumer)
                .bind(first_expiry)
                .fetch_one(&ctx.pool)
                .await?;
                if renewed {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        recovery_block.rollback().await?;
        renewed??;
        for (queue_id, expected_count, items) in queues {
            let dispatch_timeout = if expected_count == 1_000 { 90 } else { 20 };
            let dispatched = tokio::time::timeout(Duration::from_secs(dispatch_timeout), async {
                loop {
                    let result = WorkQueueDispatchRepository::search(
                        &ctx.pool,
                        &WorkQueueDispatchSearchFilters {
                            queue: Some(queue_id),
                            limit: 10,
                            ..Default::default()
                        },
                    )
                    .await?;
                    if result
                        .rows
                        .first()
                        .is_some_and(|row| row.status == WorkQueueDispatchStatus::Dispatched)
                    {
                        return Ok::<_, attune_common::Error>(result.rows);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await??;
            assert_eq!(dispatched.len(), 1);
            assert_eq!(dispatched[0].leased_item_count as usize, expected_count);
            if expected_count == 1_000 {
                let execution = ExecutionRepository::find_by_id(&ctx.pool, dispatched[0].execution)
                    .await?
                    .unwrap();
                assert_eq!(execution.action_ref, action.r#ref);
                assert_eq!(
                    execution.config.unwrap()["items"].as_array().unwrap().len(),
                    expected_count
                );
            }
            assert!(
                WorkQueueRepository::manual_dispatch_item_limit(&ctx.pool, queue_id)
                    .await?
                    .is_none()
            );
            for (index, id) in items.into_iter().enumerate() {
                let item = WorkQueueItemRepository::find_by_id(&ctx.pool, id)
                    .await?
                    .unwrap();
                if index < expected_count {
                    assert_eq!(item.leased_execution, Some(dispatched[0].execution));
                } else {
                    assert_eq!(item.status, WorkQueueItemStatus::Queued);
                }
            }
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    for dispatcher in dispatchers {
        dispatcher.abort();
        assert!(dispatcher.await.unwrap_err().is_cancelled());
    }
    let reconciliation = async {
        assert_eq!(
            WorkQueueDispatchRepository::find_by_id(&ctx.pool, rejected_dispatch)
                .await?
                .unwrap()
                .status,
            WorkQueueDispatchStatus::Leased
        );
        assert_eq!(
            WorkQueueDispatchRepository::count_active_for_queue(&ctx.pool, rejected.id).await?,
            1,
        );
        let corrected = MaintenanceRepository::remediate_work_queue_state(&ctx.pool, 1800).await?;
        assert_eq!(corrected.dispatches_corrected, 1);
        assert_eq!(corrected.items_corrected, 1);
        assert_eq!(
            WorkQueueDispatchRepository::count_active_for_queue(&ctx.pool, rejected.id).await?,
            0,
        );
        let item = WorkQueueItemRepository::find_by_id(&ctx.pool, rejected_item.id)
            .await?
            .unwrap();
        assert_eq!(item.status, WorkQueueItemStatus::Failed);
        assert_eq!(item.leased_execution, None);
        Ok::<_, attune_common::Error>(())
    }
    .await;
    connection.close().await?;
    ctx.cleanup().await?;
    result?;
    reconciliation?;
    Ok(())
}

async fn current_queue_fixture_policy(ctx: &TestContext, pack: i64) -> Result<i64> {
    let mut tx = ctx.pool.begin().await?;
    let policy =
        attune_common::repositories::runtime_authority::RuntimeAuthorityRepository::current_policy(
            &mut tx, pack,
        )
        .await?
        .expect("admitted fixture policy");
    tx.commit().await?;
    Ok(policy.id)
}

async fn create_trace_queue_item(
    ctx: &TestContext,
    queue: &attune_common::models::work_queue::WorkQueue,
    payload: serde_json::Value,
) -> attune_common::models::WorkQueueItem {
    use attune_common::repositories::Create;
    WorkQueueItemRepository::create(
        &ctx.pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: None,
            priority: 0,
            status: attune_common::models::WorkQueueItemStatus::Queued,
            payload,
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
    .expect("create trace queue item")
}

fn trace_queue_item_ids(body: &serde_json::Value) -> Vec<i64> {
    body["data"]["queue_items"]
        .as_array()
        .expect("queue_items array")
        .iter()
        .map(|item| item["id"].as_i64().expect("queue item id"))
        .collect()
}

#[tokio::test]
async fn trace_report_enforces_per_queue_item_visibility() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");

    let suffix = uuid::Uuid::new_v4().simple().to_string();

    let public_queue = create_queue_with_visibility(
        &ctx,
        &format!("trace_pub_{}", suffix),
        "inbox",
        ActionReferenceVisibility::Public,
        Vec::new(),
    )
    .await;
    let private_queue = create_queue_with_visibility(
        &ctx,
        &format!("trace_priv_{}", suffix),
        "inbox",
        ActionReferenceVisibility::Private,
        Vec::new(),
    )
    .await;

    let public_item = create_trace_queue_item(&ctx, &public_queue, json!({ "id": 1 })).await;
    let private_item = create_trace_queue_item(&ctx, &private_queue, json!({ "id": 2 })).await;

    // Viewer has the reads required to load a trace report but no per-queue
    // management access, so private-queue items must be filtered out.
    let viewer_token = register_scoped_user(
        &ctx,
        &format!("trace_viewer_{}", suffix),
        json!([
            { "resource": "executions", "actions": ["read"] },
            { "resource": "enforcements", "actions": ["read"] },
            { "resource": "events", "actions": ["read"] },
            { "resource": "queue_items", "actions": ["read"] }
        ]),
    )
    .await
    .expect("viewer user");

    let public_trace = format!("{}.{}", public_queue.r#ref, public_item.id);
    let public_response = ctx
        .get(
            &format!("/api/v1/traces/{}", public_trace),
            Some(&viewer_token),
        )
        .await
        .expect("public trace report");
    assert_eq!(public_response.status(), StatusCode::OK);
    let public_body: serde_json::Value = public_response.json().await.expect("public body");
    assert_eq!(
        trace_queue_item_ids(&public_body),
        vec![public_item.id],
        "public queue item should appear in its origin trace report"
    );

    let private_trace = format!("{}.{}", private_queue.r#ref, private_item.id);
    let private_response = ctx
        .get(
            &format!("/api/v1/traces/{}", private_trace),
            Some(&viewer_token),
        )
        .await
        .expect("private trace report");
    assert_eq!(private_response.status(), StatusCode::OK);
    let private_body: serde_json::Value = private_response.json().await.expect("private body");
    assert!(
        trace_queue_item_ids(&private_body).is_empty(),
        "private queue item must be excluded from trace report for caller without queue visibility"
    );

    // A caller with queue management access on the private queue can see the item.
    let manager_token = register_scoped_user(
        &ctx,
        &format!("trace_manager_{}", suffix),
        json!([
            { "resource": "executions", "actions": ["read"] },
            { "resource": "enforcements", "actions": ["read"] },
            { "resource": "events", "actions": ["read"] },
            { "resource": "queue_items", "actions": ["read"] },
            { "resource": "queues", "actions": ["read", "update"] }
        ]),
    )
    .await
    .expect("manager user");

    let manager_response = ctx
        .get(
            &format!("/api/v1/traces/{}", private_trace),
            Some(&manager_token),
        )
        .await
        .expect("manager private trace report");
    assert_eq!(manager_response.status(), StatusCode::OK);
    let manager_body: serde_json::Value = manager_response.json().await.expect("manager body");
    assert_eq!(
        trace_queue_item_ids(&manager_body),
        vec![private_item.id],
        "queue manager should see the private queue item in the trace report"
    );

    let item_path = format!(
        "/api/v1/queues/{}/items/{}",
        private_queue.r#ref, private_item.id
    );
    for (team, status, visible_ids) in [
        ("ops", StatusCode::OK, vec![private_item.id]),
        ("other", StatusCode::FORBIDDEN, vec![]),
    ] {
        let login = format!("trace_{team}_{suffix}");
        let token = register_scoped_user(
            &ctx,
            &login,
            json!([
                {"resource":"queue_items", "actions":["read"], "constraints":{
                    "refs":[private_queue.r#ref], "attributes":{"team":"ops"}
                }}
            ]),
        )
        .await
        .expect("attribute-scoped reader");
        let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
            .await
            .expect("read identity")
            .expect("reader exists");
        IdentityRepository::update(
            &ctx.pool,
            identity.id,
            UpdateIdentityInput {
                attributes: Some(json!({"team": team})),
                ..Default::default()
            },
        )
        .await
        .expect("set reader attributes");
        attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
        ctx.get(&item_path, Some(&token))
            .await
            .expect("read queue item")
            .assert_status(status);
        let body = ctx
            .get(&format!("/api/v1/traces/{private_trace}"), Some(&token))
            .await
            .expect("read trace")
            .assert_status(StatusCode::OK)
            .json()
            .await
            .expect("trace body");
        assert_eq!(trace_queue_item_ids(&body), visible_ids);
    }
}

async fn create_trace_execution(
    ctx: &TestContext,
    action_ref: &str,
    trace_tag: &str,
) -> attune_common::models::Execution {
    ExecutionRepository::create(
        &ctx.pool,
        CreateExecutionInput {
            action: None,
            action_ref: action_ref.to_string(),
            config: None,
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Completed,
            result: None,
            timeout_seconds: None,
            trace_tag: Some(trace_tag.to_string()),
            workflow_task: None,
        },
    )
    .await
    .expect("create trace execution")
}

async fn create_trace_dispatch(
    ctx: &TestContext,
    queue: &attune_common::models::work_queue::WorkQueue,
    execution_id: i64,
) -> attune_common::models::work_queue::WorkQueueDispatch {
    WorkQueueDispatchRepository::create(
        &ctx.pool,
        CreateWorkQueueDispatchInput {
            id: None,
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            execution: execution_id,
            status: WorkQueueDispatchStatus::Dispatched,
            leased_item_count: 1,
        },
    )
    .await
    .expect("create trace dispatch")
}

fn trace_dispatch_ids(body: &serde_json::Value) -> Vec<i64> {
    body["data"]["queue_dispatches"]
        .as_array()
        .expect("queue_dispatches array")
        .iter()
        .map(|dispatch| dispatch["id"].as_i64().expect("dispatch id"))
        .collect()
}

fn trace_origins(body: &serde_json::Value) -> Vec<String> {
    body["data"]["origins"]
        .as_array()
        .expect("origins array")
        .iter()
        .map(|origin| origin.as_str().expect("origin string").to_string())
        .collect()
}

#[tokio::test]
async fn trace_report_enforces_per_queue_dispatch_visibility() {
    let ctx = TestContext::new()
        .await
        .expect("test context")
        .with_auth()
        .await
        .expect("auth context");

    let suffix = uuid::Uuid::new_v4().simple().to_string();

    let private_queue = create_queue_with_visibility(
        &ctx,
        &format!("trace_disp_priv_{}", suffix),
        "inbox",
        ActionReferenceVisibility::Private,
        Vec::new(),
    )
    .await;

    let trace_tag = format!("queue.exec.{}", suffix);
    let execution =
        create_trace_execution(&ctx, &private_queue.dispatch_action_ref, &trace_tag).await;
    let dispatch = create_trace_dispatch(&ctx, &private_queue, execution.id).await;

    // Viewer can load a trace report but lacks per-queue management access, so
    // the private-queue dispatch must be filtered out and the work-queue origin
    // must not be reported.
    let viewer_token = register_scoped_user(
        &ctx,
        &format!("trace_disp_viewer_{}", suffix),
        json!([
            { "resource": "executions", "actions": ["read"] },
            { "resource": "enforcements", "actions": ["read"] },
            { "resource": "events", "actions": ["read"] },
            { "resource": "queue_items", "actions": ["read"] }
        ]),
    )
    .await
    .expect("viewer user");

    let execution_only = register_scoped_user(
        &ctx,
        &format!("trace_exec_viewer_{suffix}"),
        json!([{ "resource": "executions", "actions": ["read"] }]),
    )
    .await
    .expect("execution-only reader");

    for token in [&viewer_token, &execution_only] {
        let response = ctx
            .get(&format!("/api/v1/traces/{trace_tag}"), Some(token))
            .await
            .expect("viewer trace report")
            .assert_status(StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("viewer body");
        assert_eq!(body["data"]["executions"][0]["id"], execution.id);
        assert!(trace_dispatch_ids(&body).is_empty());
        assert!(trace_queue_item_ids(&body).is_empty());
        assert!(trace_origins(&body).is_empty(), "origin is hidden");
    }

    let unknown_tag = format!("unknown.exec.{suffix}");
    create_trace_execution(&ctx, &private_queue.dispatch_action_ref, &unknown_tag).await;
    let unknown_body = ctx
        .get(
            &format!("/api/v1/traces/{unknown_tag}"),
            Some(&execution_only),
        )
        .await
        .expect("unattributed execution trace")
        .assert_status(StatusCode::OK)
        .json()
        .await
        .expect("unattributed trace body");
    assert!(trace_origins(&unknown_body).is_empty());

    let admin = register_queue_admin(&ctx).await;
    let manual: serde_json::Value = ctx
        .post(
            "/api/v1/executions/execute",
            json!({"action_ref":private_queue.dispatch_action_ref}),
            Some(&admin),
        )
        .await
        .expect("manual execution request")
        .assert_status(StatusCode::CREATED)
        .json()
        .await
        .expect("manual execution body");
    let manual_tag = manual["data"]["trace_tag"]
        .as_str()
        .expect("manual trace tag");
    ctx.flush_audit().await.expect("persist request provenance");
    let manual_body: serde_json::Value = ctx
        .get(
            &format!("/api/v1/traces/{manual_tag}"),
            Some(&execution_only),
        )
        .await
        .expect("manual trace report")
        .assert_status(StatusCode::OK)
        .json()
        .await
        .expect("manual trace body");
    assert_eq!(trace_origins(&manual_body), ["manual_execution"]);

    // The test owns this database clone. Make the provenance query fail
    // while leaving the execution available.
    sqlx::query("ALTER TABLE audit_event RENAME TO fixture_unavailable_trace_audit")
        .execute(&ctx.pool)
        .await
        .expect("make audit lookup unavailable");
    let response_without_audit = ctx
        .get(
            &format!("/api/v1/traces/{manual_tag}"),
            Some(&execution_only),
        )
        .await;
    sqlx::query("ALTER TABLE fixture_unavailable_trace_audit RENAME TO audit_event")
        .execute(&ctx.pool)
        .await
        .expect("restore audit table");
    let body_without_audit: serde_json::Value = response_without_audit
        .expect("trace without audit provenance")
        .assert_status(StatusCode::OK)
        .json()
        .await
        .expect("trace body without audit provenance");
    assert_eq!(
        body_without_audit["data"]["executions"],
        manual_body["data"]["executions"]
    );
    assert!(trace_origins(&body_without_audit).is_empty());

    let mut audit_lock = ctx
        .pool
        .begin()
        .await
        .expect("begin audit lock transaction");
    sqlx::query("LOCK TABLE audit_event IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *audit_lock)
        .await
        .expect("block the provenance query");
    let response_with_blocked_audit = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ctx.get(
            &format!("/api/v1/traces/{manual_tag}"),
            Some(&execution_only),
        ),
    )
    .await;
    audit_lock.rollback().await.expect("release audit lock");
    let blocked_audit_body: serde_json::Value = response_with_blocked_audit
        .expect("trace returns while audit storage is locked")
        .expect("trace response with blocked audit lookup")
        .assert_status(StatusCode::OK)
        .json()
        .await
        .expect("trace body with blocked audit lookup");
    assert_eq!(
        blocked_audit_body["data"]["executions"],
        manual_body["data"]["executions"]
    );
    assert!(trace_origins(&blocked_audit_body).is_empty());

    // A caller with queue management access on the private queue sees the dispatch.
    let manager_token = register_scoped_user(
        &ctx,
        &format!("trace_disp_manager_{}", suffix),
        json!([
            { "resource": "executions", "actions": ["read"] },
            { "resource": "enforcements", "actions": ["read"] },
            { "resource": "events", "actions": ["read"] },
            { "resource": "queue_items", "actions": ["read"] },
            { "resource": "queues", "actions": ["read", "update"] }
        ]),
    )
    .await
    .expect("manager user");

    let manager_response = ctx
        .get(
            &format!("/api/v1/traces/{}", trace_tag),
            Some(&manager_token),
        )
        .await
        .expect("manager trace report");
    assert_eq!(manager_response.status(), StatusCode::OK);
    let manager_body: serde_json::Value = manager_response.json().await.expect("manager body");
    assert_eq!(
        trace_dispatch_ids(&manager_body),
        vec![dispatch.id],
        "queue manager should see the private queue dispatch in the trace report"
    );
    assert!(
        trace_origins(&manager_body).contains(&"work_queue_item".to_string()),
        "work_queue_item origin should be reported when a queue dispatch is visible"
    );
}

#[path = "work_queue_api_tests/payload_editor.rs"]
mod payload_editor_tests;
