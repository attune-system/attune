use axum::http::StatusCode;
use helpers::*;
use serde_json::json;
use std::collections::BTreeMap;

use attune_common::{
    auth::jwt::STANDARD_EXECUTION_ACCESS_REF,
    models::{
        enums::{
            ArtifactClassification, ArtifactType, ArtifactVisibility, OwnerType,
            RetentionPolicyType,
        },
        ActionReferenceVisibility, WorkQueueBatchMode, WorkQueueItemStatus,
        WorkQueueUpdateStrategy,
    },
    repositories::{
        action::{ActionRepository, CreateActionInput},
        artifact::{ArtifactRepository, ArtifactVersionRepository, CreateArtifactInput},
        component_lifecycle::PackProjectionIds,
        executable_snapshot::ExecutableSnapshotRepository,
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        key::{CreateKeyInput, KeyRepository},
        runtime_authority::RuntimeAuthorityRepository,
        work_queue::{
            CreateWorkQueueInput, UpdateWorkQueueItemInput, WorkQueueItemRepository,
            WorkQueueRepository,
        },
        Create, FindByRef, Update,
    },
    runtime_authority::{InvocationBinding, InvocationPolicy, RuntimePolicy},
};

mod helpers;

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
                "display_name": format!("Scoped User {}", login),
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
            r#ref: format!("test.scoped_{}", uuid::Uuid::new_v4().simple()),
            pack: None,
            pack_ref: None,
            label: Some("Scoped Test Permission Set".to_string()),
            description: Some("Scoped test grants".to_string()),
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

async fn create_failed_workflow_log_outbox(ctx: &TestContext) -> Result<i64> {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let pack = create_test_pack(&ctx.pool, &format!("log_recovery_{}", &suffix[..8])).await?;
    let action_ref = format!("{}.workflow", pack.r#ref);
    let workflow_definition: i64 = sqlx::query_scalar(
        "INSERT INTO workflow_definition \
         (ref, pack, pack_ref, label, version, definition) \
         VALUES ($1, $2, $3, 'Log recovery', '1.0.0', '{}'::jsonb) RETURNING id",
    )
    .bind(&action_ref)
    .bind(pack.id)
    .bind(&pack.r#ref)
    .fetch_one(&ctx.pool)
    .await?;
    let execution: i64 = sqlx::query_scalar(
        "INSERT INTO execution (action_ref, status) VALUES ($1, 'running') RETURNING id",
    )
    .bind(&action_ref)
    .fetch_one(&ctx.pool)
    .await?;
    let workflow_execution: i64 = sqlx::query_scalar(
        "INSERT INTO workflow_execution (execution, workflow_def, task_graph, status) \
         VALUES ($1, $2, '{}'::jsonb, 'running') RETURNING id",
    )
    .bind(execution)
    .bind(workflow_definition)
    .fetch_one(&ctx.pool)
    .await?;
    let artifact = ArtifactRepository::create(
        &ctx.pool,
        CreateArtifactInput {
            r#ref: format!("{action_ref}.workflow.log"),
            scope: OwnerType::Action,
            owner: action_ref,
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Public,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: Some("Workflow log".to_string()),
            description: None,
            content_type: Some("text/plain".to_string()),
            data: None,
        },
    )
    .await?;
    let mut connection = ctx.pool.acquire().await?;
    ArtifactVersionRepository::create_workflow_log_pending(
        &mut connection,
        artifact.id,
        &artifact.r#ref,
        "text/plain".to_string(),
        execution,
        json!({ "log_state": "degraded" }),
    )
    .await?;
    Ok(sqlx::query_scalar(
        "INSERT INTO workflow_log_outbox \
         (workflow_execution, sequence, kind, payload, delivery_sequence, attempt_count, \
          failed_at, last_error, is_head) \
         VALUES ($1, 0, 'append', 'failed payload', 9, 7, NOW(), 'append:invalid_state', TRUE) \
         RETURNING id",
    )
    .bind(workflow_execution)
    .fetch_one(&ctx.pool)
    .await?)
}

#[tokio::test]
async fn workflow_log_retry_rejects_unauthenticated_requests() {
    let ctx = TestContext::new().await.expect("test context");
    let outbox_id = create_failed_workflow_log_outbox(&ctx)
        .await
        .expect("failed outbox fixture");

    let response = ctx
        .post(
            &format!("/api/v1/artifacts/workflow-log-outbox/{outbox_id}/retry"),
            json!({}),
            None,
        )
        .await
        .expect("retry request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn workflow_log_retry_requires_artifact_update_permission() {
    let ctx = TestContext::new().await.expect("test context");
    let token = register_scoped_user(
        &ctx,
        &format!("log_reader_{}", uuid::Uuid::new_v4().simple()),
        json!([{ "resource": "artifacts", "actions": ["read"] }]),
    )
    .await
    .expect("register reader");
    let outbox_id = create_failed_workflow_log_outbox(&ctx)
        .await
        .expect("failed outbox fixture");

    let response = ctx
        .post(
            &format!("/api/v1/artifacts/workflow-log-outbox/{outbox_id}/retry"),
            json!({}),
            Some(&token),
        )
        .await
        .expect("retry request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let still_failed: bool =
        sqlx::query_scalar("SELECT failed_at IS NOT NULL FROM workflow_log_outbox WHERE id = $1")
            .bind(outbox_id)
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
    assert!(still_failed);
}

#[tokio::test]
async fn workflow_log_retry_requeues_for_authorized_access_token() {
    let ctx = TestContext::new().await.expect("test context");
    let token = register_scoped_user(
        &ctx,
        &format!("log_operator_{}", uuid::Uuid::new_v4().simple()),
        json!([{ "resource": "artifacts", "actions": ["update"] }]),
    )
    .await
    .expect("register operator");
    let outbox_id = create_failed_workflow_log_outbox(&ctx)
        .await
        .expect("failed outbox fixture");

    let response = ctx
        .post(
            &format!("/api/v1/artifacts/workflow-log-outbox/{outbox_id}/retry"),
            json!({}),
            Some(&token),
        )
        .await
        .expect("retry request");
    assert_eq!(response.status(), StatusCode::OK);
    let recovered: (bool, Option<i64>, i32, Option<String>) = sqlx::query_as(
        "SELECT failed_at IS NULL, delivery_sequence, attempt_count, last_error \
         FROM workflow_log_outbox WHERE id = $1",
    )
    .bind(outbox_id)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(recovered, (true, None, 0, None));
}

async fn create_pack_with_action(
    ctx: &TestContext,
    pack_ref: &str,
    action_ref: &str,
) -> Result<(
    attune_common::models::Pack,
    attune_common::models::action::Action,
)> {
    let pack = create_test_pack(&ctx.pool, pack_ref).await?;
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
    .await?;
    activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            ..PackProjectionIds::default()
        },
    )
    .await?;

    // These are published targets: queue acceptance needs the same active
    // action invocation policy as ordinary execution, even with no API grants.
    let mut tx = ctx.pool.begin().await?;
    let owner = RuntimeAuthorityRepository::ensure_owner(&mut tx, pack.id).await?;
    let snapshot =
        ExecutableSnapshotRepository::resolve_for_action_ref(&mut *tx, &action.r#ref).await?;
    let policy = RuntimeAuthorityRepository::capture_policy(
        &mut tx,
        &RuntimePolicy {
            owner,
            release_id: snapshot.release.id,
            release_digest: snapshot.release.digest.clone(),
            concrete_targets: BTreeMap::new(),
            invocations: vec![InvocationPolicy {
                binding: InvocationBinding::Action {
                    action_ref: action.r#ref.clone(),
                },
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

    Ok((pack, action))
}

#[tokio::test]
async fn test_pack_scoped_key_permissions_enforce_owner_refs() {
    let ctx = TestContext::new()
        .await
        .expect("Failed to create test context");

    let token = register_scoped_user(
        &ctx,
        &format!("scoped_keys_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {
                "resource": "keys",
                "actions": ["read"],
                "constraints": {
                    "owner_types": ["pack"],
                    "owner_refs": ["python_example"]
                }
            }
        ]),
    )
    .await
    .expect("Failed to register scoped user");

    let allowed_pack = create_test_pack(&ctx.pool, "python_example")
        .await
        .expect("Failed to create allowed pack");
    let blocked_pack = create_test_pack(&ctx.pool, "other_pack")
        .await
        .expect("Failed to create blocked pack");

    KeyRepository::create(
        &ctx.pool,
        CreateKeyInput {
            local_ref: format!("key_{}", uuid::Uuid::new_v4().simple()),
            owner_type: OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(allowed_pack.id),
            owner_pack_ref: Some("python_example".to_string()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: "Python Example Key".to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: json!("allowed"),
        },
    )
    .await
    .expect("Failed to create scoped key");

    let blocked_key = KeyRepository::create(
        &ctx.pool,
        CreateKeyInput {
            local_ref: format!("key_{}", uuid::Uuid::new_v4().simple()),
            owner_type: OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(blocked_pack.id),
            owner_pack_ref: Some("other_pack".to_string()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: "Other Pack Key".to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: json!("blocked"),
        },
    )
    .await
    .expect("Failed to create blocked key");

    let allowed_list = ctx
        .get("/api/v1/keys", Some(&token))
        .await
        .expect("Failed to list keys");
    assert_eq!(allowed_list.status(), StatusCode::OK);
    let allowed_body: serde_json::Value = allowed_list.json().await.expect("Invalid key list");
    assert_eq!(
        allowed_body["items"]
            .as_array()
            .expect("expected items list")
            .len(),
        1
    );
    assert_eq!(allowed_body["items"][0]["owner_type"], "pack");

    let blocked_get = ctx
        .get(&format!("/api/v1/keys/{}", blocked_key.r#ref), Some(&token))
        .await
        .expect("Failed to fetch blocked key");
    assert_eq!(blocked_get.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_pack_scoped_artifact_permissions_enforce_owner_refs() {
    let ctx = TestContext::new()
        .await
        .expect("Failed to create test context");

    let token = register_scoped_user(
        &ctx,
        &format!("scoped_artifacts_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {
                "resource": "artifacts",
                "actions": ["read", "create"],
                "constraints": {
                    "owner_types": ["pack"],
                    "owner_refs": ["python_example"]
                }
            }
        ]),
    )
    .await
    .expect("Failed to register scoped user");

    let allowed_artifact = ArtifactRepository::create(
        &ctx.pool,
        CreateArtifactInput {
            r#ref: format!("python_example.allowed_{}", uuid::Uuid::new_v4().simple()),
            scope: OwnerType::Pack,
            owner: "python_example".to_string(),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: Some("Allowed Artifact".to_string()),
            description: None,
            content_type: Some("text/plain".to_string()),
            data: None,
        },
    )
    .await
    .expect("Failed to create allowed artifact");

    let blocked_artifact = ArtifactRepository::create(
        &ctx.pool,
        CreateArtifactInput {
            r#ref: format!("other_pack.blocked_{}", uuid::Uuid::new_v4().simple()),
            scope: OwnerType::Pack,
            owner: "other_pack".to_string(),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: Some("Blocked Artifact".to_string()),
            description: None,
            content_type: Some("text/plain".to_string()),
            data: None,
        },
    )
    .await
    .expect("Failed to create blocked artifact");

    let allowed_get = ctx
        .get(
            &format!("/api/v1/artifacts/{}", allowed_artifact.id),
            Some(&token),
        )
        .await
        .expect("Failed to fetch allowed artifact");
    assert_eq!(allowed_get.status(), StatusCode::OK);

    let blocked_get = ctx
        .get(
            &format!("/api/v1/artifacts/{}", blocked_artifact.id),
            Some(&token),
        )
        .await
        .expect("Failed to fetch blocked artifact");
    assert_eq!(blocked_get.status(), StatusCode::NOT_FOUND);

    let create_allowed = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("python_example.created_{}", uuid::Uuid::new_v4().simple()),
                "scope": "pack",
                "owner": "python_example",
                "type": "file_text",
                "name": "Created Artifact"
            }),
            Some(&token),
        )
        .await
        .expect("Failed to create allowed artifact");
    assert_eq!(create_allowed.status(), StatusCode::CREATED);

    let create_blocked = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("other_pack.created_{}", uuid::Uuid::new_v4().simple()),
                "scope": "pack",
                "owner": "other_pack",
                "type": "file_text",
                "name": "Blocked Artifact"
            }),
            Some(&token),
        )
        .await
        .expect("Failed to create blocked artifact");
    assert_eq!(create_blocked.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_queue_admin_like_crud_and_pending_item_guards() {
    let ctx = TestContext::new()
        .await
        .expect("Failed to create test context");

    let pack_ref = format!("queue_admin_pack_{}", uuid::Uuid::new_v4().simple());
    let (_pack, action) = create_pack_with_action(&ctx, &pack_ref, &format!("{pack_ref}.dispatch"))
        .await
        .expect("Failed to create queue fixture");

    let token = register_scoped_user(
        &ctx,
        &format!("queue_admin_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {
                "resource": "queues",
                "actions": ["read", "create", "update", "delete"]
            }
        ]),
    )
    .await
    .expect("Failed to register queue admin user");

    let queue_ref = format!("adhoc_queue_{}", uuid::Uuid::new_v4().simple());
    let create_queue = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": queue_ref,
                "label": "Adhoc Queue",
                "dispatch_action_ref": action.r#ref,
                "allow_pending_update": true,
                "update_strategy": "merge_patch",
                "batch_mode": "single"
            }),
            Some(&token),
        )
        .await
        .expect("Failed to create adhoc queue");
    assert_eq!(create_queue.status(), StatusCode::CREATED);

    // Queue CRUD does not grant permission to invoke its published target.
    // Reusing this item key below also verifies rejection leaves no pending item.
    let denied = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({"item_key": "order-123", "payload": {"state": "queued"}}),
            Some(&token),
        )
        .await
        .expect("Queue-only enqueue request");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let token = register_scoped_user(
        &ctx,
        &format!("queue_executor_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {"resource": "queues", "actions": ["read", "create", "update", "delete"]},
            {"resource": "actions", "actions": ["execute"], "constraints": {"refs": [action.r#ref]}}
        ]),
    )
    .await
    .expect("Failed to register authorized queue invoker");

    let enqueue = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "order-123",
                "payload": {"state": "queued"},
                "metadata": {"source": "api"}
            }),
            Some(&token),
        )
        .await
        .expect("Failed to enqueue queue item");
    let enqueue_status = enqueue.status();
    let enqueue_body: serde_json::Value = enqueue.json().await.expect("Invalid enqueue response");
    assert_eq!(enqueue_status, StatusCode::CREATED, "{enqueue_body}");
    let item_id = enqueue_body["data"]["id"]
        .as_i64()
        .expect("Missing queue item id");

    let enqueue_merge = ctx
        .post(
            &format!("/api/v1/queues/{}/items", queue_ref),
            json!({
                "item_key": "order-123",
                "payload": {"extra": true},
                "metadata": {"attempt": 2}
            }),
            Some(&token),
        )
        .await
        .expect("Failed to merge queue item");
    assert_eq!(enqueue_merge.status(), StatusCode::OK);

    let update_item = ctx
        .put(
            &format!("/api/v1/queues/{}/items/{}", queue_ref, item_id),
            json!({
                "priority": 9,
                "metadata": {"attempt": 3}
            }),
            Some(&token),
        )
        .await
        .expect("Failed to update pending queue item");
    assert_eq!(update_item.status(), StatusCode::OK);

    let list_items = ctx
        .get(&format!("/api/v1/queues/{}/items", queue_ref), Some(&token))
        .await
        .expect("Failed to list queue items");
    assert_eq!(list_items.status(), StatusCode::OK);
    let list_body: serde_json::Value = list_items.json().await.expect("Invalid queue item list");
    assert_eq!(
        list_body["items"]
            .as_array()
            .expect("Expected items array")
            .len(),
        1
    );
    assert_eq!(list_body["items"][0]["payload"]["state"], "queued");
    assert_eq!(list_body["items"][0]["payload"]["extra"], true);
    assert_eq!(list_body["items"][0]["priority"], 9);

    let queue = WorkQueueRepository::find_by_ref(&ctx.pool, &queue_ref)
        .await
        .expect("Failed to load queue")
        .expect("Queue should exist");
    let item = WorkQueueItemRepository::find_by_queue_and_id(&ctx.pool, queue.id, item_id)
        .await
        .expect("Failed to load queue item")
        .expect("Queue item should exist");
    WorkQueueItemRepository::update(
        &ctx.pool,
        item.id,
        UpdateWorkQueueItemInput {
            status: Some(WorkQueueItemStatus::Completed),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to force queue item to completed");

    let blocked_update = ctx
        .put(
            &format!("/api/v1/queues/{}/items/{}", queue_ref, item_id),
            json!({"priority": 5}),
            Some(&token),
        )
        .await
        .expect("Failed to call blocked queue item update");
    assert_eq!(blocked_update.status(), StatusCode::CONFLICT);

    let blocked_delete = ctx
        .delete(
            &format!("/api/v1/queues/{}/items/{}", queue_ref, item_id),
            Some(&token),
        )
        .await
        .expect("Failed to call blocked queue item delete");
    assert_eq!(blocked_delete.status(), StatusCode::CONFLICT);

    let delete_queue = ctx
        .delete(&format!("/api/v1/queues/{}", queue_ref), Some(&token))
        .await
        .expect("Failed to delete adhoc queue");
    assert_eq!(delete_queue.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_pack_scoped_queue_permissions_cover_definitions_and_items() {
    let ctx = TestContext::new()
        .await
        .expect("Failed to create test context");

    let (allowed_pack, allowed_action) =
        create_pack_with_action(&ctx, "python_example", "python_example.dispatch_queue")
            .await
            .expect("Failed to create allowed queue fixture");
    let (blocked_pack, blocked_action) =
        create_pack_with_action(&ctx, "other_pack", "other_pack.dispatch_queue")
            .await
            .expect("Failed to create blocked queue fixture");

    let blocked_queue = WorkQueueRepository::create(
        &ctx.pool,
        CreateWorkQueueInput {
            r#ref: "other_pack.blocked_queue".to_string(),
            pack: Some(blocked_pack.id),
            pack_ref: Some(blocked_pack.r#ref.clone()),
            is_adhoc: false,
            label: "Blocked Queue".to_string(),
            description: None,
            enabled: true,
            accepting_new_items: true,
            dispatch_action: Some(blocked_action.id),
            dispatch_action_ref: blocked_action.r#ref.clone(),
            default_priority: 0,
            allow_pending_update: true,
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
    .expect("Failed to create blocked queue");

    let token = register_scoped_user(
        &ctx,
        &format!("queue_scoped_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {
                "resource": "queues",
                "actions": ["read", "create", "update", "delete"],
                "constraints": {
                    "pack_refs": [allowed_pack.r#ref]
                }
            }
        ]),
    )
    .await
    .expect("Failed to register queue scoped user");

    let create_allowed = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": "python_example.scoped_queue",
                "pack_ref": allowed_pack.r#ref,
                "label": "Scoped Queue",
                "dispatch_action_ref": allowed_action.r#ref,
                "allow_pending_update": true,
                "update_strategy": "replace"
            }),
            Some(&token),
        )
        .await
        .expect("Failed to create allowed scoped queue");
    assert_eq!(create_allowed.status(), StatusCode::CREATED);

    let create_blocked = ctx
        .post(
            "/api/v1/queues",
            json!({
                "ref": "other_pack.denied_queue",
                "pack_ref": blocked_pack.r#ref,
                "label": "Denied Queue",
                "dispatch_action_ref": blocked_action.r#ref
            }),
            Some(&token),
        )
        .await
        .expect("Failed to create blocked scoped queue");
    assert_eq!(create_blocked.status(), StatusCode::FORBIDDEN);

    let list_allowed = ctx
        .get(
            &format!("/api/v1/packs/{}/queues", allowed_pack.r#ref),
            Some(&token),
        )
        .await
        .expect("Failed to list allowed pack queues");
    assert_eq!(list_allowed.status(), StatusCode::OK);
    let list_allowed_body: serde_json::Value = list_allowed
        .json()
        .await
        .expect("Invalid allowed queue list");
    assert!(list_allowed_body["items"]
        .as_array()
        .expect("Expected queue items")
        .iter()
        .any(|queue| queue["ref"] == "python_example.scoped_queue"));

    let get_allowed = ctx
        .get("/api/v1/queues/python_example.scoped_queue", Some(&token))
        .await
        .expect("Failed to get allowed queue");
    assert_eq!(get_allowed.status(), StatusCode::OK);

    let get_blocked = ctx
        .get(
            &format!("/api/v1/queues/{}", blocked_queue.r#ref),
            Some(&token),
        )
        .await
        .expect("Failed to get blocked queue");
    assert_eq!(get_blocked.status(), StatusCode::NOT_FOUND);

    let denied = ctx
        .post(
            "/api/v1/queues/python_example.scoped_queue/items",
            json!({"item_key": "job-1", "payload": {"hello": "world"}}),
            Some(&token),
        )
        .await
        .expect("Scoped queue-only enqueue request");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let token = register_scoped_user(
        &ctx,
        &format!("queue_scoped_executor_{}", uuid::Uuid::new_v4().simple()),
        json!([
            {"resource": "queues", "actions": ["read", "create", "update", "delete"],
             "constraints": {"pack_refs": [allowed_pack.r#ref]}},
            {"resource": "actions", "actions": ["execute"],
             "constraints": {"refs": [allowed_action.r#ref]}}
        ]),
    )
    .await
    .expect("Failed to register scoped queue invoker");

    let enqueue_allowed = ctx
        .post(
            "/api/v1/queues/python_example.scoped_queue/items",
            json!({
                "item_key": "job-1",
                "payload": {"hello": "world"}
            }),
            Some(&token),
        )
        .await
        .expect("Failed to enqueue allowed queue item");
    let enqueue_allowed_status = enqueue_allowed.status();
    let enqueue_allowed_body: serde_json::Value = enqueue_allowed
        .json()
        .await
        .expect("Invalid allowed enqueue body");
    assert_eq!(
        enqueue_allowed_status,
        StatusCode::CREATED,
        "{enqueue_allowed_body}"
    );
    let item_id = enqueue_allowed_body["data"]["id"]
        .as_i64()
        .expect("Missing item id");

    let update_allowed = ctx
        .put(
            &format!(
                "/api/v1/queues/python_example.scoped_queue/items/{}",
                item_id
            ),
            json!({"priority": 11}),
            Some(&token),
        )
        .await
        .expect("Failed to update allowed queue item");
    assert_eq!(update_allowed.status(), StatusCode::OK);

    let delete_allowed = ctx
        .delete(
            &format!(
                "/api/v1/queues/python_example.scoped_queue/items/{}",
                item_id
            ),
            Some(&token),
        )
        .await
        .expect("Failed to delete allowed queue item");
    assert_eq!(delete_allowed.status(), StatusCode::OK);

    let enqueue_blocked = ctx
        .post(
            &format!("/api/v1/queues/{}/items", blocked_queue.r#ref),
            json!({"payload": {"blocked": true}}),
            Some(&token),
        )
        .await
        .expect("Failed to enqueue blocked queue item");
    assert_eq!(enqueue_blocked.status(), StatusCode::FORBIDDEN);
}

// ============================================================================
// Artifact visibility × scope authorization tests
// ============================================================================

mod artifact_authz_tests {
    use super::*;
    use attune_common::auth::jwt::{generate_execution_token, JwtConfig};
    use attune_common::repositories::FindById;

    #[tokio::test]
    async fn identity_uses_multipart_file_publication() -> helpers::Result<()> {
        use attune_common::repositories::{ArtifactVersionRepository, FindByRef};
        use futures::FutureExt;
        use tower::ServiceExt;
        let ctx = TestContext::new().await?;
        let outcome = std::panic::AssertUnwindSafe(async {
            let token = register_scoped_user(
                &ctx,
                "identity_file_fixture",
                json!([{"resource":"artifacts","actions":["read","create","update"],
                    "constraints":{"refs":["identity_file_fixture","unallocated_identity_fixture"]}}]),
            ).await?;
            let artifact = create_artifact_row(
                &ctx, "identity_file_fixture", OwnerType::System, "system", ArtifactVisibility::Private,
            ).await;
            let path = format!("/api/v1/artifacts/{}", artifact.id);
            for route in [
                format!("{path}/versions/file"),
                "/api/v1/artifacts/ref/unallocated_identity_fixture/versions/file".into(),
            ] {
                for request in [json!({"type":"file_text"}), json!({"type":"file_text", "execution": 1})] {
                    assert_eq!(ctx.post(&route, request, Some(&token))
                        .await?.status(), StatusCode::BAD_REQUEST);
                }
            }
            assert!(ArtifactRepository::find_by_ref(&ctx.pool, "unallocated_identity_fixture")
                .await?.is_none());
            assert!(ArtifactVersionRepository::find_latest(&ctx.pool, artifact.id).await?.is_none());
            let app = attune_api::server::Server::new(ctx.state.clone()).router();
            let response = app.oneshot(axum::http::Request::post(format!("{path}/versions/upload"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "multipart/form-data; boundary=fixture")
                .body(axum::body::Body::from(concat!(
                    "--fixture\r\n",
                    "Content-Disposition: form-data; name=\"file\"; filename=\"fixture.txt\"\r\n",
                    "Content-Type: text/plain\r\n\r\n",
                    "identity fixture bytes\r\n--fixture--\r\n",
                )))?).await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let version = ArtifactVersionRepository::find_latest(&ctx.pool, artifact.id).await?.unwrap();
            assert_eq!(version.body_state, Some(attune_common::models::ArtifactBodyState::Ready));
            for download in [
                format!("{path}/download"),
                format!("{path}/versions/{}/download", version.version),
            ] {
                let content = ctx.get(&download, Some(&token)).await?;
                assert_eq!(content.status(), StatusCode::OK);
                assert_eq!(content.headers()["cache-control"], "private, no-store");
                assert_eq!(content.bytes().await?.as_slice(), b"identity fixture bytes");
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        }).catch_unwind().await;
        let cleanup = ctx.cleanup().await;
        if let Err(error) = &cleanup {
            eprintln!("Multipart artifact fixture cleanup failed: {error}");
        }
        match outcome {
            Ok(result) => result.and(cleanup),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    fn jwt_config() -> JwtConfig {
        JwtConfig {
            secret: "test-secret-for-testing-only-not-secure".to_string(),
            access_token_expiration: 300,
            refresh_token_expiration: 3600,
        }
    }

    async fn create_artifact_row(
        ctx: &TestContext,
        ref_str: &str,
        scope: OwnerType,
        owner: &str,
        visibility: ArtifactVisibility,
    ) -> attune_common::models::Artifact {
        ArtifactRepository::create(
            &ctx.pool,
            CreateArtifactInput {
                r#ref: ref_str.to_string(),
                scope,
                owner: owner.to_string(),
                r#type: ArtifactType::FileText,
                visibility,
                classification: ArtifactClassification::General,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 5,
                name: Some("test artifact".to_string()),
                description: None,
                content_type: Some("text/plain".to_string()),
                data: None,
            },
        )
        .await
        .expect("create artifact")
    }

    #[tokio::test]
    async fn empty_constraints_do_not_authorize_private_artifact_operations() -> helpers::Result<()>
    {
        let ctx = TestContext::new().await?;
        let token = register_scoped_user(
            &ctx,
            "artifact_unscoped",
            json!([
                {"resource":"artifacts","actions":["read","create","update","delete"],"constraints":{}},
                {"resource":"artifacts","actions":["read","update"],"constraints":{"owner":"any","attributes":{}}}
            ]),
        )
        .await?;
        let artifact = create_artifact_row(
            &ctx,
            "private_fixture",
            OwnerType::System,
            "system",
            ArtifactVisibility::Private,
        )
        .await;
        let path = format!("/api/v1/artifacts/{}", artifact.id);
        assert_eq!(
            ctx.get(&path, Some(&token)).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ctx.put(
                &path,
                json!({"name":{"op":"set","value":"updated"}}),
                Some(&token),
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            ctx.post(
                "/api/v1/artifacts",
                json!({"ref":"private_create","type":"progress","scope":"system","owner":"system","visibility":"private"}),
                Some(&token),
            ).await?.status(),
            StatusCode::FORBIDDEN
        );
        let page: serde_json::Value = ctx
            .get("/api/v1/artifacts", Some(&token))
            .await?
            .json()
            .await?;
        assert!(!page["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == artifact.id));
        ctx.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn artifact_update_only_responses_omit_payload_and_existing_description(
    ) -> helpers::Result<()> {
        use futures::FutureExt;

        let ctx = TestContext::new().await?;
        let outcome = std::panic::AssertUnwindSafe(async {
        let artifact = ArtifactRepository::create(
            &ctx.pool,
            CreateArtifactInput {
                r#ref: "write_only_progress".into(),
                scope: OwnerType::System,
                owner: "system".into(),
                r#type: ArtifactType::Progress,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::General,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 5,
                name: None,
                description: Some("private description".into()),
                content_type: Some("application/json".into()),
                data: Some(json!(["retained entry"])),
            },
        )
        .await?;
        assert!(ArtifactRepository::update_size_bytes(&ctx.pool, artifact.id, 37).await?);
        let token = register_scoped_user(
            &ctx,
            "artifact_writer",
            json!([{"resource":"artifacts","actions":["update"],"constraints":{"refs":[artifact.r#ref]}}]),
        ).await?;
        let path = format!("/api/v1/artifacts/{}", artifact.id);
        assert_eq!(
            ctx.get(&path, Some(&token)).await?.status(),
            StatusCode::NOT_FOUND
        );
        let update = ctx
            .put(
                &path,
                json!({"name":{"op":"set","value":"updated"}}),
                Some(&token),
            )
            .await?;
        let append = ctx
            .post(
                &format!("{path}/progress"),
                json!({"entry":"new entry"}),
                Some(&token),
            )
            .await?;
        let stored = ArtifactRepository::find_by_id(&ctx.pool, artifact.id)
            .await?
            .unwrap();
        assert_eq!(stored.data, Some(json!(["retained entry", "new entry"])));
        let replace = ctx
            .put(
                &format!("{path}/data"),
                json!({"data":["replacement"]}),
                Some(&token),
            )
            .await?;
        for response in [update, append, replace] {
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value = response.json().await?;
            assert_eq!(body["data"]["id"], artifact.id);
            for field in ["data", "description", "content_type", "size_bytes"] {
                assert!(
                    body["data"].get(field).is_none(),
                    "response exposed {field}"
                );
            }
        }
            Ok::<(), Box<dyn std::error::Error>>(())
        }).catch_unwind().await;
        let cleanup = ctx.cleanup().await;
        if let Err(error) = &cleanup {
            eprintln!("Artifact redaction fixture cleanup failed: {error}");
        }
        match outcome {
            Ok(result) => result.and(cleanup),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[tokio::test]
    async fn worker_artifact_credentials_require_a_scoped_delivery_operation() -> helpers::Result<()>
    {
        use attune_common::repositories::artifact::ArtifactVersionRepository;
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let ctx = TestContext::new().await?;
        let artifact = create_artifact_row(
            &ctx,
            "worker_scope_fixture",
            OwnerType::System,
            "system",
            ArtifactVisibility::Private,
        )
        .await;
        let version = ArtifactVersionRepository::create_file_backed(
            &ctx.pool,
            artifact.id,
            &artifact.r#ref,
            "text/plain".into(),
            None,
            None,
            None,
        )
        .await?;
        let file_path = version.file_path.as_deref().unwrap();
        let path = std::path::Path::new(&ctx.state.config.artifacts_dir).join(file_path);
        tokio::fs::create_dir_all(path.parent().unwrap()).await?;
        tokio::fs::write(&path, b"owned fixture").await?;
        let token = attune_common::auth::jwt::generate_worker_token(
            1,
            "42",
            &ctx.state.jwt_config,
            Some(120),
        )?;
        assert_eq!(
            ctx.get(&format!("/api/v1/artifacts/{}", artifact.id), Some(&token))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ctx.put(
                &format!("/api/v1/artifacts/{}", artifact.id),
                json!({"name":{"op":"set","value":"other"}}),
                Some(&token)
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
        let app = attune_api::server::Server::new(ctx.state.clone()).router();
        for (method, uri) in [
            ("GET", format!("/api/v1/internal/files/{file_path}")),
            ("HEAD", format!("/api/v1/internal/files/{file_path}")),
            ("PUT", format!("/api/v1/internal/files/{file_path}")),
            (
                "PUT",
                "/api/v1/internal/files/worker-fixture/unallocated.txt".into(),
            ),
            (
                "POST",
                format!("/api/v1/artifacts/{}/versions/upload", artifact.id),
            ),
            (
                "POST",
                format!("/api/v1/artifacts/ref/{}/versions/upload", artifact.r#ref),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "multipart/form-data; boundary=fixture")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method}");
        }
        assert_eq!(tokio::fs::read(path).await?, b"owned fixture");
        ctx.cleanup().await?;
        Ok(())
    }

    /// Public artifacts are readable by any authenticated user with `artifacts:read`.
    #[tokio::test]
    async fn public_artifact_readable_by_any_user_with_artifacts_read() {
        let ctx = TestContext::new().await.expect("test ctx");
        let token = register_scoped_user(
            &ctx,
            &format!("public_reader_{}", uuid::Uuid::new_v4().simple()),
            json!([
                { "resource": "artifacts", "actions": ["read"] }
            ]),
        )
        .await
        .expect("register user");

        let art = create_artifact_row(
            &ctx,
            &format!("some_pack.public_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "some_pack",
            ArtifactVisibility::Public,
        )
        .await;

        let resp = ctx
            .get(&format!("/api/v1/artifacts/{}", art.id), Some(&token))
            .await
            .expect("fetch");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Private + scope=identity: only the owning identity may read.
    #[tokio::test]
    async fn private_identity_scoped_artifact_owner_can_read_other_cannot() {
        let ctx = TestContext::new().await.expect("test ctx");

        // Register two users, both with broad artifacts:read.
        let owner_login = format!("owner_{}", uuid::Uuid::new_v4().simple());
        let owner_token = register_scoped_user(
            &ctx,
            &owner_login,
            json!([{ "resource": "artifacts", "actions": ["read"] }]),
        )
        .await
        .expect("register owner");
        let owner_identity = IdentityRepository::find_by_login(&ctx.pool, &owner_login)
            .await
            .expect("lookup")
            .expect("owner identity");

        let other_token = register_scoped_user(
            &ctx,
            &format!("other_{}", uuid::Uuid::new_v4().simple()),
            json!([{ "resource": "artifacts", "actions": ["read"] }]),
        )
        .await
        .expect("register other");

        let art = create_artifact_row(
            &ctx,
            &format!("identity_artifact_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Identity,
            &owner_identity.id.to_string(),
            ArtifactVisibility::Private,
        )
        .await;

        let owner_resp = ctx
            .get(&format!("/api/v1/artifacts/{}", art.id), Some(&owner_token))
            .await
            .expect("owner fetch");
        assert_eq!(owner_resp.status(), StatusCode::OK);

        let other_resp = ctx
            .get(&format!("/api/v1/artifacts/{}", art.id), Some(&other_token))
            .await
            .expect("other fetch");
        assert_eq!(other_resp.status(), StatusCode::NOT_FOUND);
    }

    /// Private + scope=action: derive pack from `<pack>.<action>`, require packs:read.
    #[tokio::test]
    async fn private_action_scoped_artifact_uses_derived_pack_for_authz() {
        let ctx = TestContext::new().await.expect("test ctx");

        // User has packs:read on `python_example`, but no artifacts:* grant.
        let token = register_scoped_user(
            &ctx,
            &format!("pack_reader_{}", uuid::Uuid::new_v4().simple()),
            json!([
                {
                    "resource": "packs",
                    "actions": ["read"],
                    "constraints": { "pack_refs": ["python_example"] }
                }
            ]),
        )
        .await
        .expect("register user");

        let art_allowed = create_artifact_row(
            &ctx,
            &format!(
                "python_example.deploy_log_{}",
                uuid::Uuid::new_v4().simple()
            ),
            OwnerType::Action,
            "python_example.deploy",
            ArtifactVisibility::Private,
        )
        .await;
        let art_blocked = create_artifact_row(
            &ctx,
            &format!("other_pack.deploy_log_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Action,
            "other_pack.deploy",
            ArtifactVisibility::Private,
        )
        .await;

        let ok = ctx
            .get(
                &format!("/api/v1/artifacts/{}", art_allowed.id),
                Some(&token),
            )
            .await
            .expect("fetch allowed");
        assert_eq!(ok.status(), StatusCode::OK);

        let denied = ctx
            .get(
                &format!("/api/v1/artifacts/{}", art_blocked.id),
                Some(&token),
            )
            .await
            .expect("fetch blocked");
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    }

    /// Private + scope=sensor: same pack-derivation rule as scope=action.
    #[tokio::test]
    async fn private_sensor_scoped_artifact_uses_derived_pack_for_authz() {
        let ctx = TestContext::new().await.expect("test ctx");
        let token = register_scoped_user(
            &ctx,
            &format!("sensor_reader_{}", uuid::Uuid::new_v4().simple()),
            json!([
                {
                    "resource": "packs",
                    "actions": ["read"],
                    "constraints": { "pack_refs": ["sensor_pack"] }
                }
            ]),
        )
        .await
        .expect("register user");

        let allowed = create_artifact_row(
            &ctx,
            &format!("sensor_pack.heartbeat_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Sensor,
            "sensor_pack.heartbeat",
            ArtifactVisibility::Private,
        )
        .await;
        let blocked = create_artifact_row(
            &ctx,
            &format!("foreign.heartbeat_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Sensor,
            "foreign.heartbeat",
            ArtifactVisibility::Private,
        )
        .await;

        let ok = ctx
            .get(&format!("/api/v1/artifacts/{}", allowed.id), Some(&token))
            .await
            .expect("ok");
        assert_eq!(ok.status(), StatusCode::OK);
        let denied = ctx
            .get(&format!("/api/v1/artifacts/{}", blocked.id), Some(&token))
            .await
            .expect("denied");
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    }

    /// List endpoint hides private artifacts the user cannot access.
    #[tokio::test]
    async fn list_endpoint_filters_private_artifacts_user_cannot_read() {
        let ctx = TestContext::new().await.expect("test ctx");
        let token = register_scoped_user(
            &ctx,
            &format!("listing_user_{}", uuid::Uuid::new_v4().simple()),
            json!([
                { "resource": "artifacts", "actions": ["read"] },
                {
                    "resource": "packs",
                    "actions": ["read"],
                    "constraints": { "pack_refs": ["mine"] }
                }
            ]),
        )
        .await
        .expect("register user");

        // Public artifact in some pack — should be visible.
        let public_art = create_artifact_row(
            &ctx,
            &format!("mine.public_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "mine",
            ArtifactVisibility::Public,
        )
        .await;
        // Private artifact in user's pack — visible via packs:read.
        let private_mine = create_artifact_row(
            &ctx,
            &format!("mine.private_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "mine",
            ArtifactVisibility::Private,
        )
        .await;
        // Private artifact in foreign pack — must be hidden.
        let private_foreign = create_artifact_row(
            &ctx,
            &format!("yours.private_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "yours",
            ArtifactVisibility::Private,
        )
        .await;

        let resp = ctx
            .get("/api/v1/artifacts?per_page=100", Some(&token))
            .await
            .expect("list");
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.expect("json");
        let ids: Vec<i64> = body["items"]
            .as_array()
            .expect("items array")
            .iter()
            .map(|v| v["id"].as_i64().expect("id"))
            .collect();
        assert!(ids.contains(&public_art.id));
        assert!(ids.contains(&private_mine.id));
        assert!(!ids.contains(&private_foreign.id));
    }

    /// Execution token from pack X cannot mutate artifact owned by pack Y.
    #[tokio::test]
    async fn execution_token_cannot_cross_pack_mutate_artifact() {
        let ctx = TestContext::new().await.expect("test ctx");

        // Register an identity to embed in the execution token.
        let login = format!("exec_user_{}", uuid::Uuid::new_v4().simple());
        let _access_token = register_scoped_user(
            &ctx,
            &login,
            json!([{ "resource": "artifacts", "actions": ["read", "update", "create"] }]),
        )
        .await
        .expect("register user");
        let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
            .await
            .expect("lookup")
            .expect("identity");

        // Standard carries the admitted action/pack scope, including writes.
        let exec_token = helpers::delegated_source::token(
            &ctx,
            identity.id,
            &[STANDARD_EXECUTION_ACCESS_REF.to_string()],
        )
        .await
        .expect("admit source");
        let claims =
            attune_common::auth::jwt::validate_token(&exec_token, &jwt_config()).expect("claims");
        let source_pack = claims.metadata.as_ref().unwrap()["action_ref"]
            .as_str()
            .unwrap()
            .split_once('.')
            .unwrap()
            .0;

        // Create a private artifact owned by a *different* pack.
        let art = create_artifact_row(
            &ctx,
            &format!("pack_y.build_log_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "pack_y",
            ArtifactVisibility::Private,
        )
        .await;

        // Cross-pack progress append must be refused.
        let resp = ctx
            .post(
                &format!("/api/v1/artifacts/{}/progress", art.id),
                json!({ "entry": { "msg": "hi" } }),
                Some(&exec_token),
            )
            .await
            .expect("append");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Cross-pack create must be refused too.
        let create_resp = ctx
            .post(
                "/api/v1/artifacts",
                json!({
                    "ref": format!("pack_y.created_{}", uuid::Uuid::new_v4().simple()),
                    "scope": "pack",
                    "owner": "pack_y",
                    "type": "file_text",
                    "name": "x"
                }),
                Some(&exec_token),
            )
            .await
            .expect("create cross-pack");
        assert_eq!(create_resp.status(), StatusCode::FORBIDDEN);

        // Same-pack create succeeds.
        let same_pack_resp = ctx
            .post(
                "/api/v1/artifacts",
                json!({
                    "ref": format!("{source_pack}.created_{}", uuid::Uuid::new_v4().simple()),
                    "scope": "pack",
                    "owner": source_pack,
                    "type": "file_text",
                    "name": "x"
                }),
                Some(&exec_token),
            )
            .await
            .expect("create same-pack");
        assert_eq!(same_pack_resp.status(), StatusCode::CREATED);
    }

    /// An action-scoped artifact whose owner ref lacks a `.` separator
    /// (e.g. `"action"` rather than `"<pack>.<action>"`) is malformed and
    /// must not be silently treated as having pack `"action"`. The cross-pack
    /// guard refuses rather than letting an execution token mutate it via a
    /// fake derived pack.
    #[tokio::test]
    async fn dotless_action_owner_is_treated_as_malformed_and_refused() {
        let ctx = TestContext::new().await.expect("test ctx");

        // Register an identity for the execution token.
        let login = format!("dotless_user_{}", uuid::Uuid::new_v4().simple());
        let _access = register_scoped_user(
            &ctx,
            &login,
            json!([{ "resource": "artifacts", "actions": ["read", "update", "create"] }]),
        )
        .await
        .expect("register user");
        let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
            .await
            .expect("lookup")
            .expect("identity");

        let exec_token = helpers::delegated_source::token(
            &ctx,
            identity.id,
            &[STANDARD_EXECUTION_ACCESS_REF.to_string()],
        )
        .await
        .expect("admit source");

        // Create a private action-scoped artifact with a malformed (dotless)
        // owner ref. `derive_pack_ref` must return `None` for this owner;
        // the cross-pack guard must refuse the mutation.
        let art = create_artifact_row(
            &ctx,
            &format!("malformed_owner_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Action,
            "action",
            ArtifactVisibility::Private,
        )
        .await;

        let resp = ctx
            .post(
                &format!("/api/v1/artifacts/{}/progress", art.id),
                json!({ "entry": { "msg": "hi" } }),
                Some(&exec_token),
            )
            .await
            .expect("append");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// An execution token with an empty `action_ref` cannot derive a token
    /// pack; cross-pack writes against pack-derivable artifacts must be
    /// rejected at authentication with 401 before artifact authorization.
    #[tokio::test]
    async fn execution_token_with_empty_action_ref_is_refused() {
        let ctx = TestContext::new().await.expect("test ctx");

        let login = format!("empty_ref_user_{}", uuid::Uuid::new_v4().simple());
        let _access = register_scoped_user(
            &ctx,
            &login,
            json!([{ "resource": "artifacts", "actions": ["read", "update", "create"] }]),
        )
        .await
        .expect("register user");
        let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
            .await
            .expect("lookup")
            .expect("identity");

        // Malformed: action_ref is the empty string.
        let exec_token = generate_execution_token(identity.id, 99999, "", &jwt_config(), Some(300))
            .expect("mint exec token");

        // Pack-scoped artifact in some pack.
        let art = create_artifact_row(
            &ctx,
            &format!("pack_z.log_{}", uuid::Uuid::new_v4().simple()),
            OwnerType::Pack,
            "pack_z",
            ArtifactVisibility::Private,
        )
        .await;

        let resp = ctx
            .post(
                &format!("/api/v1/artifacts/{}/progress", art.id),
                json!({ "entry": { "msg": "hi" } }),
                Some(&exec_token),
            )
            .await
            .expect("append");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Same for create against a pack-scoped target.
        let create_resp = ctx
            .post(
                "/api/v1/artifacts",
                json!({
                    "ref": format!("pack_z.created_{}", uuid::Uuid::new_v4().simple()),
                    "scope": "pack",
                    "owner": "pack_z",
                    "type": "file_text",
                    "name": "x"
                }),
                Some(&exec_token),
            )
            .await
            .expect("create");
        assert_eq!(create_resp.status(), StatusCode::UNAUTHORIZED);
    }
}
