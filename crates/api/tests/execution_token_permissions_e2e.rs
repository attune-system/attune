//! End-to-end authorization checks for execution-scoped API tokens.
//!
//! These tests exercise the API middleware, JWT metadata parsing, RBAC grant
//! loading, delegation checks, and execution creation path together.

use attune_common::{
    auth::jwt::{generate_delegated_execution_token, JwtConfig, STANDARD_EXECUTION_ACCESS_REF},
    models::{enums::ExecutionStatus, *},
    repositories::{
        action::{ActionRepository, CreateActionInput},
        artifact::{ArtifactRepository, CreateArtifactInput},
        component_lifecycle::PackProjectionIds,
        execution::{CreateExecutionInput, ExecutionRepository},
        identity::{
            CreateIdentityInput, CreatePermissionAssignmentInput, CreatePermissionSetInput,
            IdentityRepository, PermissionAssignmentRepository, PermissionSetRepository,
        },
        key::{CreateKeyInput, KeyRepository},
        pack::{CreatePackInput, PackRepository},
        workflow::{CreateWorkflowDefinitionInput, WorkflowDefinitionRepository},
        Create, FindById, FindByRef, Update,
    },
};
use axum::http::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;

mod helpers;
#[path = "execution_token_permissions_e2e/invocation_capability.rs"]
mod invocation_capability;
#[path = "execution_token_permissions_e2e/transactional_delegation.rs"]
mod transactional_delegation;
use helpers::{activate_test_pack_release_with_projections, TestContext};

type TResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const TEST_JWT_SECRET: &str = "test-secret-for-testing-only-not-secure";

fn jwt_config() -> JwtConfig {
    JwtConfig {
        secret: TEST_JWT_SECRET.to_string(),
        access_token_expiration: 3600,
        refresh_token_expiration: 604800,
    }
}

async fn create_execution_identity(pool: &PgPool, suffix: &str) -> TResult<Identity> {
    Ok(IdentityRepository::create(
        pool,
        CreateIdentityInput {
            login: format!("exec_token_user_{}", suffix),
            display_name: Some("Execution Token User".to_string()),
            attributes: json!({}),
            password_hash: None,
        },
    )
    .await?)
}

async fn create_permission_set(
    pool: &PgPool,
    ref_name: &str,
    grants: Value,
) -> TResult<PermissionSet> {
    Ok(PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: ref_name.to_string(),
            pack: None,
            pack_ref: None,
            label: Some(ref_name.to_string()),
            description: None,
            grants,
        },
    )
    .await?)
}

async fn assign_permission_set(
    pool: &PgPool,
    identity: &Identity,
    set: &PermissionSet,
) -> TResult<()> {
    PermissionAssignmentRepository::create(
        pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: set.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    Ok(())
}

async fn setup_executable_action(pool: &PgPool, suffix: &str) -> TResult<(Pack, Action)> {
    let pack = PackRepository::create(
        pool,
        CreatePackInput {
            r#ref: format!("exec_token_pack_{}", suffix),
            label: "Execution Token Pack".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: vec![],
            runtime_deps: vec![],
            dependencies: vec![],
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    let action = ActionRepository::create(
        pool,
        CreateActionInput {
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            output_policy: Default::default(),
            output_format: Default::default(),
            r#ref: format!("{}.call_api", pack.r#ref),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Call API".to_string(),
            description: None,
            entrypoint: Some("echo ok".to_string()),
            runtime: None,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: json!({}),
            worker_selector: json!({}),
            worker_tolerations: json!([]),
            worker_affinity: json!({}),
            param_schema: None,
            out_schema: None,
            is_adhoc: false,
            accesses_mcp: true,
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
        pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            ..PackProjectionIds::default()
        },
    )
    .await?;

    Ok((pack, action))
}

async fn create_pack(pool: &PgPool, ref_name: &str, label: &str) -> TResult<Pack> {
    Ok(PackRepository::create(
        pool,
        CreatePackInput {
            r#ref: ref_name.to_string(),
            label: label.to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: vec![],
            runtime_deps: vec![],
            dependencies: vec![],
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?)
}

async fn create_action_with_default_access(
    pool: &PgPool,
    pack: &Pack,
    name: &str,
    default_refs: Vec<String>,
) -> TResult<Action> {
    Ok(ActionRepository::create(
        pool,
        CreateActionInput {
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            output_policy: Default::default(),
            output_format: Default::default(),
            r#ref: format!("{}.{}", pack.r#ref, name),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: name.to_string(),
            description: None,
            entrypoint: Some("echo ok".to_string()),
            runtime: None,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: json!({}),
            worker_selector: json!({}),
            worker_tolerations: json!([]),
            worker_affinity: json!({}),
            param_schema: None,
            out_schema: None,
            is_adhoc: true,
            accesses_mcp: true,
            default_execution_permission_set_refs: default_refs,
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
    .await?)
}

async fn create_workflow_action_with_standard_access(
    pool: &PgPool,
    pack: &Pack,
    name: &str,
) -> TResult<Action> {
    let action = create_action_with_default_access(
        pool,
        pack,
        name,
        vec![STANDARD_EXECUTION_ACCESS_REF.to_string()],
    )
    .await?;
    let workflow_def = WorkflowDefinitionRepository::create(
        pool,
        CreateWorkflowDefinitionInput {
            r#ref: action.r#ref.clone(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: action.label.clone(),
            description: None,
            version: "1.0".to_string(),
            param_schema: None,
            out_schema: None,
            definition: json!({
                "version": "1.0",
                "tasks": {}
            }),
            tags: vec![],
        },
    )
    .await?;

    Ok(ActionRepository::link_workflow_def(pool, action.id, workflow_def.id).await?)
}

async fn create_plain_key_for_pack(pool: &PgPool, pack: &Pack, key_ref: &str) -> TResult<Key> {
    Ok(KeyRepository::create(
        pool,
        CreateKeyInput {
            local_ref: key_ref.rsplit('.').next().unwrap().to_string(),
            owner_type: OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(pack.id),
            owner_pack_ref: Some(pack.r#ref.clone()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: key_ref.to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: json!({"token": key_ref}),
        },
    )
    .await?)
}

async fn create_plain_key_for_action(
    pool: &PgPool,
    action: &Action,
    key_ref: &str,
) -> TResult<Key> {
    Ok(KeyRepository::create(
        pool,
        CreateKeyInput {
            local_ref: key_ref.rsplit('.').next().unwrap().to_string(),
            owner_type: OwnerType::Action,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: Some(action.id),
            owner_action_ref: Some(action.r#ref.clone()),
            owner_sensor: None,
            owner_sensor_ref: None,
            name: key_ref.to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: json!({"token": key_ref}),
        },
    )
    .await?)
}

async fn create_artifact_for_pack(
    pool: &PgPool,
    pack: &Pack,
    artifact_ref: &str,
) -> TResult<artifact::Artifact> {
    Ok(ArtifactRepository::create(
        pool,
        CreateArtifactInput {
            r#ref: artifact_ref.to_string(),
            scope: OwnerType::Pack,
            owner: pack.r#ref.clone(),
            r#type: ArtifactType::Progress,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: Some(artifact_ref.to_string()),
            description: None,
            content_type: Some("application/json".to_string()),
            data: Some(json!([])),
        },
    )
    .await?)
}

async fn create_artifact_for_action(
    pool: &PgPool,
    action: &Action,
    artifact_ref: &str,
) -> TResult<artifact::Artifact> {
    Ok(ArtifactRepository::create(
        pool,
        CreateArtifactInput {
            r#ref: artifact_ref.to_string(),
            scope: OwnerType::Action,
            owner: action.r#ref.clone(),
            r#type: ArtifactType::Progress,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: Some(artifact_ref.to_string()),
            description: None,
            content_type: Some("application/json".to_string()),
            data: Some(json!([])),
        },
    )
    .await?)
}

async fn create_parent_execution(
    pool: &PgPool,
    action: &Action,
    identity: &Identity,
) -> TResult<Execution> {
    let pack = PackRepository::find_by_id(pool, action.pack)
        .await?
        .unwrap();
    Box::pin(helpers::activate_test_pack_release(pool, &pack)).await?;
    Box::pin(create_pinned_ad_hoc_parent(
        pool,
        action,
        identity,
        &action.default_execution_permission_set_refs,
    ))
    .await
}

async fn create_pinned_ad_hoc_parent(
    pool: &PgPool,
    action: &Action,
    identity: &Identity,
    refs: &[String],
) -> TResult<Execution> {
    use attune_common::repositories::{
        executable_snapshot::ExecutableSnapshotRepository,
        schema_contract::{BindingOwner, SchemaContractRepository},
    };
    let mut tx = pool.begin().await?;
    let snapshot = ExecutableSnapshotRepository::resolve_for_action(&mut *tx, action.id).await?;
    let binding = Box::pin(SchemaContractRepository::materialize_action(
        &mut tx, &snapshot,
    ))
    .await?;
    let execution = ExecutionRepository::create_pinned(
        &mut *tx,
        CreateExecutionInput {
            action: Some(action.id),
            action_ref: action.r#ref.clone(),
            executor: Some(identity.id),
            permission_set_refs: refs.to_vec(),
            status: ExecutionStatus::Requested,
            ..Default::default()
        },
        &snapshot,
    )
    .await?;
    SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, execution.id, &binding)
        .await?;
    Box::pin(
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
            &mut tx,
            execution.id,
            None,
        ),
    )
    .await?;
    Box::pin(start_delegated_fixture(&mut tx, execution.id)).await?;
    tx.commit().await?;
    Ok(ExecutionRepository::find_by_id(pool, execution.id)
        .await?
        .unwrap())
}

async fn start_delegated_fixture(conn: &mut sqlx::PgConnection, execution: i64) -> TResult<()> {
    use attune_common::repositories::{
        execution::UpdateExecutionInput,
        runtime::{CreateWorkerInput, WorkerRepository},
    };
    let source = ExecutionRepository::find_by_id(&mut *conn, execution)
        .await?
        .unwrap();
    if source
        .executable_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.executable.workflow_definition.is_some())
    {
        // Native workflow admission already created its noncredential producer
        // fence. It runs in the executor without an assigned worker.
        ExecutionRepository::update(
            &mut *conn,
            execution,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Running),
                ..Default::default()
            },
        )
        .await?;
        return Ok(());
    }
    let worker = WorkerRepository::create(
        &mut *conn,
        CreateWorkerInput {
            name: format!("authority-consumer-{}", uuid::Uuid::new_v4()),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(WorkerStatus::Active),
            capabilities: None,
            meta: None,
        },
    )
    .await?;
    ExecutionRepository::update(
        &mut *conn,
        execution,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Scheduled),
            worker: Some(worker.id),
            ..Default::default()
        },
    )
    .await?;
    attune_common::repositories::delegated_execution::DelegatedExecutionRepository::start(
        conn, execution, worker.id,
    )
    .await?;
    ExecutionRepository::update(
        &mut *conn,
        execution,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Running),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

async fn execution_token(
    pool: &PgPool,
    identity: &Identity,
    parent_execution: &Execution,
    action: &Action,
    refs: &[String],
) -> TResult<String> {
    let attempt=attune_common::repositories::delegated_execution::DelegatedExecutionRepository::current_attempt(&mut *pool.acquire().await?,parent_execution.id).await?;
    Ok(generate_delegated_execution_token(
        identity.id,
        parent_execution.id,
        &action.r#ref,
        &jwt_config(),
        600,
        refs,
        std::slice::from_ref(&action.r#ref),
        attempt,
    )?)
}

async fn standard_execution_token(
    pool: &PgPool,
    identity: &Identity,
    execution: &Execution,
    action_ref: &str,
    standard_action_refs: &[String],
) -> TResult<String> {
    let attempt=attune_common::repositories::delegated_execution::DelegatedExecutionRepository::current_attempt(&mut *pool.acquire().await?,execution.id).await?;
    Ok(generate_delegated_execution_token(
        identity.id,
        execution.id,
        action_ref,
        &jwt_config(),
        600,
        &[STANDARD_EXECUTION_ACCESS_REF.to_string()],
        standard_action_refs,
        attempt,
    )?)
}

fn execute_body(action: &Action, permission_set_refs: Option<Vec<String>>) -> Value {
    let mut body = json!({
        "action_ref": action.r#ref,
        "parameters": {
            "message": "hello"
        }
    });

    if let Some(refs) = permission_set_refs {
        body["permission_set_refs"] = json!(refs);
    }

    body
}

#[tokio::test]
async fn pack_updates_require_execution_token_configure_permission() -> TResult<()> {
    let ctx = TestContext::new().await?;
    let suffix = uuid::Uuid::new_v4().to_string().replace('-', "");
    let suffix = &suffix[..8];
    let identity = create_execution_identity(&ctx.pool, suffix).await?;
    let (_execution_pack, action) = setup_executable_action(&ctx.pool, suffix).await?;
    let parent_execution = create_parent_execution(&ctx.pool, &action, &identity).await?;
    let target_pack_ref = format!("exec_config_target_{suffix}");
    create_pack(&ctx.pool, &target_pack_ref, "Original label").await?;

    let configure_ref = format!("test.exec_pack_configure_{suffix}");
    let configure = create_permission_set(
        &ctx.pool,
        &configure_ref,
        json!([{
            "resource": "packs",
            "actions": ["configure"],
            "constraints": {"pack_refs": [target_pack_ref]}
        }]),
    )
    .await?;
    assign_permission_set(&ctx.pool, &identity, &configure).await?;

    let denied_token =
        execution_token(&ctx.pool, &identity, &parent_execution, &action, &[]).await?;
    let denied = ctx
        .put(
            &format!("/api/v1/packs/{target_pack_ref}"),
            json!({"config": {"value": "denied"}}),
            Some(&denied_token),
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let unchanged = PackRepository::find_by_ref(&ctx.pool, &target_pack_ref)
        .await?
        .expect("target pack should exist");
    assert_eq!(unchanged.config, json!({}));
    assert_eq!(unchanged.label, "Original label");

    let authorized_parent = create_pinned_ad_hoc_parent(
        &ctx.pool,
        &action,
        &identity,
        std::slice::from_ref(&configure_ref),
    )
    .await?;
    let authorized_token = execution_token(
        &ctx.pool,
        &identity,
        &authorized_parent,
        &action,
        std::slice::from_ref(&configure_ref),
    )
    .await?;
    let authorized = ctx
        .put(
            &format!("/api/v1/packs/{target_pack_ref}"),
            json!({
                "config": {"value": "authorized"},
                "label": "Updated label"
            }),
            Some(&authorized_token),
        )
        .await?;
    assert_eq!(authorized.status(), StatusCode::OK);

    let updated = PackRepository::find_by_ref(&ctx.pool, &target_pack_ref)
        .await?
        .expect("target pack should exist");
    assert_eq!(updated.config, json!({"value": "authorized"}));
    assert_eq!(updated.label, "Updated label");

    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn execution_tokens_are_limited_to_embedded_permission_sets() -> TResult<()> {
    let ctx = TestContext::new().await?;
    let suffix = uuid::Uuid::new_v4().to_string().replace('-', "");
    let suffix = &suffix[..8];
    let identity = create_execution_identity(&ctx.pool, suffix).await?;
    let pack = create_pack(
        &ctx.pool,
        &format!("exec_token_pack_{suffix}"),
        "Execution Token Pack",
    )
    .await?;
    let action =
        create_action_with_default_access(&ctx.pool, &pack, "call_api", Vec::new()).await?;
    let runtime = attune_common::repositories::runtime::RuntimeRepository::create(
        &ctx.pool,
        attune_common::repositories::runtime::CreateRuntimeInput {
            r#ref: format!("{}.app", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            name: "App".into(),
            description: None,
            aliases: vec![],
            distributions: json!({}),
            installation: None,
            execution_config: json!({"permitted_caller_env":["LOG_LEVEL", "EMPTY"]}),
            auto_detected: false,
            detection_config: json!({}),
        },
    )
    .await?;
    let action = ActionRepository::update(
        &ctx.pool,
        action.id,
        attune_common::repositories::action::UpdateActionInput {
            runtime: Some(runtime.id),
            ..Default::default()
        },
    )
    .await?;
    helpers::activate_test_pack_release(&ctx.pool, &pack).await?;
    let parent_execution = create_pinned_ad_hoc_parent(&ctx.pool, &action, &identity, &[]).await?;

    let runtime_read_ref = format!("test.exec_token_runtime_read_{}", suffix);
    let worker_read_ref = format!("test.exec_token_worker_read_{}", suffix);
    let action_read_ref = format!("test.exec_token_action_read_{}", suffix);
    let action_execute_ref = format!("test.exec_token_action_execute_{}", suffix);

    let runtime_read = create_permission_set(
        &ctx.pool,
        &runtime_read_ref,
        json!([
            {"resource": "runtimes", "actions": ["read"]}
        ]),
    )
    .await?;
    let worker_read = create_permission_set(
        &ctx.pool,
        &worker_read_ref,
        json!([
            {"resource": "workers", "actions": ["read"]}
        ]),
    )
    .await?;
    let action_read = create_permission_set(
        &ctx.pool,
        &action_read_ref,
        json!([
            {
                "resource": "actions",
                "actions": ["read"],
                "constraints": {"refs": [action.r#ref.clone()]}
            }
        ]),
    )
    .await?;
    let action_execute = create_permission_set(
        &ctx.pool,
        &action_execute_ref,
        json!([
            {
                "resource": "actions",
                "actions": ["execute"],
                "constraints": {"refs": [action.r#ref.clone()]}
            }
        ]),
    )
    .await?;
    for set in [&runtime_read, &worker_read, &action_read, &action_execute] {
        assign_permission_set(&ctx.pool, &identity, set).await?;
    }

    let missing_token = ctx.get("/api/v1/runtimes", None).await?;
    assert_eq!(missing_token.status(), StatusCode::UNAUTHORIZED);

    let empty_token =
        execution_token(&ctx.pool, &identity, &parent_execution, &action, &[]).await?;
    let empty_read = ctx.get("/api/v1/runtimes", Some(&empty_token)).await?;
    assert_eq!(empty_read.status(), StatusCode::FORBIDDEN);

    let empty_execute = ctx
        .post(
            "/api/v1/executions/execute",
            execute_body(&action, None),
            Some(&empty_token),
        )
        .await?;
    assert_eq!(empty_execute.status(), StatusCode::FORBIDDEN);

    let read_only_refs = vec![
        runtime_read_ref.clone(),
        worker_read_ref.clone(),
        action_read_ref.clone(),
    ];
    let read_only_parent =
        create_pinned_ad_hoc_parent(&ctx.pool, &action, &identity, &read_only_refs).await?;
    let read_only_token = execution_token(
        &ctx.pool,
        &identity,
        &read_only_parent,
        &action,
        &read_only_refs,
    )
    .await?;

    let runtime_read = ctx.get("/api/v1/runtimes", Some(&read_only_token)).await?;
    assert_eq!(runtime_read.status(), StatusCode::OK);

    let worker_read = ctx.get("/api/v1/workers", Some(&read_only_token)).await?;
    assert_eq!(worker_read.status(), StatusCode::OK);

    let read_only_create = ctx
        .post(
            "/api/v1/runtimes",
            json!({
                "ref": format!("test.exec_token_denied_runtime_{}", suffix),
                "name": "Denied Runtime",
                "distributions": {},
                "execution_config": {}
            }),
            Some(&read_only_token),
        )
        .await?;
    assert_eq!(read_only_create.status(), StatusCode::FORBIDDEN);

    let read_only_execute = ctx
        .post(
            "/api/v1/executions/execute",
            execute_body(&action, None),
            Some(&read_only_token),
        )
        .await?;
    assert_eq!(read_only_execute.status(), StatusCode::FORBIDDEN);

    let execute_only_refs = vec![action_execute_ref.clone()];
    let execute_only_parent =
        create_pinned_ad_hoc_parent(&ctx.pool, &action, &identity, &execute_only_refs).await?;
    let execute_only_token = execution_token(
        &ctx.pool,
        &identity,
        &execute_only_parent,
        &action,
        &execute_only_refs,
    )
    .await?;

    let unbound_selection = execution_token(
        &ctx.pool,
        &identity,
        &parent_execution,
        &action,
        &execute_only_refs,
    )
    .await?;
    let mismatched = ctx
        .post(
            "/api/v1/executions/execute",
            execute_body(&action, Some(Vec::new())),
            Some(&unbound_selection),
        )
        .await?;
    assert_eq!(
        mismatched.status(),
        StatusCode::UNAUTHORIZED,
        "a token cannot supply a permission selection absent from its real parent"
    );

    let execute_only_runtime_read = ctx
        .get("/api/v1/runtimes", Some(&execute_only_token))
        .await?;
    assert_eq!(execute_only_runtime_read.status(), StatusCode::FORBIDDEN);

    let execute_only_delegation = ctx
        .post(
            "/api/v1/executions/execute",
            execute_body(&action, Some(vec![runtime_read_ref.clone()])),
            Some(&execute_only_token),
        )
        .await?;
    assert_eq!(execute_only_delegation.status(), StatusCode::FORBIDDEN);

    let mut illegal_environment = execute_body(&action, Some(Vec::new()));
    illegal_environment["env_vars"] = json!({"ATTUNE_API_TOKEN":"hidden-value"});
    let rejected = ctx
        .post(
            "/api/v1/executions/execute",
            illegal_environment,
            Some(&execute_only_token),
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected_body: Value = rejected.json().await?;
    assert!(rejected_body["error"]
        .as_str()
        .unwrap()
        .contains("ATTUNE_API_TOKEN"));
    assert!(rejected_body["error"]
        .as_str()
        .unwrap()
        .contains("reserved ATTUNE_ prefix"));
    assert!(!rejected_body.to_string().contains("hidden-value"));

    for name in [
        "BASH_ENV",
        "PYTHONPATH",
        "LUA_INIT",
        "LUA_INIT_5_4",
        "LUA_PATH",
        "LUA_CPATH",
        "NODE_OPTIONS",
        "LD_PRELOAD",
        "PATH",
        "UNDECLARED",
        "AUTHORING_ONLY",
    ] {
        let mut body = execute_body(&action, Some(Vec::new()));
        body["env_vars"] = json!({name: "owned-probe-value"});
        let response = ctx
            .post(
                "/api/v1/executions/execute",
                body,
                Some(&execute_only_token),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        assert!(!response.text().await?.contains("owned-probe-value"));
    }

    let mut execution_body = execute_body(&action, Some(Vec::new()));
    execution_body["env_vars"] = json!({"LOG_LEVEL":"debug", "EMPTY":""});
    let execute_only_success = ctx
        .post(
            "/api/v1/executions/execute",
            execution_body,
            Some(&execute_only_token),
        )
        .await?;
    if execute_only_success.status() != StatusCode::CREATED {
        panic!(
            "expected execution creation, got {}: {}",
            execute_only_success.status(),
            execute_only_success.text().await?
        );
    }
    let no_permission_body: Value = execute_only_success.json().await?;
    let stored = ExecutionRepository::find_by_id(
        &ctx.pool,
        no_permission_body["data"]["id"].as_i64().unwrap(),
    )
    .await?
    .unwrap();
    assert_eq!(
        stored.env_vars,
        Some(json!({"LOG_LEVEL":"debug", "EMPTY":""}))
    );
    assert_eq!(
        stored
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .runtime
            .as_ref()
            .unwrap()
            .execution_config["permitted_caller_env"],
        json!(["LOG_LEVEL", "EMPTY"])
    );

    // Ad hoc invocations capture current authoring at selection time. Changing
    // authoring affects a NEW invocation, never the execution already selected.
    attune_common::repositories::runtime::RuntimeRepository::update(
        &ctx.pool,
        runtime.id,
        attune_common::repositories::runtime::UpdateRuntimeInput {
            execution_config: Some(json!({"permitted_caller_env":["AUTHORING_ONLY"]})),
            ..Default::default()
        },
    )
    .await?;

    let persisted = ExecutionRepository::find_by_id(&ctx.pool, stored.id)
        .await?
        .unwrap();
    assert_eq!(
        persisted
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .runtime
            .as_ref()
            .unwrap()
            .execution_config["permitted_caller_env"],
        json!(["LOG_LEVEL", "EMPTY"])
    );
    assert_eq!(persisted.env_vars, stored.env_vars);

    let mut fresh_body = execute_body(&action, Some(Vec::new()));
    fresh_body["env_vars"] = json!({"AUTHORING_ONLY":"fresh-authoring-value"});
    let fresh = ctx
        .post(
            "/api/v1/executions/execute",
            fresh_body,
            Some(&execute_only_token),
        )
        .await?;
    assert_eq!(fresh.status(), StatusCode::CREATED);
    let fresh_body: Value = fresh.json().await?;
    let fresh =
        ExecutionRepository::find_by_id(&ctx.pool, fresh_body["data"]["id"].as_i64().unwrap())
            .await?
            .unwrap();
    assert_eq!(
        fresh.env_vars,
        Some(json!({"AUTHORING_ONLY":"fresh-authoring-value"}))
    );
    assert_eq!(
        fresh
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .runtime
            .as_ref()
            .unwrap()
            .execution_config["permitted_caller_env"],
        json!(["AUTHORING_ONLY"])
    );
    for name in ["LOG_LEVEL", "EMPTY"] {
        let mut body = execute_body(&action, Some(Vec::new()));
        body["env_vars"] = json!({name:"old-policy-value"});
        let response = ctx
            .post(
                "/api/v1/executions/execute",
                body,
                Some(&execute_only_token),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        let diagnostic = response.text().await?;
        assert!(diagnostic.contains(name));
        assert!(!diagnostic.contains("old-policy-value"));
    }

    // Every producer must revalidate inherited caller values against its target.
    let original_snapshot = stored.executable_snapshot.as_ref().unwrap();
    assert!(attune_common::execution_env::validate_snapshot_environment(
        Some(original_snapshot),
        stored.env_vars.as_ref()
    )
    .is_ok());
    assert!(attune_common::execution_env::validate_snapshot_environment(
        Some(original_snapshot),
        fresh.env_vars.as_ref()
    )
    .is_err());
    let mut versioned = original_snapshot.clone();
    versioned.executable.runtime_versions.push(RuntimeVersion {
        id: 1,
        runtime: runtime.id,
        runtime_ref: runtime.r#ref.clone(),
        version: "1.0.0".into(),
        version_major: Some(1),
        version_minor: Some(0),
        version_patch: Some(0),
        execution_config: json!({"permitted_caller_env":["LOG_LEVEL"]}),
        distributions: json!({}),
        is_default: true,
        available: true,
        verified_at: None,
        meta: json!({}),
        retired_at: None,
        created: runtime.created,
        updated: runtime.updated,
    });
    assert!(attune_common::execution_env::validate_snapshot_environment(
        Some(&versioned),
        stored.env_vars.as_ref()
    )
    .is_err());
    versioned.executable.action.runtime_version_constraint = Some(">=2".into());
    assert!(attune_common::execution_env::validate_snapshot_environment(
        Some(&versioned),
        stored.env_vars.as_ref()
    )
    .is_ok());
    // Exact selected-version validation cannot borrow the wider parent list.
    assert!(attune_common::execution_env::validate_caller_environment(
        &versioned.executable.runtime_versions[0].execution_config,
        stored.env_vars.as_ref().unwrap()
    )
    .is_err());
    assert!(attune_common::execution_env::validate_selected_environment(
        Some(&versioned),
        Some("1.0.0"),
        stored.env_vars.as_ref()
    )
    .is_err());
    assert!(attune_common::execution_env::validate_selected_environment(
        Some(&versioned),
        Some("missing"),
        stored.env_vars.as_ref()
    )
    .is_err());
    assert!(attune_common::execution_env::validate_selected_environment(
        Some(original_snapshot),
        None,
        stored.env_vars.as_ref()
    )
    .is_ok());
    let copied = CreateExecutionInput {
        action: stored.action,
        action_ref: stored.action_ref.clone(),
        parent: Some(stored.id),
        executor: stored.executor,
        env_vars: stored.env_vars.clone(),
        ..Default::default()
    };
    let inherited =
        ExecutionRepository::create_pinned(&ctx.pool, copied.clone(), original_snapshot).await?;
    assert_eq!(inherited.env_vars, stored.env_vars);
    assert_eq!(
        inherited
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .runtime
            .as_ref()
            .unwrap()
            .execution_config["permitted_caller_env"],
        json!(["LOG_LEVEL", "EMPTY"])
    );
    let mut narrower = original_snapshot.clone();
    narrower
        .executable
        .runtime
        .as_mut()
        .unwrap()
        .execution_config = json!({});
    assert!(
        ExecutionRepository::create_pinned(&ctx.pool, copied.clone(), &narrower)
            .await
            .is_err()
    );
    assert!(ExecutionRepository::create_retry(
        &ctx.pool,
        copied.clone(),
        &narrower,
        1,
        Some(1),
        None,
        &stored
    )
    .await
    .is_err());
    let mut conn = ctx.pool.acquire().await?;
    assert!(
        ExecutionRepository::create_top_level_for_enforcement_if_absent(
            &mut conn,
            copied.clone(),
            0,
            &narrower
        )
        .await
        .is_err()
    );
    drop(conn);
    let retry = ExecutionRepository::create_retry(
        &ctx.pool,
        copied,
        original_snapshot,
        1,
        Some(1),
        None,
        &stored,
    )
    .await?;
    assert_eq!(retry.env_vars, stored.env_vars);
    assert_eq!(
        retry
            .executable_snapshot
            .unwrap()
            .executable
            .runtime
            .unwrap()
            .execution_config["permitted_caller_env"],
        json!(["LOG_LEVEL", "EMPTY"])
    );

    assert_eq!(
        no_permission_body["data"]["parent"].as_i64(),
        Some(execute_only_parent.id)
    );
    assert!(
        no_permission_body["data"]["permission_set_refs"].is_null(),
        "empty execution permission refs should be persisted as an empty set and omitted from the response"
    );

    let combined_refs = vec![action_execute_ref.clone(), runtime_read_ref.clone()];
    let combined_parent =
        create_pinned_ad_hoc_parent(&ctx.pool, &action, &identity, &combined_refs).await?;
    let combined_token = execution_token(
        &ctx.pool,
        &identity,
        &combined_parent,
        &action,
        &combined_refs,
    )
    .await?;

    let combined_runtime_read = ctx.get("/api/v1/runtimes", Some(&combined_token)).await?;
    assert_eq!(combined_runtime_read.status(), StatusCode::OK);

    let delegated_execution = ctx
        .post(
            "/api/v1/executions/execute",
            execute_body(&action, Some(vec![runtime_read_ref.clone()])),
            Some(&combined_token),
        )
        .await?;
    assert_eq!(delegated_execution.status(), StatusCode::CREATED);
    let delegated_body: Value = delegated_execution.json().await?;
    assert_eq!(
        delegated_body["data"]["parent"].as_i64(),
        Some(combined_parent.id)
    );
    assert_eq!(
        delegated_body["data"]["executor"].as_i64(),
        Some(identity.id)
    );
    assert_eq!(
        delegated_body["data"]["permission_set_refs"],
        json!([runtime_read_ref])
    );
    assert!(stored.permission_set_refs.is_empty());
    let delegated =
        ExecutionRepository::find_by_id(&ctx.pool, delegated_body["data"]["id"].as_i64().unwrap())
            .await?
            .unwrap();
    assert_eq!(
        delegated.permission_set_refs,
        vec![runtime_read_ref.clone()]
    );
    IdentityRepository::update(
        &ctx.pool,
        identity.id,
        attune_common::repositories::identity::UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    assert_eq!(
        ctx.get("/api/v1/runtimes", Some(&combined_token))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
        "ad-hoc authority stays bounded by the active owner"
    );

    Ok(())
}

#[tokio::test]
async fn standard_execution_access_covers_action_and_pack_scoped_resources() -> TResult<()> {
    let ctx = TestContext::new().await?;
    let suffix = uuid::Uuid::new_v4().to_string().replace('-', "");
    let suffix = &suffix[..8];
    let identity = create_execution_identity(&ctx.pool, suffix).await?;

    let salesforce_pack =
        create_pack(&ctx.pool, &format!("sf_std_{}", suffix), "Salesforce").await?;
    let action = create_action_with_default_access(
        &ctx.pool,
        &salesforce_pack,
        "read_sobject",
        vec![STANDARD_EXECUTION_ACCESS_REF.to_string()],
    )
    .await?;
    let unrelated_pack = create_pack(&ctx.pool, &format!("other_std_{}", suffix), "Other").await?;
    let unrelated_action =
        create_action_with_default_access(&ctx.pool, &unrelated_pack, "noop", Vec::new()).await?;

    let pack_key_ref = format!("pack.{}.pack_key", salesforce_pack.r#ref);
    let action_key_ref = format!("action.{}.action_key", action.r#ref);
    let unrelated_key_ref = format!("pack.{}.pack_key", unrelated_pack.r#ref);
    create_plain_key_for_pack(&ctx.pool, &salesforce_pack, &pack_key_ref).await?;
    create_plain_key_for_action(&ctx.pool, &action, &action_key_ref).await?;
    create_plain_key_for_pack(&ctx.pool, &unrelated_pack, &unrelated_key_ref).await?;

    let pack_artifact_ref = format!("{}.pack_artifact", salesforce_pack.r#ref);
    let action_artifact_ref = format!("{}.action_artifact", action.r#ref);
    let unrelated_artifact_ref = format!("{}.pack_artifact", unrelated_pack.r#ref);
    create_artifact_for_pack(&ctx.pool, &salesforce_pack, &pack_artifact_ref).await?;
    create_artifact_for_action(&ctx.pool, &action, &action_artifact_ref).await?;
    create_artifact_for_pack(&ctx.pool, &unrelated_pack, &unrelated_artifact_ref).await?;

    let protected = KeyRepository::create_encrypted_in_pool(
        &ctx.pool,
        CreateKeyInput {
            local_ref: "protected".into(),
            owner_type: OwnerType::Pack,
            owner_pack: Some(salesforce_pack.id),
            owner_pack_ref: Some(salesforce_pack.r#ref.clone()),
            owner_identity: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: "Protected fixture".into(),
            encrypted: true,
            encryption_key_hash: None,
            value: json!({"token": "owned-standard-secret"}),
        },
        ctx.state.config.security.encryption_key.as_deref().unwrap(),
    )
    .await?;
    let mut hidden_keys = Vec::new();
    for (owner_type, owner_identity) in [
        (OwnerType::System, None),
        (OwnerType::Identity, Some(identity.id)),
    ] {
        hidden_keys.push(
            KeyRepository::create(
                &ctx.pool,
                CreateKeyInput {
                    local_ref: format!("hidden_{suffix}"),
                    owner_type,
                    owner_identity,
                    owner_pack: None,
                    owner_pack_ref: None,
                    owner_action: None,
                    owner_action_ref: None,
                    owner_sensor: None,
                    owner_sensor_ref: None,
                    name: "Hidden fixture".into(),
                    encrypted: false,
                    encryption_key_hash: None,
                    value: json!("hidden-standard-secret"),
                },
            )
            .await?,
        );
    }
    use attune_common::repositories::cache::{
        CacheNamespacePolicy, CacheNamespaceRepository, CacheOwnerScope, CreateCacheNamespaceInput,
    };
    for pack in [&salesforce_pack, &unrelated_pack] {
        CacheNamespaceRepository::create(
            &ctx.pool,
            CreateCacheNamespaceInput {
                owner: CacheOwnerScope::pack(pack.id, Some(pack.r#ref.clone())),
                namespace: "standard_data".into(),
                policy: CacheNamespacePolicy::default(),
                mode: Default::default(),
            },
        )
        .await?;
    }

    let execution = create_parent_execution(&ctx.pool, &action, &identity).await?;
    let token = standard_execution_token(
        &ctx.pool,
        &identity,
        &execution,
        &action.r#ref,
        std::slice::from_ref(&action.r#ref),
    )
    .await?;

    assert_eq!(
        ctx.get(&format!("/api/v1/keys/{}", pack_key_ref), Some(&token))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(&format!("/api/v1/keys/{}", action_key_ref), Some(&token))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(&format!("/api/v1/keys/{}", unrelated_key_ref), Some(&token))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        ctx.get(
            &format!("/api/v1/artifacts/ref/{}", pack_artifact_ref),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(
            &format!("/api/v1/artifacts/ref/{}", action_artifact_ref),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(
            &format!("/api/v1/artifacts/ref/{}", unrelated_artifact_ref),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );

    let protected_path = format!("/api/v1/keys/{}", protected.r#ref);
    let protected_body: Value = ctx.get(&protected_path, Some(&token)).await?.json().await?;
    assert_eq!(
        protected_body["data"]["value"],
        json!({"token": "owned-standard-secret"})
    );
    assert_eq!(protected_body["data"]["encrypted"], true);
    // Invoking authority is not a direct human Key grant, even to the owner
    // whose active identity sponsors this action's standard credential.
    let access = attune_common::auth::jwt::generate_token(
        identity.id,
        &identity.login,
        &jwt_config(),
        attune_common::auth::jwt::TokenType::Access,
    )?;
    assert_eq!(
        ctx.get(&protected_path, Some(&access)).await?.status(),
        StatusCode::NOT_FOUND
    );
    for hidden in hidden_keys {
        let response = ctx
            .get(&format!("/api/v1/keys/{}", hidden.r#ref), Some(&token))
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: Value = response.json().await?;
        assert!(!body.to_string().contains("hidden-standard-secret"));
    }
    for (pack, expected) in [
        (&salesforce_pack, StatusCode::OK),
        // Cache metadata uses explicit 403 denial (show_namespace contract),
        // independently of Key/artifact existence-concealing 404 responses.
        (&unrelated_pack, StatusCode::FORBIDDEN),
    ] {
        let path = format!(
            "/api/v1/cache/namespaces/standard_data?owner_type=pack&owner_ref={}",
            pack.r#ref
        );
        let response = ctx.get(&path, Some(&token)).await?;
        assert_eq!(response.status(), expected);
        let body: Value = response.json().await?;
        if expected == StatusCode::OK {
            assert_eq!(body["data"]["namespace"], "standard_data");
        } else {
            assert!(body.get("data").is_none());
            assert!(!body.to_string().contains("standard_data"));
        }
    }
    let write = ctx.post("/api/v1/cache/namespaces", json!({
        "owner_type": "pack", "owner_ref": salesforce_pack.r#ref, "namespace": "forbidden_write"
    }), Some(&token)).await?;
    assert_eq!(write.status(), StatusCode::FORBIDDEN);
    assert!(CacheNamespaceRepository::resolve(
        &ctx.pool,
        &CacheOwnerScope::pack(salesforce_pack.id, Some(salesforce_pack.r#ref.clone())),
        "forbidden_write"
    )
    .await?
    .is_none());

    // Signed metadata is still bounded by the persisted execution. This models
    // an overbroad credential producer, not an unauthenticated JWT forgery.
    let expanded = standard_execution_token(
        &ctx.pool,
        &identity,
        &execution,
        &action.r#ref,
        &[action.r#ref.clone(), unrelated_action.r#ref.clone()],
    )
    .await?;
    for path in [
        format!("/api/v1/keys/{unrelated_key_ref}"),
        format!("/api/v1/artifacts/ref/{unrelated_artifact_ref}"),
    ] {
        assert_eq!(
            ctx.get(&path, Some(&expanded)).await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let forged_ref = format!("{}.forged_scope", unrelated_action.r#ref);
    assert_eq!(
        ctx.post(
            "/api/v1/artifacts",
            json!({
                "ref": forged_ref, "scope": "action", "owner": unrelated_action.r#ref,
                "type": "progress", "visibility": "private", "data": []
            }),
            Some(&expanded)
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(ArtifactRepository::find_by_ref(&ctx.pool, &forged_ref)
        .await?
        .is_none());

    // The signature, attempt, action and selected refs remain valid; only the
    // independent pack selector is expanded. It must not authorize anything.
    let mut claims = attune_common::auth::jwt::validate_token(&token, &jwt_config())?;
    claims.metadata.as_mut().unwrap()["standard_access_pack_refs"] =
        json!([salesforce_pack.r#ref, unrelated_pack.r#ref]);
    let expanded_pack = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()),
    )?;
    assert_eq!(
        ctx.get(
            &format!("/api/v1/keys/{unrelated_key_ref}"),
            Some(&expanded_pack)
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );

    let create_allowed = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("{}.created_by_standard", action.r#ref),
                "scope": "action",
                "owner": action.r#ref,
                "type": "progress",
                "visibility": "private",
                "name": "Created by standard access",
                "data": []
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(create_allowed.status(), StatusCode::CREATED);

    let create_denied = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("{}.created_by_standard", unrelated_action.r#ref),
                "scope": "action",
                "owner": unrelated_action.r#ref,
                "type": "progress",
                "visibility": "private",
                "name": "Denied standard access",
                "data": []
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(create_denied.status(), StatusCode::FORBIDDEN);
    IdentityRepository::update(
        &ctx.pool,
        identity.id,
        attune_common::repositories::identity::UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        ctx.get(&protected_path, Some(&token)).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn workflow_task_standard_access_includes_workflow_action_scope() -> TResult<()> {
    let ctx = TestContext::new().await?;
    let suffix = uuid::Uuid::new_v4().to_string().replace('-', "");
    let suffix = &suffix[..8];
    let identity = create_execution_identity(&ctx.pool, suffix).await?;

    let workflow_pack = create_pack(&ctx.pool, &format!("wf_std_{}", suffix), "Workflow").await?;
    let workflow_action =
        create_workflow_action_with_standard_access(&ctx.pool, &workflow_pack, "sync_records")
            .await?;
    let sql_pack = create_pack(&ctx.pool, &format!("sql_std_{}", suffix), "SQL").await?;
    let sql_action = create_action_with_default_access(
        &ctx.pool,
        &sql_pack,
        "query",
        vec![STANDARD_EXECUTION_ACCESS_REF.to_string()],
    )
    .await?;
    let unrelated_pack =
        create_pack(&ctx.pool, &format!("unrelated_std_{}", suffix), "Unrelated").await?;

    let workflow_pack_key_ref = format!("pack.{}.db_credentials", workflow_pack.r#ref);
    let workflow_action_key_ref = format!("action.{}.runtime_override", workflow_action.r#ref);
    let sql_action_key_ref = format!("action.{}.driver_config", sql_action.r#ref);
    let unrelated_key_ref = format!("pack.{}.secret", unrelated_pack.r#ref);
    // A provider child must receive business-owned encrypted credentials through
    // its real immediate workflow scope, without giving the sponsor Key grants.
    let business_credential = KeyRepository::create_encrypted_in_pool(
        &ctx.pool,
        CreateKeyInput {
            local_ref: "db_credentials".into(),
            owner_type: OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(workflow_pack.id),
            owner_pack_ref: Some(workflow_pack.r#ref.clone()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: "Business database credential".into(),
            encrypted: true,
            encryption_key_hash: None,
            value: json!({"token": "business-owned-dummy-secret"}),
        },
        ctx.state.config.security.encryption_key.as_deref().unwrap(),
    )
    .await?;
    assert_eq!(business_credential.r#ref, workflow_pack_key_ref);
    create_plain_key_for_action(&ctx.pool, &workflow_action, &workflow_action_key_ref).await?;
    create_plain_key_for_action(&ctx.pool, &sql_action, &sql_action_key_ref).await?;
    create_plain_key_for_pack(&ctx.pool, &unrelated_pack, &unrelated_key_ref).await?;

    let workflow_artifact_ref = format!("{}.state", workflow_pack.r#ref);
    let sql_artifact_ref = format!("{}.rows", sql_action.r#ref);
    let unrelated_artifact_ref = format!("{}.state", unrelated_pack.r#ref);
    create_artifact_for_pack(&ctx.pool, &workflow_pack, &workflow_artifact_ref).await?;
    create_artifact_for_action(&ctx.pool, &sql_action, &sql_artifact_ref).await?;
    create_artifact_for_pack(&ctx.pool, &unrelated_pack, &unrelated_artifact_ref).await?;

    WorkflowDefinitionRepository::update(&ctx.pool,workflow_action.workflow_def.unwrap(),
        attune_common::repositories::workflow::UpdateWorkflowDefinitionInput {
            definition:Some(json!({"version":"1.0","tasks":[{"name":"query","action":sql_action.r#ref,"next":[]}]})),
            ..Default::default()
        }).await?;
    helpers::activate_test_pack_release(&ctx.pool, &sql_pack).await?;
    let workflow_execution =
        create_parent_execution(&ctx.pool, &workflow_action, &identity).await?;
    let mut tx = ctx.pool.begin().await?;
    use attune_common::repositories::{
        executable_snapshot::ExecutableSnapshotRepository,
        schema_contract::{BindingOwner, SchemaContractRepository},
        workflow::{CreateWorkflowExecutionInput, WorkflowExecutionRepository},
    };
    let wf = WorkflowExecutionRepository::create(
        &mut *tx,
        CreateWorkflowExecutionInput {
            execution: workflow_execution.id,
            workflow_def: workflow_action.workflow_def.unwrap(),
            task_graph: json!({}),
            variables: json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await?;
    let snapshot =
        ExecutableSnapshotRepository::resolve_for_action(&mut *tx, sql_action.id).await?;
    let binding = Box::pin(SchemaContractRepository::materialize_action(
        &mut tx, &snapshot,
    ))
    .await?;
    let child = ExecutionRepository::create_pinned(
        &mut *tx,
        CreateExecutionInput {
            action: Some(sql_action.id),
            action_ref: sql_action.r#ref.clone(),
            executor: Some(identity.id),
            parent: Some(workflow_execution.id),
            permission_set_refs: vec![STANDARD_EXECUTION_ACCESS_REF.into()],
            workflow_task: Some(WorkflowTaskMetadata {
                workflow_execution: wf.id,
                task_name: "query".into(),
                triggered_by: None,
                task_index: None,
                task_batch: None,
                retry_count: 0,
                max_retries: 0,
                next_retry_at: None,
                timeout_seconds: None,
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            }),
            ..Default::default()
        },
        &snapshot,
    )
    .await?;
    SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, child.id, &binding).await?;
    attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
        &mut tx,
        child.id,
        Some(workflow_execution.id),
    )
    .await?;
    // A task marker cannot attach another workflow's standard scope to an
    // otherwise correctly selected parent and executable snapshot.
    let mut forged_task = child.workflow_task.clone().unwrap();
    let other_workflow = WorkflowExecutionRepository::create(
        &mut *tx,
        CreateWorkflowExecutionInput {
            execution: child.id,
            workflow_def: workflow_action.workflow_def.unwrap(),
            task_graph: json!({}),
            variables: json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await?;
    forged_task.workflow_execution = other_workflow.id;
    let forged = ExecutionRepository::create_pinned(
        &mut *tx,
        CreateExecutionInput {
            action: Some(sql_action.id),
            action_ref: sql_action.r#ref.clone(),
            executor: Some(identity.id),
            parent: Some(workflow_execution.id),
            permission_set_refs: vec![STANDARD_EXECUTION_ACCESS_REF.into()],
            workflow_task: Some(forged_task),
            ..Default::default()
        },
        &snapshot,
    )
    .await?;
    SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, forged.id, &binding).await?;
    assert!(
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
            &mut tx,
            forged.id,
            Some(workflow_execution.id)
        )
        .await
        .is_err()
    );
    let unselected =
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::find(
            &mut tx, forged.id,
        )
        .await?;
    assert!(!unselected.explicit);
    assert_eq!(unselected.mode, "recorded");
    assert!(
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(
            &mut tx, forged.id
        )
        .await
        .is_err()
    );
    start_delegated_fixture(&mut tx, child.id).await?;
    tx.commit().await?;
    let token = standard_execution_token(
        &ctx.pool,
        &identity,
        &child,
        &sql_action.r#ref,
        &[sql_action.r#ref.clone(), workflow_action.r#ref.clone()],
    )
    .await?;

    let missing_workflow_scope = standard_execution_token(
        &ctx.pool,
        &identity,
        &child,
        &sql_action.r#ref,
        std::slice::from_ref(&sql_action.r#ref),
    )
    .await?;
    assert_eq!(
        ctx.get(
            &format!("/api/v1/keys/{sql_action_key_ref}"),
            Some(&missing_workflow_scope)
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );

    for key_ref in [
        &workflow_pack_key_ref,
        &workflow_action_key_ref,
        &sql_action_key_ref,
    ] {
        assert_eq!(
            ctx.get(&format!("/api/v1/keys/{}", key_ref), Some(&token))
                .await?
                .status(),
            StatusCode::OK,
            "expected workflow task standard token to read key {}",
            key_ref
        );
    }

    let business_value: Value = ctx
        .get(
            &format!("/api/v1/keys/{workflow_pack_key_ref}"),
            Some(&token),
        )
        .await?
        .json()
        .await?;
    assert_eq!(
        business_value["data"]["value"],
        json!({"token":"business-owned-dummy-secret"})
    );
    let access = attune_common::auth::jwt::generate_access_token(
        identity.id,
        &identity.login,
        &jwt_config(),
    )?;
    let direct = ctx
        .get(
            &format!("/api/v1/keys/{workflow_pack_key_ref}"),
            Some(&access),
        )
        .await?;
    assert_ne!(direct.status(), StatusCode::OK);
    assert!(!direct.text().await?.contains("business-owned-dummy-secret"));

    assert_eq!(
        ctx.get(&format!("/api/v1/keys/{}", unrelated_key_ref), Some(&token))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    for artifact_ref in [&workflow_artifact_ref, &sql_artifact_ref] {
        assert_eq!(
            ctx.get(
                &format!("/api/v1/artifacts/ref/{}", artifact_ref),
                Some(&token)
            )
            .await?
            .status(),
            StatusCode::OK,
            "expected workflow task standard token to read artifact {}",
            artifact_ref
        );
    }
    assert_eq!(
        ctx.get(
            &format!("/api/v1/artifacts/ref/{}", unrelated_artifact_ref),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );

    let workflow_pack_create = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("{}.created_by_child", workflow_pack.r#ref),
                "scope": "pack",
                "owner": workflow_pack.r#ref,
                "type": "progress",
                "visibility": "private",
                "name": "Created by workflow child",
                "data": []
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(workflow_pack_create.status(), StatusCode::CREATED);

    let unrelated_create = ctx
        .post(
            "/api/v1/artifacts",
            json!({
                "ref": format!("{}.created_by_child", unrelated_pack.r#ref),
                "scope": "pack",
                "owner": unrelated_pack.r#ref,
                "type": "progress",
                "visibility": "private",
                "name": "Denied workflow child",
                "data": []
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(unrelated_create.status(), StatusCode::FORBIDDEN);
    // The retry producer preserves the containing parent and task metadata,
    // while selecting a new worker attempt under the original child ceiling.
    let mut retry_tx = ctx.pool.begin().await?;
    ExecutionRepository::update(
        &mut *retry_tx,
        child.id,
        attune_common::repositories::execution::UpdateExecutionInput {
            status: Some(ExecutionStatus::Failed),
            ..Default::default()
        },
    )
    .await?;
    let retry = ExecutionRepository::create_retry(
        &mut *retry_tx,
        CreateExecutionInput {
            action: child.action,
            action_ref: child.action_ref.clone(),
            executor: child.executor,
            parent: child.parent,
            permission_set_refs: child.permission_set_refs.clone(),
            workflow_task: child.workflow_task.clone(),
            ..Default::default()
        },
        &snapshot,
        1,
        Some(1),
        None,
        &child,
    )
    .await?;
    SchemaContractRepository::attach(&mut retry_tx, BindingOwner::Execution, retry.id, &binding)
        .await?;
    attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
        &mut retry_tx,
        retry.id,
        Some(child.id),
    )
    .await?;
    start_delegated_fixture(&mut retry_tx, retry.id).await?;
    retry_tx.commit().await?;
    let retry_token = standard_execution_token(
        &ctx.pool,
        &identity,
        &retry,
        &sql_action.r#ref,
        &[sql_action.r#ref.clone(), workflow_action.r#ref.clone()],
    )
    .await?;
    for key_ref in [&workflow_pack_key_ref, &sql_action_key_ref] {
        assert_eq!(
            ctx.get(&format!("/api/v1/keys/{key_ref}"), Some(&retry_token))
                .await?
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        ctx.get(
            &format!("/api/v1/keys/{unrelated_key_ref}"),
            Some(&retry_token)
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );

    // Independent retention can leave a dangling task marker. Losing proof of
    // its containing scope invalidates the credential, including own-scope
    // reads: signed selectors are never a fallback for missing lineage.
    assert!(WorkflowExecutionRepository::delete(&ctx.pool, wf.id).await?);
    assert_eq!(
        ctx.get(
            &format!("/api/v1/keys/{sql_action_key_ref}"),
            Some(&retry_token)
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );
    ctx.cleanup().await?;
    Ok(())
}
