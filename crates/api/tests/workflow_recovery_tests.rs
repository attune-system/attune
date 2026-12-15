//! Recovery admission through the same HTTP boundary as the execution page.
mod helpers;

use attune_common::{
    audit::{AuditEventFilters, AuditRepository},
    models::{
        execution::WorkflowTaskMetadata, ActionReferenceVisibility, EnforcementCondition,
        EnforcementStatus, Execution, ExecutionExecutableSnapshot, ExecutionStatus, Rule,
        WorkerStatus, WorkerType,
    },
    repositories::{
        action::{ActionRepository, UpdateActionInput},
        component_lifecycle::PackProjectionIds,
        delegated_execution::DelegatedExecutionRepository,
        event::{CreateEnforcementInput, CreateEventInput, EnforcementRepository, EventRepository},
        execution::{CreateExecutionInput, ExecutionRepository, UpdateExecutionInput},
        execution_admission::ExecutionAdmissionRepository,
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        pack_release::{CreatePackReleaseInput, PackReleaseRepository},
        rule::{CreateRuleInput, RuleRepository, UpdateRuleInput},
        runtime::{CreateWorkerInput, WorkerRepository},
        schema_contract::{BindingOwner, SchemaContractRepository},
        schema_type::SchemaTypeRepository,
        workflow::{
            CreateWorkflowDefinitionInput, CreateWorkflowExecutionInput,
            UpdateWorkflowDefinitionInput, UpdateWorkflowExecutionInput,
            WorkflowDefinitionRepository, WorkflowExecutionRepository,
        },
        workflow_recovery::WorkflowRecoveryRepository,
        Create, Delete, FindById, Patch, Update,
    },
    workflow::{graph::TaskGraph, parse_workflow_yaml, CancellationPolicy},
};
use axum::http::StatusCode;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use helpers::TestContext;
use serde_json::{json, Value};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Source {
    root: Execution,
    children: Vec<Execution>,
}

#[derive(Clone, Copy)]
enum SourceBoundary {
    BeforeInitialization,
    FirstRunning,
    SecondScheduled,
    SecondRunning,
    RetryBackoff,
    TruncatedRetry,
    ExternalTimeout([u8; 32]),
    ExternalPublish([u8; 32]),
    ExternalFinal([u8; 32]),
    ExternalRetry([u8; 32]),
    Failed(ExecutionStatus),
}

fn source(
    ctx: &TestContext,
    boundary: SourceBoundary,
) -> futures::future::LocalBoxFuture<'_, Result<Source>> {
    Box::pin(seed_source(ctx, boundary, false))
}

async fn seed_source(
    ctx: &TestContext,
    boundary: SourceBoundary,
    publish_before_send: bool,
) -> Result<Source> {
    let actor = ctx.user.as_ref().unwrap().id;
    let pack = helpers::create_test_pack(&ctx.pool, "recovery_fixture").await?;
    let workflow_action =
        helpers::create_test_action(&ctx.pool, pack.id, &pack.r#ref, "recovery_fixture.flow")
            .await?;
    let command =
        helpers::create_test_action(&ctx.pool, pack.id, &pack.r#ref, "recovery_fixture.command")
            .await?;
    let yaml = r#"
version: "1.0.0"
tasks:
  - name: prepare
    action: recovery_fixture.command
    next:
      - when: "{{ succeeded() }}"
        do: [send]
  - name: send
    action: recovery_fixture.command
    next:
      - when: "{{ succeeded() }}"
        do: [archive]
  - name: archive
    action: recovery_fixture.command
"#;
    let retry_yaml = yaml.replace(
        "  - name: send\n    action: recovery_fixture.command",
        "  - name: send\n    action: recovery_fixture.command\n    retry: {count: 1, delay: 300}",
    );
    let yaml = if children_have_retry(boundary) {
        retry_yaml.as_str()
    } else {
        yaml
    };
    let signed_workflow = match boundary {
        SourceBoundary::ExternalPublish(_) => Some(yaml.replace(
            "        do: [archive]",
            "        publish: [{ receipt: '{{ result().confirmation }}' }]\n        do: [archive]",
        )),
        SourceBoundary::ExternalFinal(_) => Some(
            yaml.split("    next:\n      - when: \"{{ succeeded() }}\"\n        do: [archive]")
                .next()
                .unwrap()
                .to_owned(),
        ),
        _ => None,
    };
    let yaml = signed_workflow.as_deref().unwrap_or(yaml);
    let mut definition = if publish_before_send {
        parse_workflow_yaml(&yaml.replace(
            "        do: [send]",
            "        publish: [{ saved: '{{ result().manifest }}' }]\n        do: [send]",
        ))?
    } else {
        parse_workflow_yaml(yaml)?
    };
    if matches!(boundary, SourceBoundary::SecondRunning) {
        definition.cancellation_policy = CancellationPolicy::CancelRunning;
    }
    if let SourceBoundary::ExternalTimeout(key)
    | SourceBoundary::ExternalPublish(key)
    | SourceBoundary::ExternalFinal(key)
    | SourceBoundary::ExternalRetry(key) = boundary
    {
        definition.recovery_policies.insert(
            "send".into(),
            attune_common::workflow::ExternalRecoveryPolicy {
                account: "merchant-a".into(),
                operation_input: "/operation_id".into(),
                public_key: URL_SAFE_NO_PAD.encode(key),
            },
        );
        ActionRepository::update(
            &ctx.pool,
            command.id,
            UpdateActionInput {
                param_schema: Some(json!({"operation_id":{"type":"string"}})),
                out_schema: Some(json!({
                    "confirmation":{"type":"string","required":true},
                    "manifest":{"type":"string"},
                    "task":{"type":"string"}
                })),
                output_format: Some("json".into()),
                ..Default::default()
            },
        )
        .await?;
    }
    let graph = TaskGraph::from_workflow(&definition)?;
    let workflow_def = WorkflowDefinitionRepository::create(
        &ctx.pool,
        CreateWorkflowDefinitionInput {
            r#ref: workflow_action.r#ref.clone(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Recovery test".into(),
            description: None,
            version: definition.version.clone(),
            param_schema: Some(json!({"window":{"type":"string"}})),
            out_schema: None,
            definition: serde_json::to_value(&definition)?,
            tags: vec![],
        },
    )
    .await?;
    ActionRepository::link_workflow_def(&ctx.pool, workflow_action.id, workflow_def.id).await?;
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![workflow_action.id, command.id],
            workflows: vec![workflow_def.id],
            ..Default::default()
        },
    )
    .await?;

    let grants = PermissionSetRepository::create(&ctx.pool, CreatePermissionSetInput {
        r#ref: "recovery_fixture.operator".into(), pack: None, pack_ref: None,
        label: None, description: None,
        grants: json!([
            {"resource":"actions","actions":["execute"],"constraints":{"refs":[workflow_action.r#ref]}},
            {"resource":"packs","actions":["read"],"constraints":{"refs":[pack.r#ref]}},
            {"resource":"executions","actions":["read","cancel"],"constraints":{"owner":"self"}}
        ]),
    }).await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: actor,
            permset: grants.id,
        },
    )
    .await?;
    let created = ctx
        .post(
            "/api/v1/executions/execute",
            json!({"action_ref":workflow_action.r#ref}),
            ctx.token(),
        )
        .await?;
    let status = created.status();
    let body: Value = created.json().await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let root_id = body["data"]["id"].as_i64().unwrap();
    if matches!(boundary, SourceBoundary::BeforeInitialization) {
        return Ok(Source {
            root: ExecutionRepository::find_by_id(&ctx.pool, root_id)
                .await?
                .unwrap(),
            children: vec![],
        });
    }
    Box::pin(initialize_source(
        ctx,
        root_id,
        graph,
        workflow_def.id,
        &command.r#ref,
        boundary,
    ))
    .await
}

async fn initialize_source(
    ctx: &TestContext,
    root_id: i64,
    graph: TaskGraph,
    workflow_def: i64,
    command_ref: &str,
    boundary: SourceBoundary,
) -> Result<Source> {
    let worker = WorkerRepository::create(
        &ctx.pool,
        CreateWorkerInput {
            name: format!("recovery-fixture-{root_id}"),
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

    let mut tx = ctx.pool.begin().await?;
    let root = ExecutionRepository::update(
        &mut *tx,
        root_id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Running),
            ..Default::default()
        },
    )
    .await?;
    let workflow = WorkflowExecutionRepository::create_or_get_by_execution_with_conn(
        &mut tx,
        CreateWorkflowExecutionInput {
            execution: root.id,
            workflow_def,
            variables: json!({}),
            task_graph: serde_json::to_value(graph)?,
            status: ExecutionStatus::Running,
        },
    )
    .await?
    .workflow_execution;
    let binding = SchemaContractRepository::find(&mut tx, BindingOwner::Execution, root.id)
        .await?
        .unwrap();
    let pinned = serde_json::from_value(
        binding.static_actions[command_ref]
            .executable_snapshot
            .clone(),
    )?;
    let mut children = Vec::new();
    let states: &[ExecutionStatus] = match boundary {
        SourceBoundary::FirstRunning => &[ExecutionStatus::Running],
        SourceBoundary::SecondScheduled => {
            &[ExecutionStatus::Completed, ExecutionStatus::Scheduled]
        }
        SourceBoundary::SecondRunning => &[ExecutionStatus::Completed, ExecutionStatus::Running],
        SourceBoundary::RetryBackoff => &[ExecutionStatus::Completed, ExecutionStatus::Running],
        SourceBoundary::TruncatedRetry => &[ExecutionStatus::Completed, ExecutionStatus::Timeout],
        SourceBoundary::ExternalTimeout(_)
        | SourceBoundary::ExternalPublish(_)
        | SourceBoundary::ExternalFinal(_)
        | SourceBoundary::ExternalRetry(_) => {
            &[ExecutionStatus::Completed, ExecutionStatus::Timeout]
        }
        SourceBoundary::Failed(ref end) => &[ExecutionStatus::Completed, *end],
        SourceBoundary::BeforeInitialization => unreachable!(),
    };
    for ((name, predecessor), &status) in [("prepare", None), ("send", Some("prepare"))]
        .into_iter()
        .zip(states)
    {
        children.push(
            seed_child(
                &mut tx,
                &root,
                workflow.id,
                &pinned,
                worker.id,
                TaskState {
                    name,
                    predecessor,
                    status,
                    max_retries: i32::from(name == "send" && children_have_retry(boundary)),
                },
            )
            .await?,
        );
    }
    let successful_retry = matches!(boundary, SourceBoundary::ExternalRetry(_));
    if successful_retry {
        let retry = seed_retry(&mut tx, &children[1], chrono::Duration::zero()).await?;
        let retry = finish_child(
            &mut tx,
            retry,
            worker.id,
            "send",
            ExecutionStatus::Completed,
        )
        .await?;
        children.push(retry);
        children.push(
            seed_child(
                &mut tx,
                &root,
                workflow.id,
                &pinned,
                worker.id,
                TaskState {
                    name: "archive",
                    predecessor: Some("send"),
                    status: ExecutionStatus::Timeout,
                    max_retries: 0,
                },
            )
            .await?,
        );
    }
    let failed = successful_retry
        || matches!(
            boundary,
            SourceBoundary::Failed(_)
                | SourceBoundary::ExternalTimeout(_)
                | SourceBoundary::ExternalPublish(_)
                | SourceBoundary::ExternalFinal(_)
                | SourceBoundary::TruncatedRetry
        );
    // A failed root with a cancelled child models the outcome of stale-workflow repair.
    WorkflowExecutionRepository::update(
        &mut *tx,
        workflow.id,
        UpdateWorkflowExecutionInput {
            status: failed.then_some(ExecutionStatus::Failed),
            completed_tasks: (!matches!(boundary, SourceBoundary::FirstRunning)).then(|| {
                if successful_retry {
                    vec!["prepare".into(), "send".into()]
                } else {
                    vec!["prepare".into()]
                }
            }),
            failed_tasks: failed
                .then(|| vec![if successful_retry { "archive" } else { "send" }.into()]),
            ..Default::default()
        },
    )
    .await?;
    let root = if failed {
        ExecutionRepository::update(
            &mut *tx,
            root.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Failed),
                ..Default::default()
            },
        )
        .await?
    } else {
        root
    };
    tx.commit().await?;
    Ok(Source { root, children })
}

fn children_have_retry(boundary: SourceBoundary) -> bool {
    matches!(
        boundary,
        SourceBoundary::RetryBackoff
            | SourceBoundary::TruncatedRetry
            | SourceBoundary::ExternalRetry(_)
    )
}

struct TaskState {
    name: &'static str,
    predecessor: Option<&'static str>,
    status: ExecutionStatus,
    max_retries: i32,
}

async fn seed_child(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    root: &Execution,
    workflow: i64,
    pinned: &ExecutionExecutableSnapshot,
    worker: i64,
    task: TaskState,
) -> Result<Execution> {
    let child = ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
        tx,
        CreateExecutionInput {
            action: Some(pinned.executable.action.id),
            action_ref: pinned.executable.action.r#ref.clone(),
            config: (task.name == "send").then(|| json!({"operation_id":"payment-42"})),
            parent: Some(root.id),
            executor: root.executor,
            workflow_task: Some(WorkflowTaskMetadata {
                workflow_execution: workflow,
                task_name: task.name.into(),
                triggered_by: task.predecessor.map(str::to_owned),
                task_index: None,
                task_batch: None,
                retry_count: 0,
                max_retries: task.max_retries,
                next_retry_at: None,
                timeout_seconds: None,
                timed_out: task.status == ExecutionStatus::Timeout,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            }),
            ..Default::default()
        },
        pinned,
        workflow,
        task.name,
        None,
    )
    .await?
    .execution;
    finish_child(tx, child, worker, task.name, task.status).await
}

async fn finish_child(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    child: Execution,
    worker: i64,
    name: &str,
    status: ExecutionStatus,
) -> Result<Execution> {
    let child = ExecutionRepository::update(
        &mut **tx,
        child.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Scheduled),
            worker: Some(worker),
            ..Default::default()
        },
    )
    .await?;
    if status == ExecutionStatus::Scheduled {
        return Ok(child);
    }
    let claim =
        ExecutionRepository::claim_worker_execution_with_attempt(tx, child.id, worker, None)
            .await?;
    if status == ExecutionStatus::Running {
        return Ok(claim.transition.execution);
    }
    assert!(
        DelegatedExecutionRepository::record_worker_settlement(
            tx,
            child.id,
            worker,
            claim.delegated_attempt.unwrap(),
        )
        .await?
    );
    Ok(ExecutionRepository::update(
        &mut **tx,
        child.id,
        UpdateExecutionInput {
            status: Some(status),
            result: Some(json!({"data":{
                "manifest":"fixture-manifest", "task":name, "confirmation":"fixture-confirmation"
            }})),
            ..Default::default()
        },
    )
    .await?)
}

async fn seed_retry(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    first: &Execution,
    backoff: chrono::Duration,
) -> Result<Execution> {
    let mut task = first.workflow_task.clone().unwrap();
    task.retry_count = 1;
    task.timed_out = false;
    task.next_retry_at = Some(chrono::Utc::now() + backoff);
    let retry = ExecutionRepository::create_retry(
        &mut **tx,
        CreateExecutionInput {
            action: first.action,
            action_ref: first.action_ref.clone(),
            parent: first.parent,
            executor: first.executor,
            config: first.config.clone(),
            permission_set_refs: first.permission_set_refs.clone(),
            workflow_task: Some(task),
            ..Default::default()
        },
        first.executable_snapshot.as_ref().unwrap(),
        1,
        Some(1),
        Some("test workflow retry".into()),
        first,
    )
    .await?;
    let binding = SchemaContractRepository::find(tx, BindingOwner::Execution, first.id)
        .await?
        .unwrap();
    SchemaContractRepository::attach(tx, BindingOwner::Execution, retry.id, &binding).await?;
    DelegatedExecutionRepository::select(tx, retry.id, Some(first.id)).await?;
    Ok(retry)
}

async fn republish_with_renamed_task(ctx: &TestContext, source: &Source) -> Result<i64> {
    let pinned = source.root.executable_snapshot.as_ref().unwrap();
    let definition = pinned.executable.workflow_definition.as_ref().unwrap();
    let renamed = parse_workflow_yaml(
        r#"
version: "2.0.0"
tasks:
  - name: prepare
    action: recovery_fixture.command
    next:
      - when: "{{ succeeded() }}"
        do: [send_v2]
  - name: send_v2
    action: recovery_fixture.command
"#,
    )?;
    let mut tx = ctx.pool.begin().await?;
    WorkflowDefinitionRepository::update(
        &mut *tx,
        definition.id,
        UpdateWorkflowDefinitionInput {
            version: Some(renamed.version.clone()),
            definition: Some(serde_json::to_value(renamed)?),
            ..Default::default()
        },
    )
    .await?;
    let release = PackReleaseRepository::create_or_get(
        &mut tx,
        CreatePackReleaseInput {
            pack: definition.pack,
            pack_ref: definition.pack_ref.clone(),
            version: "2.0.0".into(),
            digest: "a".repeat(64),
            object_key: "packs/recovery-fixture-v2.tar.gz".into(),
            provider_version: "e:fixture-v2".into(),
            content_path: "/packs/.releases/recovery-fixture-v2".into(),
            archive_size: 1,
            manifest: json!({}),
        },
    )
    .await?;
    PackReleaseRepository::activate_projected(
        &mut tx,
        definition.pack,
        release.id,
        &PackProjectionIds {
            actions: vec![
                source.root.action.unwrap(),
                source.children[0].action.unwrap(),
            ],
            workflows: vec![definition.id],
            ..Default::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(release.id)
}

#[tokio::test]
async fn admitted_recovery_is_idempotent_and_keeps_public_context_after_source_retention(
) -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Timeout)).await?;
    let active_release = republish_with_renamed_task(&ctx, &source).await?;
    let path = format!("/api/v1/executions/{}/workflow-recovery", source.root.id);
    let preview = ctx
        .post(&format!("{path}/preview"), json!({}), ctx.token())
        .await?;
    assert_eq!(preview.status(), StatusCode::OK);
    let preview: Value = preview.json().await?;
    assert_eq!(preview["data"]["selected_task"], "send", "{preview}");
    assert_eq!(preview["data"]["active_release_id"], active_release);
    assert_eq!(
        preview["data"]["workflow_release_id"],
        source.root.pack_release.unwrap()
    );
    assert_eq!(
        preview["data"]["tasks"][0]["reused_execution_id"],
        source.children[0].id
    );
    assert_eq!(
        preview["data"]["uncertain_attempts"][0]["execution_id"],
        source.children[1].id
    );
    assert!(!preview.to_string().contains("fixture-manifest"));
    let mut request = json!({
        "task":"send", "preview_token":preview["data"]["preview_token"],
        "idempotency_key":Uuid::new_v4(), "acknowledged_attempts":[]
    });
    let missing = ctx.post(&path, &request, ctx.token()).await?;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    request["acknowledged_attempts"] = json!([source.children[1].id]);

    let (a, b) = tokio::join!(
        ctx.post(&path, &request, ctx.token()),
        ctx.post(&path, &request, ctx.token())
    );
    let (a, b) = (a?, b?);
    let (a_status, b_status) = (a.status(), b.status());
    let (a, b): (Value, Value) = (a.json().await?, b.json().await?);
    assert!(
        matches!(
            (a_status, b_status),
            (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
        ),
        "{a_status} {a}; {b_status} {b}"
    );
    let recovery = a["data"]["execution_id"].as_i64().unwrap();
    assert_eq!(b["data"]["execution_id"], recovery);
    let audit = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some("execution.workflow_recovery_admitted".into()),
            resource_id: Some(recovery),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(audit.len(), 1);
    let details = audit[0].details.as_ref().unwrap();
    assert_eq!(details["source_execution"], source.root.id);
    assert!(!details.to_string().contains("fixture-manifest"));
    let lineage: Value = ctx
        .get(
            &format!("/api/v1/executions/{recovery}/workflow-recovery"),
            ctx.token(),
        )
        .await?
        .json()
        .await?;
    assert_eq!(lineage["data"]["recovered_from"], source.root.id);
    assert_eq!(lineage["data"]["tasks"][1]["name"], "send");
    let recovery_row = ExecutionRepository::find_by_id(&ctx.pool, recovery)
        .await?
        .unwrap();
    assert_eq!(recovery_row.status, ExecutionStatus::Requested);
    assert_eq!(
        recovery_row.pack_release_digest,
        source.root.pack_release_digest
    );
    assert_eq!(
        ExecutionRepository::find_by_id(&ctx.pool, source.root.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Failed
    );

    ExecutionRepository::update(
        &ctx.pool,
        recovery,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await?;
    let cancelled_replay = ctx.post(&path, &request, ctx.token()).await?;
    assert_eq!(cancelled_replay.status(), StatusCode::OK);
    let cancelled_replay: Value = cancelled_replay.json().await?;
    assert_eq!(cancelled_replay["data"]["execution_id"], recovery);
    assert!(ExecutionRepository::delete(&ctx.pool, source.root.id).await?);
    let replay = ctx.post(&path, &request, ctx.token()).await?;
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = replay.json().await?;
    assert_eq!(replay["data"]["execution_id"], recovery);
    let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, recovery)
        .await?
        .unwrap();
    assert_eq!(
        context.prefix_results["prepare"]["data"]["manifest"],
        "fixture-manifest"
    );
    assert!(ExecutionRepository::delete(&ctx.pool, recovery).await?);
    assert!(
        WorkflowRecoveryRepository::admission(&mut *ctx.pool.acquire().await?, source.root.id)
            .await?
            .is_none()
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_child_blocks_recovery_even_after_workflow_is_marked_failed() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Cancelled)).await?;
    let response = ctx
        .post(
            &format!(
                "/api/v1/executions/{}/workflow-recovery/preview",
                source.root.id
            ),
            json!({}),
            ctx.token(),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["data"]["unavailable_reason"], "cancelled");
    assert!(body["data"]["preview_token"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

fn cancel_source(ctx: &TestContext, id: i64) -> futures::future::LocalBoxFuture<'_, Result<Value>> {
    Box::pin(async move {
        let response = ctx
            .post(
                &format!("/api/v1/executions/{id}/cancel"),
                json!({}),
                ctx.token(),
            )
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body["data"]["status"].clone())
    })
}

fn complete_settled_child<'a>(
    ctx: &'a TestContext,
    child: &'a Execution,
) -> futures::future::LocalBoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let mut tx = ctx.pool.begin().await?;
        let attempt = DelegatedExecutionRepository::current_attempt(&mut tx, child.id).await?;
        assert!(
            DelegatedExecutionRepository::record_worker_settlement(
                &mut tx,
                child.id,
                child.worker.unwrap(),
                attempt,
            )
            .await?
        );
        ExecutionRepository::transition_worker(
            &mut *tx,
            child.id,
            child.worker,
            ExecutionStatus::Completed,
            Some(json!({"data":{"manifest":"late-success"}})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    })
}

fn preview_source(
    ctx: &TestContext,
    id: i64,
) -> futures::future::LocalBoxFuture<'_, Result<Value>> {
    preview_as(ctx, id, ctx.token())
}

fn preview_as<'a>(
    ctx: &'a TestContext,
    id: i64,
    token: Option<&'a str>,
) -> futures::future::LocalBoxFuture<'a, Result<Value>> {
    preview_with_reconciliation(ctx, id, token, &[])
}

fn preview_with_reconciliation<'a>(
    ctx: &'a TestContext,
    id: i64,
    token: Option<&'a str>,
    statements: &'a [String],
) -> futures::future::LocalBoxFuture<'a, Result<Value>> {
    Box::pin(async move {
        let response = ctx
            .post(
                &format!("/api/v1/executions/{id}/workflow-recovery/preview"),
                json!({"reconciliation":statements}),
                token,
            )
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body["data"].clone())
    })
}

fn confirm_source<'a>(
    ctx: &'a TestContext,
    id: i64,
    preview: &'a Value,
    acknowledged: &'a [i64],
) -> futures::future::LocalBoxFuture<'a, Result<(StatusCode, Value)>> {
    confirm_as(ctx, id, preview, acknowledged, ctx.token())
}

fn confirm_as<'a>(
    ctx: &'a TestContext,
    id: i64,
    preview: &'a Value,
    acknowledged: &'a [i64],
    token: Option<&'a str>,
) -> futures::future::LocalBoxFuture<'a, Result<(StatusCode, Value)>> {
    confirm_with_reconciliation(ctx, id, preview, acknowledged, token, &[])
}

fn confirm_with_reconciliation<'a>(
    ctx: &'a TestContext,
    id: i64,
    preview: &'a Value,
    acknowledged: &'a [i64],
    token: Option<&'a str>,
    statements: &'a [String],
) -> futures::future::LocalBoxFuture<'a, Result<(StatusCode, Value)>> {
    Box::pin(async move {
        let response = ctx
            .post(
                &format!("/api/v1/executions/{id}/workflow-recovery"),
                json!({
                    "task": preview["selected_task"], "preview_token": preview["preview_token"],
                    "idempotency_key": preview["idempotency_key"], "acknowledged_attempts": acknowledged,
                    "reconciliation": statements
                }),
                token,
            )
            .await?;
        Ok((response.status(), response.json().await?))
    })
}

#[tokio::test]
async fn cancellation_before_initialization_can_continue_at_entry() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::BeforeInitialization).await?;
    let id = source.root.id;
    assert_eq!(cancel_source(&ctx, id).await?, "cancelled");
    assert!(
        ExecutionRepository::claim_for_scheduling(&ctx.pool, id, None)
            .await?
            .is_none()
    );
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(preview["selected_task"], "prepare", "{preview}");
    assert_eq!(preview["uncertain_attempts"], json!([]));
    let (status, body) = confirm_source(&ctx, id, &preview, &[]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovery = body["data"]["execution_id"].as_i64().unwrap();
    let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, recovery)
        .await?
        .unwrap();
    assert!(context.prefix_results.is_empty());
    let audit = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some("execution.workflow_recovery_admitted".into()),
            resource_id: Some(recovery),
            ..Default::default()
        },
    )
    .await?;
    let details = audit[0].details.as_ref().unwrap();
    assert_eq!(details["source_status"], "cancelled");
    assert!(details["source_workflow"].is_null());
    assert!(details["selected_attempt"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_before_worker_claim_reuses_the_completed_prefix() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::SecondScheduled).await?;
    let id = source.root.id;
    cancel_source(&ctx, id).await?;
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    assert_eq!(
        preview["tasks"][0]["reused_execution_id"],
        source.children[0].id
    );
    assert_eq!(preview["uncertain_attempts"], json!([]));

    // A stale worker delivery cannot claim the original cancelled task.
    let scheduled = &source.children[1];
    let mut tx = ctx.pool.begin().await?;
    assert!(ExecutionRepository::claim_worker_execution(
        &mut tx,
        scheduled.id,
        scheduled.worker.unwrap(),
        None
    )
    .await
    .is_err());
    tx.rollback().await?;
    let (status, body) = confirm_source(&ctx, id, &preview, &[]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let replay = confirm_source(&ctx, id, &preview, &[]).await?;
    assert_eq!(replay.0, StatusCode::OK);
    assert_eq!(
        replay.1["data"]["execution_id"],
        body["data"]["execution_id"]
    );
    assert_eq!(
        preview_source(&ctx, id).await?["unavailable_reason"],
        "already_admitted"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn with_allow_finish_the_unapplied_success_becomes_the_prefix() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::FirstRunning).await?;
    let id = source.root.id;
    assert_eq!(cancel_source(&ctx, id).await?, "canceling");
    assert_eq!(
        preview_source(&ctx, id).await?["unavailable_reason"],
        "cancellation_pending"
    );
    let first = &source.children[0];
    complete_settled_child(&ctx, first).await?;
    assert_eq!(cancel_source(&ctx, id).await?, "cancelled");
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    assert_eq!(preview["tasks"][0]["reused_execution_id"], first.id);
    let (status, body) = confirm_source(&ctx, id, &preview, &[]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovery = body["data"]["execution_id"].as_i64().unwrap();
    let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, recovery)
        .await?
        .unwrap();
    assert_eq!(
        context.prefix_results["prepare"]["data"]["manifest"],
        "late-success"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn abandoned_worker_must_report_shutdown_before_recovery_can_replay() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::SecondRunning).await?;
    let running = &source.children[1];
    let mut conn = ctx.pool.acquire().await?;
    let attempt = DelegatedExecutionRepository::current_attempt(&mut conn, running.id).await?;
    drop(conn);
    let abandoned = ExecutionRepository::reconcile_legacy_execution(
        &ctx.pool,
        running.id,
        ExecutionStatus::Running,
        running.updated,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Abandoned),
            ..Default::default()
        },
    )
    .await?
    .unwrap();
    let mut tx = ctx.pool.begin().await?;
    WorkflowExecutionRepository::update(
        &mut *tx,
        running.workflow_task.as_ref().unwrap().workflow_execution,
        UpdateWorkflowExecutionInput {
            status: Some(ExecutionStatus::Failed),
            failed_tasks: Some(vec!["send".into()]),
            ..Default::default()
        },
    )
    .await?;
    ExecutionRepository::update(
        &mut *tx,
        source.root.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Failed),
            ..Default::default()
        },
    )
    .await?;
    let worker = abandoned.worker.unwrap();
    assert!(
        !DelegatedExecutionRepository::record_worker_settlement(
            &mut tx,
            running.id,
            worker,
            Uuid::new_v4(),
        )
        .await?
    );
    assert!(
        !DelegatedExecutionRepository::record_worker_settlement(
            &mut tx,
            running.id,
            worker + 1,
            attempt,
        )
        .await?
    );
    tx.commit().await?;
    let blocked = preview_source(&ctx, source.root.id).await?;
    assert_eq!(
        blocked["unavailable_reason"], "attempt_still_unsettled",
        "{blocked}"
    );
    assert!(blocked["preview_token"].is_null());

    let mut conn = ctx.pool.acquire().await?;
    assert!(
        DelegatedExecutionRepository::record_worker_settlement(
            &mut conn, running.id, worker, attempt,
        )
        .await?
    );
    drop(conn);
    let preview = preview_source(&ctx, source.root.id).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    assert_eq!(preview["uncertain_attempts"][0]["reason"], "abandoned");
    assert_eq!(preview["uncertain_attempts"][0]["execution_id"], running.id);
    assert_eq!(
        confirm_source(&ctx, source.root.id, &preview, &[]).await?.0,
        StatusCode::BAD_REQUEST,
    );
    let (status, response) = confirm_source(&ctx, source.root.id, &preview, &[running.id]).await?;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn retained_retry_prefix_does_not_prove_the_terminal_attempt() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::TruncatedRetry).await?;
    let preview = preview_source(&ctx, source.root.id).await?;
    assert_eq!(
        preview["unavailable_reason"], "incomplete_attempts",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_backoff_recovers_only_after_earlier_attempt_settled() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::RetryBackoff).await?;
    let running = &source.children[1];
    let mut tx = ctx.pool.begin().await?;
    let claim = DelegatedExecutionRepository::current_attempt(&mut tx, running.id).await?;
    let worker = running.worker.unwrap();
    let first = ExecutionRepository::transition_worker(
        &mut *tx,
        running.id,
        Some(worker),
        ExecutionStatus::Timeout,
        None,
    )
    .await?
    .execution;
    seed_retry(&mut tx, &first, chrono::Duration::minutes(5)).await?;
    tx.commit().await?;

    assert_eq!(cancel_source(&ctx, source.root.id).await?, "canceling");
    assert_eq!(cancel_source(&ctx, source.root.id).await?, "cancelled");
    let blocked = preview_source(&ctx, source.root.id).await?;
    assert_eq!(
        blocked["unavailable_reason"], "attempt_still_unsettled",
        "{blocked}"
    );
    let mut conn = ctx.pool.acquire().await?;
    assert!(
        DelegatedExecutionRepository::record_worker_settlement(&mut conn, first.id, worker, claim)
            .await?
    );
    drop(conn);
    let preview = preview_source(&ctx, source.root.id).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    let warning = preview["uncertain_attempts"].as_array().unwrap();
    assert_eq!(warning.len(), 1, "{preview}");
    assert_eq!(warning[0]["execution_id"], first.id);
    assert_eq!(warning[0]["will_retry_task"], true);
    let (status, response) = confirm_source(&ctx, source.root.id, &preview, &[first.id]).await?;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn cancel_running_cannot_continue_from_an_interrupted_claim() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::SecondRunning).await?;
    let id = source.root.id;
    assert_eq!(cancel_source(&ctx, id).await?, "canceling");
    let second = &source.children[1];
    // The API may finalize the child row before it hears back from a worker.
    let stopped = ExecutionRepository::find_by_id(&ctx.pool, second.id)
        .await?
        .unwrap();
    assert_eq!(stopped.status, ExecutionStatus::Cancelled);
    assert!(stopped.started_at.is_some());
    assert_eq!(cancel_source(&ctx, id).await?, "cancelled");
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(
        preview["unavailable_reason"], "cancellation_boundary_unproven",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn expired_child_dispatch_does_not_prove_a_task_never_launched() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::SecondScheduled).await?;
    let id = source.root.id;
    cancel_source(&ctx, id).await?;
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");

    assert!(ExecutionRepository::delete(&ctx.pool, source.children[1].id).await?);
    let new_preview = preview_source(&ctx, id).await?;
    assert_eq!(
        new_preview["unavailable_reason"], "cancellation_boundary_unproven",
        "{new_preview}"
    );
    let (status, body) = confirm_source(&ctx, id, &preview, &[]).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    ctx.cleanup().await?;
    Ok(())
}

fn seed_failed_recovery<'a>(
    ctx: &'a TestContext,
    source: &'a Source,
    recovery: i64,
    reaches_archive: bool,
) -> futures::future::LocalBoxFuture<'a, Result<Vec<Execution>>> {
    Box::pin(async move {
        let mut tx = ctx.pool.begin().await?;
        let admission = WorkflowRecoveryRepository::context(&mut tx, recovery)
            .await?
            .unwrap();
        let root = ExecutionRepository::update(
            &mut *tx,
            recovery,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Running),
                ..Default::default()
            },
        )
        .await?;
        let pinned_workflow = root
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .workflow_definition
            .as_ref()
            .unwrap();
        let graph =
            TaskGraph::from_workflow(&serde_json::from_value(pinned_workflow.definition.clone())?)?;
        let workflow = WorkflowExecutionRepository::create_or_get_by_execution_with_conn(
            &mut tx,
            CreateWorkflowExecutionInput {
                execution: recovery,
                workflow_def: pinned_workflow.id,
                task_graph: serde_json::to_value(graph)?,
                variables: json!({}),
                status: ExecutionStatus::Running,
            },
        )
        .await?
        .workflow_execution;

        let original = &source.children[0];
        let pinned = original.executable_snapshot.as_ref().unwrap();
        let worker = original.worker.unwrap();
        let mut completed = admission.reused_tasks;
        let starts_at_archive = admission.selected_task == "archive";
        let mut children = Vec::new();
        if !starts_at_archive {
            children.push(
                seed_child(
                    &mut tx,
                    &root,
                    workflow.id,
                    pinned,
                    worker,
                    TaskState {
                        name: "send",
                        predecessor: Some("prepare"),
                        max_retries: 0,
                        status: if reaches_archive {
                            ExecutionStatus::Completed
                        } else {
                            ExecutionStatus::Timeout
                        },
                    },
                )
                .await?,
            );
        }
        let failure = if starts_at_archive || reaches_archive {
            if !starts_at_archive {
                completed.push("send".into());
            }
            children.push(
                seed_child(
                    &mut tx,
                    &root,
                    workflow.id,
                    pinned,
                    worker,
                    TaskState {
                        name: "archive",
                        predecessor: Some("send"),
                        max_retries: 0,
                        status: ExecutionStatus::Timeout,
                    },
                )
                .await?,
            );
            "archive"
        } else {
            "send"
        };
        WorkflowExecutionRepository::update(
            &mut *tx,
            workflow.id,
            UpdateWorkflowExecutionInput {
                status: Some(ExecutionStatus::Failed),
                completed_tasks: Some(completed),
                failed_tasks: Some(vec![failure.into()]),
                ..Default::default()
            },
        )
        .await?;
        ExecutionRepository::update(
            &mut *tx,
            recovery,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Failed),
                ..Default::default()
            },
        )
        .await?;
        tx.commit().await?;
        Ok(children)
    })
}

#[tokio::test]
async fn repeat_recovery_keeps_results_from_both_runs_and_one_successor_per_run() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let original = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Timeout)).await?;
    let original_id = original.root.id;
    let original_failure = original.children[1].id;
    let first_preview = preview_source(&ctx, original_id).await?;
    let (status, body) =
        confirm_source(&ctx, original_id, &first_preview, &[original_failure]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first = body["data"]["execution_id"].as_i64().unwrap();
    let children = seed_failed_recovery(&ctx, &original, first, true).await?;

    let second_preview = preview_source(&ctx, first).await?;
    assert_eq!(
        second_preview["selected_task"], "archive",
        "{second_preview}"
    );
    assert_eq!(
        second_preview["tasks"][0]["reused_execution_id"],
        original.children[0].id
    );
    assert_eq!(
        second_preview["tasks"][1]["reused_execution_id"],
        children[0].id
    );
    assert_eq!(
        second_preview["uncertain_attempts"][0]["execution_id"],
        original_failure
    );
    assert_eq!(
        second_preview["uncertain_attempts"][0]["will_retry_task"],
        false
    );
    assert_eq!(
        second_preview["uncertain_attempts"][1]["execution_id"],
        children[1].id
    );
    assert_eq!(
        second_preview["uncertain_attempts"][1]["will_retry_task"],
        true
    );
    let acknowledgements = [children[1].id];
    let (a, b) = tokio::join!(
        confirm_source(&ctx, first, &second_preview, &acknowledgements),
        confirm_source(&ctx, first, &second_preview, &acknowledgements)
    );
    let ((a_status, a), (b_status, b)) = (a?, b?);
    assert!(
        matches!(
            (a_status, b_status),
            (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
        ),
        "{a_status} {a}; {b_status} {b}"
    );
    let second = a["data"]["execution_id"].as_i64().unwrap();
    assert_eq!(b["data"]["execution_id"], second);
    let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, second)
        .await?
        .unwrap();
    assert_eq!(context.selected_task, "archive");
    assert_eq!(context.reused_tasks, ["prepare", "send"]);
    assert_eq!(context.prefix_results["prepare"]["data"]["task"], "prepare");
    assert_eq!(context.prefix_results["send"]["data"]["task"], "send");

    let lineage: Value = ctx
        .get(
            &format!("/api/v1/executions/{first}/workflow-recovery"),
            ctx.token(),
        )
        .await?
        .json()
        .await?;
    assert_eq!(lineage["data"]["recovered_from"], original_id);
    assert_eq!(lineage["data"]["recovered_by"], second);
    assert_eq!(lineage["data"]["selected_task"], "send");
    let (replay_status, replay) =
        confirm_source(&ctx, original_id, &first_preview, &[original_failure]).await?;
    assert_eq!(replay_status, StatusCode::OK);
    assert_eq!(replay["data"]["execution_id"], first);
    assert_eq!(
        preview_source(&ctx, first).await?["unavailable_reason"],
        "already_admitted"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_linked_run_keeps_its_unstarted_suffix_and_ancestor_warnings() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let original = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Timeout)).await?;
    let attempts = [original.children[1].id];
    let original_preview = preview_source(&ctx, original.root.id).await?;
    let (status, body) =
        confirm_source(&ctx, original.root.id, &original_preview, &attempts).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let cancelled = body["data"]["execution_id"].as_i64().unwrap();
    assert_eq!(cancel_source(&ctx, cancelled).await?, "cancelled");
    let preview = preview_source(&ctx, cancelled).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    assert_eq!(
        preview["tasks"][0]["reused_execution_id"],
        original.children[0].id
    );
    assert_eq!(
        preview["uncertain_attempts"][0]["execution_id"],
        attempts[0]
    );
    let (status, body) = confirm_source(&ctx, cancelled, &preview, &attempts).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    ctx.cleanup().await?;
    Ok(())
}

fn signed_outcome(
    key: &ring::signature::Ed25519KeyPair,
    challenge: &Value,
    operation: &str,
    outcome: Value,
) -> String {
    let now = chrono::Utc::now().timestamp();
    let bytes = serde_json::to_vec(&json!({
        "challenge":challenge["challenge"], "account":challenge["account"],
        "operation":operation, "issued_at":now, "expires_at":now + 180, "outcome":outcome,
    }))
    .unwrap();
    let mut message = b"attune:workflow-recovery:outcome:v1\0".to_vec();
    message.extend_from_slice(&bytes);
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(bytes),
        URL_SAFE_NO_PAD.encode(key.sign(&message).as_ref())
    )
}

#[tokio::test]
async fn signed_provider_success_advances_and_survives_another_failed_recovery() -> Result<()> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let ctx = TestContext::new().await?.with_auth().await?;
    let key = Ed25519KeyPair::from_seed_unchecked(&[23; 32]).expect("valid test seed");
    let original = source(
        &ctx,
        SourceBoundary::ExternalTimeout(key.public_key().as_ref().try_into()?),
    )
    .await?;
    let id = original.root.id;
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(
        preview["unavailable_reason"], "reconciliation_required",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    let challenge = &preview["reconciliation_challenges"][0];
    assert_eq!(challenge["operation"], "payment-42");
    let wrong_operation = [signed_outcome(
        &key,
        challenge,
        "payment-41",
        json!({"status":"not_applied"}),
    )];
    let invalid = preview_with_reconciliation(&ctx, id, ctx.token(), &wrong_operation).await?;
    assert_eq!(
        invalid["unavailable_reason"], "invalid_reconciliation",
        "{invalid}"
    );
    let mut other_account = challenge.clone();
    other_account["account"] = json!("other-merchant");
    let wrong_account = [signed_outcome(
        &key,
        &other_account,
        "payment-42",
        json!({"status":"not_applied"}),
    )];
    let invalid = preview_with_reconciliation(&ctx, id, ctx.token(), &wrong_account).await?;
    assert_eq!(
        invalid["unavailable_reason"], "invalid_reconciliation",
        "{invalid}"
    );
    let unrelated_key = Ed25519KeyPair::from_seed_unchecked(&[24; 32]).expect("valid test seed");
    let wrong_signer = [signed_outcome(
        &unrelated_key,
        challenge,
        "payment-42",
        json!({"status":"not_applied"}),
    )];
    let invalid = preview_with_reconciliation(&ctx, id, ctx.token(), &wrong_signer).await?;
    assert_eq!(
        invalid["unavailable_reason"], "invalid_reconciliation",
        "{invalid}"
    );

    let replay_proof = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"not_applied"}),
    )];
    let replay = preview_with_reconciliation(&ctx, id, ctx.token(), &replay_proof).await?;
    assert_eq!(replay["selected_task"], "send");
    let success = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"succeeded","data":{"confirmation":"confirmed-by-provider"}}),
    )];
    let accepted = preview_with_reconciliation(&ctx, id, ctx.token(), &success).await?;
    assert_eq!(accepted["selected_task"], "archive", "{accepted}");
    assert_eq!(accepted["tasks"][1]["externally_verified"], true);
    assert_eq!(
        confirm_with_reconciliation(&ctx, id, &accepted, &[], ctx.token(), &replay_proof)
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let (status, body) =
        confirm_with_reconciliation(&ctx, id, &accepted, &[], ctx.token(), &success).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        confirm_with_reconciliation(&ctx, id, &replay, &[], ctx.token(), &replay_proof)
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let linked = body["data"]["execution_id"].as_i64().unwrap();
    let attempts = seed_failed_recovery(&ctx, &original, linked, true).await?;
    let onward = preview_source(&ctx, linked).await?;
    assert_eq!(onward["selected_task"], "archive", "{onward}");
    assert_eq!(onward["tasks"][1]["externally_verified"], true);
    let (status, body) = confirm_source(&ctx, linked, &onward, &[attempts[0].id]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let final_id = body["data"]["execution_id"].as_i64().unwrap();
    let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, final_id)
        .await?
        .unwrap();
    assert_eq!(
        context.prefix_results["send"]["confirmation"],
        "confirmed-by-provider"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn verified_publishing_and_final_tasks_can_admit_recovery() -> Result<()> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    for completes in [false, true] {
        let ctx = TestContext::new().await?.with_auth().await?;
        let key = Ed25519KeyPair::from_seed_unchecked(&[28; 32]).expect("valid test seed");
        let public_key = key.public_key().as_ref().try_into()?;
        let boundary = if completes {
            SourceBoundary::ExternalFinal(public_key)
        } else {
            SourceBoundary::ExternalPublish(public_key)
        };
        let source = source(&ctx, boundary).await?;
        let initial = preview_source(&ctx, source.root.id).await?;
        let receipts = [signed_outcome(
            &key,
            &initial["reconciliation_challenges"][0],
            "payment-42",
            json!({"status":"succeeded","data":{"confirmation":"verified"}}),
        )];
        let preview =
            preview_with_reconciliation(&ctx, source.root.id, ctx.token(), &receipts).await?;
        let selected = if completes { "send" } else { "archive" };
        assert_eq!(preview["selected_task"], selected, "{preview}");
        assert_eq!(preview["tasks"][1]["externally_verified"], true);
        let (status, body) = confirm_with_reconciliation(
            &ctx,
            source.root.id,
            &preview,
            &[],
            ctx.token(),
            &receipts,
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let linked = body["data"]["execution_id"].as_i64().unwrap();
        assert_eq!(cancel_source(&ctx, linked).await?, "cancelled");
        let next = preview_source(&ctx, linked).await?;
        assert_eq!(next["selected_task"], selected, "{next}");
        assert_eq!(next["tasks"][1]["externally_verified"], true);
        let (status, body) = confirm_source(&ctx, linked, &next, &[]).await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let renewed = body["data"]["execution_id"].as_i64().unwrap();
        let context = WorkflowRecoveryRepository::context(&mut *ctx.pool.acquire().await?, renewed)
            .await?
            .unwrap();
        assert_eq!(context.verified_startup_task.as_deref(), Some("send"));
        assert_eq!(
            context.verified_startup_attempt,
            Some(source.children[1].id)
        );
        assert_eq!(context.prefix_results["send"]["confirmation"], "verified");
        ctx.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn signed_policy_also_covers_uncertain_attempts_of_a_reused_task() -> Result<()> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let ctx = TestContext::new().await?.with_auth().await?;
    let key = Ed25519KeyPair::from_seed_unchecked(&[26; 32]).expect("valid test seed");
    let source = source(
        &ctx,
        SourceBoundary::ExternalRetry(key.public_key().as_ref().try_into()?),
    )
    .await?;
    let id = source.root.id;
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(
        preview["unavailable_reason"], "reconciliation_required",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    let challenge = &preview["reconciliation_challenges"][0];
    assert_eq!(challenge["execution_id"], source.children[1].id);
    assert_eq!(preview["selected_task"], "archive");

    let second_success = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"succeeded","data":{"confirmation":"another-charge"}}),
    )];
    let rejected = preview_with_reconciliation(&ctx, id, ctx.token(), &second_success).await?;
    assert_eq!(
        rejected["unavailable_reason"], "invalid_reconciliation",
        "{rejected}"
    );

    let no_effect = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"not_applied"}),
    )];
    let checked = preview_with_reconciliation(&ctx, id, ctx.token(), &no_effect).await?;
    assert_eq!(
        checked["tasks"][1]["reused_execution_id"],
        source.children[2].id
    );
    let (status, response) = confirm_with_reconciliation(
        &ctx,
        id,
        &checked,
        &[source.children[3].id],
        ctx.token(),
        &no_effect,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn conflicting_signed_dispositions_admit_only_one_recovery() -> Result<()> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let ctx = TestContext::new().await?.with_auth().await?;
    let key = Ed25519KeyPair::from_seed_unchecked(&[25; 32]).expect("valid test seed");
    let original = source(
        &ctx,
        SourceBoundary::ExternalTimeout(key.public_key().as_ref().try_into()?),
    )
    .await?;
    let id = original.root.id;
    let initial = preview_source(&ctx, id).await?;
    let challenge = &initial["reconciliation_challenges"][0];
    let retry = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"not_applied"}),
    )];
    let accept = [signed_outcome(
        &key,
        challenge,
        "payment-42",
        json!({"status":"succeeded","data":{"confirmation":"provider-confirmed"}}),
    )];
    let retry_preview = preview_with_reconciliation(&ctx, id, ctx.token(), &retry).await?;
    let accept_preview = preview_with_reconciliation(&ctx, id, ctx.token(), &accept).await?;
    assert_eq!(retry_preview["selected_task"], "send", "{retry_preview}");
    assert_eq!(
        accept_preview["selected_task"], "archive",
        "{accept_preview}"
    );
    let (retry_response, accept_response) = tokio::join!(
        confirm_with_reconciliation(&ctx, id, &retry_preview, &[], ctx.token(), &retry),
        confirm_with_reconciliation(&ctx, id, &accept_preview, &[], ctx.token(), &accept),
    );
    let (retry_status, retry_body) = retry_response?;
    let (accept_status, accept_body) = accept_response?;
    let (preview, proofs, admission) = match (retry_status, accept_status) {
        (StatusCode::CREATED, StatusCode::CONFLICT) => (&retry_preview, &retry, retry_body),
        (StatusCode::CONFLICT, StatusCode::CREATED) => (&accept_preview, &accept, accept_body),
        statuses => panic!("Expected one admitted disposition, got {statuses:?}"),
    };
    let (status, replayed) =
        confirm_with_reconciliation(&ctx, id, preview, &[], ctx.token(), proofs).await?;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(
        replayed["data"]["execution_id"],
        admission["data"]["execution_id"]
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn repeat_recovery_requires_all_uncertain_attempts_and_retained_lineage() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let original = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Timeout)).await?;
    let original_id = original.root.id;
    let original_failure = original.children[1].id;
    let first_preview = preview_source(&ctx, original_id).await?;
    let (status, body) =
        confirm_source(&ctx, original_id, &first_preview, &[original_failure]).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first = body["data"]["execution_id"].as_i64().unwrap();
    let children = seed_failed_recovery(&ctx, &original, first, false).await?;

    let second_preview = preview_source(&ctx, first).await?;
    assert_eq!(second_preview["selected_task"], "send", "{second_preview}");
    let attempts: Vec<_> = second_preview["uncertain_attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["will_retry_task"] == true)
        .map(|attempt| attempt["execution_id"].as_i64().unwrap())
        .collect();
    assert_eq!(attempts, [original_failure, children[0].id]);
    assert_eq!(
        confirm_source(&ctx, first, &second_preview, &[children[0].id])
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );

    ActionRepository::update(
        &ctx.pool,
        original.root.action.unwrap(),
        UpdateActionInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    let login = "recovery-tip-reader@attune.local";
    let reader = ctx.create_test_user(login).await?;
    let identity = IdentityRepository::find_by_login(&ctx.pool, login)
        .await?
        .unwrap();
    let grant = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "recovery_fixture.tip_reader".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([
                {"resource":"executions","actions":["read"],"constraints":{"ids":[first]}}
            ]),
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: grant.id,
        },
    )
    .await?;
    let response = ctx
        .post(
            &format!("/api/v1/executions/{first}/workflow-recovery/preview"),
            json!({}),
            Some(&reader),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let hidden: Value = response.json().await?;
    assert_eq!(hidden["data"]["unavailable_reason"], "evidence_not_visible");
    assert_eq!(hidden["data"]["uncertain_attempts"], json!([]));
    assert!(hidden["data"]["preview_token"].is_null());

    assert!(ExecutionRepository::delete(&ctx.pool, original_id).await?);
    let unavailable = preview_source(&ctx, first).await?;
    assert_eq!(
        unavailable["unavailable_reason"], "incomplete_attempts",
        "{unavailable}"
    );
    assert!(unavailable["preview_token"].is_null());
    assert_eq!(
        confirm_source(&ctx, first, &second_preview, &attempts)
            .await?
            .0,
        StatusCode::CONFLICT
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn failed_workflow_requires_a_checkpoint_to_cross_a_publish() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = Box::pin(seed_source(
        &ctx,
        SourceBoundary::Failed(ExecutionStatus::Timeout),
        true,
    ))
    .await?;
    let preview = preview_source(&ctx, source.root.id).await?;
    assert_eq!(
        preview["unavailable_reason"], "unavailable_values",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn allow_finish_cannot_cross_an_unapplied_publish() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let source = Box::pin(seed_source(&ctx, SourceBoundary::FirstRunning, true)).await?;
    let id = source.root.id;
    assert_eq!(cancel_source(&ctx, id).await?, "canceling");
    let first = &source.children[0];
    complete_settled_child(&ctx, first).await?;
    assert_eq!(cancel_source(&ctx, id).await?, "cancelled");
    let preview = preview_source(&ctx, id).await?;
    assert_eq!(
        preview["unavailable_reason"], "unavailable_values",
        "{preview}"
    );
    assert!(preview["preview_token"].is_null());
    ctx.cleanup().await?;
    Ok(())
}

fn assign_recovery_grants<'a>(
    ctx: &'a TestContext,
    identity: i64,
    name: &'static str,
    grants: Value,
) -> futures::future::LocalBoxFuture<'a, Result<i64>> {
    Box::pin(async move {
        let set = PermissionSetRepository::create(
            &ctx.pool,
            CreatePermissionSetInput {
                r#ref: format!("recovery_fixture.{name}"),
                pack: None,
                pack_ref: None,
                label: None,
                description: None,
                grants,
            },
        )
        .await?;
        Ok(PermissionAssignmentRepository::create(
            &ctx.pool,
            CreatePermissionAssignmentInput {
                identity,
                permset: set.id,
            },
        )
        .await?
        .id)
    })
}

fn recovery_operator<'a>(
    ctx: &'a TestContext,
    login: &'static str,
) -> futures::future::LocalBoxFuture<'a, Result<(i64, String)>> {
    Box::pin(async move {
        let token = ctx.create_test_user(login).await?;
        let identity = IdentityRepository::find_by_login(&ctx.pool, login)
            .await?
            .unwrap();
        Ok((identity.id, token))
    })
}

#[tokio::test]
async fn recovery_handoff_rechecks_permissions_and_retains_the_execution_owner() -> Result<()> {
    use attune_common::repositories::{
        identity::{UpdateIdentityInput, UpdatePermissionSetInput},
        FindByRef,
    };

    let ctx = TestContext::new().await?.with_auth().await?;
    let source = source(&ctx, SourceBoundary::Failed(ExecutionStatus::Timeout)).await?;
    let original = source.root.id;
    let owner = source.root.executor.unwrap();
    let uncertain = [source.children[1].id];
    ActionRepository::update(
        &ctx.pool,
        source.root.action.unwrap(),
        UpdateActionInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;

    let (first_operator, first_token) = recovery_operator(&ctx, "first-shift@attune.local").await?;
    assign_recovery_grants(&ctx, first_operator, "first_read", json!([
        {"resource":"executions","actions":["read","cancel"],"constraints":{"refs":[source.root.action_ref]}}
    ])).await?;
    let read_only = preview_as(&ctx, original, Some(&first_token)).await?;
    assert_eq!(read_only["unavailable_reason"], "authority_unavailable");
    assert!(read_only["preview_token"].is_null());

    let recovery_grant = json!([
        {"resource":"executions","actions":["recover"],"constraints":{"ids":[original]}}
    ]);
    let assignment = assign_recovery_grants(
        &ctx,
        first_operator,
        "first_recover",
        recovery_grant.clone(),
    )
    .await?;
    let preview = preview_as(&ctx, original, Some(&first_token)).await?;
    assert!(preview["preview_token"].is_string(), "{preview}");
    assert!(PermissionAssignmentRepository::delete(&ctx.pool, assignment).await?);
    assert_eq!(
        confirm_as(&ctx, original, &preview, &uncertain, Some(&first_token))
            .await?
            .0,
        StatusCode::FORBIDDEN
    );

    assign_recovery_grants(
        &ctx,
        first_operator,
        "first_recover_restored",
        recovery_grant,
    )
    .await?;
    let preview = preview_as(&ctx, original, Some(&first_token)).await?;
    let sponsor_set = PermissionSetRepository::find_by_ref(&ctx.pool, "recovery_fixture.operator")
        .await?
        .unwrap();
    PermissionSetRepository::update(
        &ctx.pool,
        sponsor_set.id,
        UpdatePermissionSetInput {
            grants: Some(json!([
                {"resource":"executions","actions":["read"],"constraints":{"owner":"self"}}
            ])),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        confirm_as(&ctx, original, &preview, &uncertain, Some(&first_token))
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    PermissionSetRepository::update(
        &ctx.pool,
        sponsor_set.id,
        UpdatePermissionSetInput {
            grants: Some(sponsor_set.grants),
            ..Default::default()
        },
    )
    .await?;
    IdentityRepository::update(
        &ctx.pool,
        owner,
        UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        confirm_as(&ctx, original, &preview, &uncertain, Some(&first_token))
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    IdentityRepository::update(
        &ctx.pool,
        owner,
        UpdateIdentityInput {
            frozen: Some(false),
            ..Default::default()
        },
    )
    .await?;

    let (status, body) =
        confirm_as(&ctx, original, &preview, &uncertain, Some(&first_token)).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first = body["data"]["execution_id"].as_i64().unwrap();
    let row = ExecutionRepository::find_by_id(&ctx.pool, first)
        .await?
        .unwrap();
    assert_eq!(row.executor, Some(owner));
    assert_eq!(row.permission_set_refs, source.root.permission_set_refs);
    let (status, replay) =
        confirm_as(&ctx, original, &preview, &uncertain, Some(&first_token)).await?;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["data"]["execution_id"], first);
    let (status, owner_replay) = confirm_source(&ctx, original, &preview, &uncertain).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{owner_replay}");
    let audit = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some("execution.workflow_recovery_admitted".into()),
            resource_id: Some(first),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(audit[0].actor_identity, Some(first_operator));
    assert_eq!(audit[0].details.as_ref().unwrap()["execution_owner"], owner);
    let children = seed_failed_recovery(&ctx, &source, first, true).await?;

    let (second_operator, second_token) =
        recovery_operator(&ctx, "second-shift@attune.local").await?;
    assign_recovery_grants(
        &ctx,
        second_operator,
        "second_tip",
        json!([
            {"resource":"executions","actions":["read","recover"],"constraints":{"ids":[first]}}
        ]),
    )
    .await?;
    let incomplete = preview_as(&ctx, first, Some(&second_token)).await?;
    assert_eq!(
        incomplete["unavailable_reason"], "evidence_not_visible",
        "{incomplete}"
    );
    assign_recovery_grants(
        &ctx,
        second_operator,
        "second_history",
        json!([
            {"resource":"executions","actions":["read"],"constraints":{"ids":[original]}}
        ]),
    )
    .await?;
    let second_preview = preview_as(&ctx, first, Some(&second_token)).await?;
    assert_eq!(
        second_preview["selected_task"], "archive",
        "{second_preview}"
    );
    let owner_preview = preview_source(&ctx, first).await?;
    let required = [children[1].id];
    let (a, b) = tokio::join!(
        confirm_as(&ctx, first, &second_preview, &required, Some(&second_token)),
        confirm_source(&ctx, first, &owner_preview, &required)
    );
    let ((a_status, a), (b_status, b)) = (a?, b?);
    assert!(
        matches!(
            (a_status, b_status),
            (StatusCode::CREATED, StatusCode::CONFLICT)
                | (StatusCode::CONFLICT, StatusCode::CREATED)
        ),
        "{a_status} {a}; {b_status} {b}"
    );
    let admission = WorkflowRecoveryRepository::admission(&mut *ctx.pool.acquire().await?, first)
        .await?
        .unwrap();
    assert_eq!(
        admission.actor,
        if a_status == StatusCode::CREATED {
            second_operator
        } else {
            owner
        }
    );
    let second = ExecutionRepository::find_by_id(&ctx.pool, admission.execution)
        .await?
        .unwrap();
    assert_eq!(second.executor, Some(owner));

    ctx.cleanup().await?;
    Ok(())
}

fn admit_rule_occurrence<'a>(
    ctx: &'a TestContext,
    template: &'a Execution,
    rule: &'a Rule,
) -> futures::future::LocalBoxFuture<'a, Result<Execution>> {
    Box::pin(async move {
        let snapshot = template.executable_snapshot.as_ref().unwrap();
        let config = Some(rule.action_params.clone());
        let mut tx = ctx.pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        let event = EventRepository::create(
            &mut *tx,
            CreateEventInput {
                trigger: rule.trigger,
                trigger_ref: rule.trigger_ref.clone(),
                config: None,
                payload: Some(json!({})),
                trace_tag: None,
                source: None,
                source_ref: None,
                rule: Some(rule.id),
                rule_ref: Some(rule.r#ref.clone()),
            },
        )
        .await?;
        let enforcement = EnforcementRepository::create_or_get_by_rule_event_pinned(
            &mut tx,
            CreateEnforcementInput {
                rule: Some(rule.id),
                rule_ref: rule.r#ref.clone(),
                trigger_ref: rule.trigger_ref.clone(),
                config: config.clone(),
                event: Some(event.id),
                status: EnforcementStatus::Created,
                payload: json!({}),
                condition: EnforcementCondition::All,
                conditions: rule.conditions.clone(),
            },
            snapshot,
        )
        .await?
        .enforcement;
        let binding = SchemaContractRepository::find(&mut tx, BindingOwner::Execution, template.id)
            .await?
            .unwrap();
        SchemaContractRepository::attach(
            &mut tx,
            BindingOwner::Enforcement,
            enforcement.id,
            &binding,
        )
        .await?;
        let owner = rule.owner_identity.unwrap();
        let refs = rule.permission_set_refs.clone().unwrap();
        DelegatedExecutionRepository::accept_enforcement(&mut tx, &enforcement, owner, &refs)
            .await?;
        let new_run = ExecutionRepository::create_top_level_for_enforcement_if_absent(
            &mut tx,
            CreateExecutionInput {
                action: template.action,
                action_ref: template.action_ref.clone(),
                config,
                enforcement: Some(enforcement.id),
                executor: Some(owner),
                permission_set_refs: refs,
                status: ExecutionStatus::Requested,
                ..Default::default()
            },
            enforcement.id,
            snapshot,
        )
        .await?;
        assert!(new_run.created);
        let root = new_run.execution;
        assert!(
            SchemaContractRepository::inherit_enforcement(&mut tx, enforcement.id, root.id).await?
        );
        DelegatedExecutionRepository::select(&mut tx, root.id, None).await?;
        WorkflowRecoveryRepository::record_delegated_rule_source(
            &mut tx,
            &root,
            &enforcement,
            rule,
        )
        .await?;
        tx.commit().await?;
        Ok(root)
    })
}

#[tokio::test]
async fn earlier_rule_occurrence_recovers_with_its_original_inputs_and_authority() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let template = source(&ctx, SourceBoundary::BeforeInitialization)
        .await?
        .root;
    let snapshot = template.executable_snapshot.as_ref().unwrap();
    let action = &snapshot.executable.action;
    ActionRepository::update(
        &ctx.pool,
        action.id,
        UpdateActionInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    let owner = template.executor.unwrap();
    let trigger =
        helpers::create_test_trigger(&ctx.pool, action.pack, "recovery_fixture.tick").await?;
    let rule = RuleRepository::create(
        &ctx.pool,
        CreateRuleInput {
            r#ref: "recovery_fixture.timer".into(),
            pack: action.pack,
            pack_ref: action.pack_ref.clone(),
            label: "Recurring workflow".into(),
            description: None,
            action: action.id,
            action_ref: action.r#ref.clone(),
            trigger: trigger.id,
            trigger_ref: trigger.r#ref,
            conditions: json!([]),
            action_params: json!({"window":"early"}),
            trigger_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: Some(vec!["standard".into()]),
            enabled: true,
            is_adhoc: true,
            owner_identity: Some(owner),
        },
    )
    .await?;
    let first = admit_rule_occurrence(&ctx, &template, &rule).await?;
    let rule = RuleRepository::update(
        &ctx.pool,
        rule.id,
        UpdateRuleInput {
            action_params: Some(json!({"window":"late"})),
            permission_set_refs: Some(Patch::Set(vec![])),
            ..Default::default()
        },
    )
    .await?;
    let later = admit_rule_occurrence(&ctx, &template, &rule).await?;
    assert_ne!(first.enforcement, later.enforcement);
    let pinned = snapshot.executable.workflow_definition.as_ref().unwrap();
    let definition = serde_json::from_value(pinned.definition.clone())?;
    let first = Box::pin(initialize_source(
        &ctx,
        first.id,
        TaskGraph::from_workflow(&definition)?,
        pinned.id,
        "recovery_fixture.command",
        SourceBoundary::Failed(ExecutionStatus::Timeout),
    ))
    .await?;

    let enforcement_id = first.root.enforcement.unwrap();
    assert!(EnforcementRepository::delete(&ctx.pool, enforcement_id).await?);
    let (operator, token) = recovery_operator(&ctx, "scheduled-shift@attune.local").await?;
    assign_recovery_grants(
        &ctx,
        operator,
        "scheduled_shift",
        json!([
            {"resource":"executions","actions":["read","recover"],"constraints":{"ids":[first.root.id]}}
        ]),
    )
    .await?;
    let preview = preview_as(&ctx, first.root.id, Some(&token)).await?;
    assert_eq!(preview["selected_task"], "send", "{preview}");
    RuleRepository::update(
        &ctx.pool,
        rule.id,
        UpdateRuleInput {
            owner_identity: Some(Patch::Set(operator)),
            ..Default::default()
        },
    )
    .await?;
    let acknowledged = [first.children[1].id];
    let (status, revoked) =
        confirm_as(&ctx, first.root.id, &preview, &acknowledged, Some(&token)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{revoked}");
    RuleRepository::update(
        &ctx.pool,
        rule.id,
        UpdateRuleInput {
            owner_identity: Some(Patch::Set(owner)),
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;
    let (status, body) =
        confirm_as(&ctx, first.root.id, &preview, &acknowledged, Some(&token)).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let execution = body["data"]["execution_id"].as_i64().unwrap();
    let recovered = ExecutionRepository::find_by_id(&ctx.pool, execution)
        .await?
        .unwrap();
    assert_eq!(recovered.executor, Some(owner));
    assert_eq!(recovered.config, Some(json!({"window":"early"})));
    assert_eq!(recovered.permission_set_refs, ["standard"]);
    assert_eq!(
        recovered.pack_release_digest,
        first.root.pack_release_digest
    );
    assert_eq!(recovered.enforcement, None);
    let later = ExecutionRepository::find_by_id(&ctx.pool, later.id)
        .await?
        .unwrap();
    assert_eq!(later.status, ExecutionStatus::Requested);
    assert_eq!(later.config, Some(json!({"window":"late"})));
    assert!(later.permission_set_refs.is_empty());
    let lineage = ctx
        .get(
            &format!("/api/v1/executions/{}/workflow-recovery", first.root.id),
            Some(&token),
        )
        .await?;
    assert_eq!(lineage.status(), StatusCode::OK);
    let lineage: Value = lineage.json().await?;
    assert!(lineage["data"]["recovered_by"].is_null());
    let audit = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some("execution.workflow_recovery_admitted".into()),
            resource_id: Some(execution),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(audit[0].actor_identity, Some(operator));
    let details = audit[0].details.as_ref().unwrap();
    assert_eq!(details["execution_owner"], owner);
    assert_eq!(details["rule_occurrence"]["rule_id"], rule.id);
    assert_eq!(details["rule_occurrence"]["enforcement_id"], enforcement_id);

    ctx.cleanup().await?;
    Ok(())
}
