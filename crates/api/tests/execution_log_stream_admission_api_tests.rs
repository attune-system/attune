use helpers::delegated;
mod helpers;

use std::time::Duration;

use attune_common::{
    models::enums::ExecutionStatus,
    repositories::{
        execution::{CreateExecutionInput, ExecutionRepository},
        execution_log_stream_lease::ExecutionLogStreamLeaseRepository,
        Create,
    },
};
use axum::http::StatusCode;
use helpers::{create_test_action, create_test_pack, TestContext};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn stream_fixture(ctx: &TestContext) -> Result<(i64, String)> {
    stream_fixture_kind(ctx, false).await
}

async fn stream_fixture_kind(ctx: &TestContext, protected: bool) -> Result<(i64, String)> {
    let pack = create_test_pack(
        &ctx.pool,
        &format!("stream_{}", uuid::Uuid::new_v4().simple()),
    )
    .await?;
    let action_ref = format!("{}.tail", pack.r#ref);
    let action = create_test_action(&ctx.pool, pack.id, &pack.r#ref, &action_ref).await?;
    if protected {
        use attune_common::repositories::action::{ActionRepository, UpdateActionInput};
        ActionRepository::update(
            &ctx.pool,
            action.id,
            UpdateActionInput {
                output_policy: Some(attune_common::output_policy::OutputPolicy {
                    stdout: Some(attune_common::output_policy::StdoutPolicy::Secret),
                    stderr: Some(attune_common::output_policy::OutputVisibility::Secret),
                    error: None,
                }),
                ..Default::default()
            },
        )
        .await?;
    }
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &attune_common::repositories::component_lifecycle::PackProjectionIds {
            actions: vec![action.id],
            ..Default::default()
        },
    )
    .await?;
    use attune_common::repositories::{
        executable_snapshot::ExecutableSnapshotRepository,
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        schema_contract::{BindingOwner, SchemaContractRepository},
    };
    let snapshot = ExecutableSnapshotRepository::resolve_for_action(&ctx.pool, action.id).await?;
    let mut tx = ctx.pool.begin().await?;
    let binding = SchemaContractRepository::materialize_action(&mut tx, &snapshot).await?;
    let identity = ctx.user.as_ref().expect("authenticated identity");
    let execution = ExecutionRepository::create_pinned(
        &mut *tx,
        CreateExecutionInput {
            action: Some(action.id),
            action_ref: action.r#ref.clone(),
            config: None,
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: Some(identity.id),
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Running,
            trace_tag: None,
            result: None,
            workflow_task: None,
            timeout_seconds: None,
        },
        &snapshot,
    )
    .await?;
    SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, execution.id, &binding)
        .await?;
    tx.commit().await?;
    let set = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!("fixture.stream_read_{}", execution.id),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::json!([{"resource":"executions","actions": if protected { vec!["read", "decrypt"] } else { vec!["read"] },
            "constraints":{"ids":[execution.id]}}]),
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: set.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    let token = ctx
        .token()
        .expect("authenticated identity token")
        .to_owned();
    Ok((execution.id, token))
}

#[derive(Clone, Copy)]
enum LogAccess {
    Disabled,
    ReadOnly,
    Named,
    StandardOnly,
    Standard,
}

async fn bound_stream_fixture(
    ctx: &TestContext,
    access: LogAccess,
    protected: bool,
) -> Result<(i64, String)> {
    bound_stream_fixture_with_policy(
        ctx,
        access,
        if protected {
            attune_common::output_policy::OutputPolicy {
                stdout: Some(attune_common::output_policy::StdoutPolicy::Secret),
                stderr: Some(attune_common::output_policy::OutputVisibility::Secret),
                error: None,
            }
        } else {
            Default::default()
        },
    )
    .await
}

async fn bound_stream_fixture_with_policy(
    ctx: &TestContext,
    access: LogAccess,
    output_policy: attune_common::output_policy::OutputPolicy,
) -> Result<(i64, String)> {
    use attune_common::{
        auth::jwt::{generate_delegated_execution_token, STANDARD_EXECUTION_ACCESS_REF},
        repositories::{
            action::{ActionRepository, CreateActionInput},
            executable_snapshot::ExecutableSnapshotRepository,
            identity::{
                CreatePermissionAssignmentInput, CreatePermissionSetInput,
                PermissionAssignmentRepository, PermissionSetRepository,
            },
            schema_contract::{BindingOwner, SchemaContractRepository},
        },
    };
    let pack = create_test_pack(
        &ctx.pool,
        &format!("optin_{}", uuid::Uuid::new_v4().simple()),
    )
    .await?;
    let action = ActionRepository::create(
        &ctx.pool,
        CreateActionInput {
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            output_policy,
            output_format: Default::default(),
            r#ref: format!("{}.tail", pack.r#ref),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Ad-hoc log caller".into(),
            description: None,
            entrypoint: Some("main.py".into()),
            runtime: None,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: serde_json::json!({}),
            worker_selector: serde_json::json!({}),
            worker_tolerations: serde_json::json!([]),
            worker_affinity: serde_json::json!({}),
            param_schema: None,
            out_schema: None,
            is_adhoc: true,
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
    helpers::activate_test_pack_release(&ctx.pool, &pack).await?;
    let identity = ctx.user.as_ref().expect("authenticated identity");
    let reference = format!("fixture.log_optin_{}", uuid::Uuid::new_v4().simple());
    let selected = match access {
        LogAccess::Disabled => Vec::new(),
        LogAccess::ReadOnly | LogAccess::Named => vec![reference.clone()],
        LogAccess::StandardOnly => vec![STANDARD_EXECUTION_ACCESS_REF.to_owned()],
        LogAccess::Standard => vec![STANDARD_EXECUTION_ACCESS_REF.to_owned(), reference.clone()],
    };
    let mut tx = ctx.pool.begin().await?;
    let snapshot = ExecutableSnapshotRepository::resolve_for_action(&mut *tx, action.id).await?;
    let binding = SchemaContractRepository::materialize_action(&mut tx, &snapshot).await?;
    let execution = ExecutionRepository::create_pinned(
        &mut *tx,
        CreateExecutionInput {
            action: Some(action.id),
            action_ref: action.r#ref.clone(),
            executor: Some(identity.id),
            permission_set_refs: selected.clone(),
            status: ExecutionStatus::Requested,
            ..Default::default()
        },
        &snapshot,
    )
    .await?;
    SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, execution.id, &binding)
        .await?;
    // Both fixtures' real owner has this authority. Only opt-in selects it for the token.
    let set = PermissionSetRepository::create(
        &mut *tx,
        CreatePermissionSetInput {
            r#ref: reference,
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::json!([{"resource":"executions","actions": if matches!(access, LogAccess::ReadOnly) { vec!["read"] } else { vec!["read","decrypt"] },
            "constraints":{"ids":[execution.id]}}]),
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &mut *tx,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: set.id,
        },
    )
    .await?;
    attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
        &mut tx,
        execution.id,
        None,
    )
    .await?;
    let attempt = delegated::start(&mut tx, execution.id).await?;
    tx.commit().await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    let token = generate_delegated_execution_token(
        identity.id,
        execution.id,
        &action.r#ref,
        &ctx.state.jwt_config,
        300,
        &selected,
        std::slice::from_ref(&action.r#ref),
        attempt,
    )?;
    Ok((execution.id, token))
}

#[tokio::test]
async fn empty_ref_execution_token_cannot_stream_validly_bound_own_logs() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture(&ctx, LogAccess::Disabled, true).await?;
    for stream in ["stdout", "stderr"] {
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/{stream}/stream"),
                Some(&token),
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "output policy must not grant an empty-ref workload API access"
        );
        drop(response.into_response());
    }
    wait_for_no_leases(&ctx).await?;
    Ok(())
}

#[tokio::test]
async fn read_only_and_standard_only_tokens_cannot_decrypt_protected_logs() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    for access in [LogAccess::ReadOnly, LogAccess::StandardOnly] {
        let (id, token) = bound_stream_fixture(&ctx, access, true).await?;
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/stdout/stream"),
                Some(&token),
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "Protected logs retain explicit execution read/decrypt and output-origin checks"
        );
    }
    wait_for_no_leases(&ctx).await?;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn selected_api_permissions_do_not_make_public_channels_require_decrypt() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture(&ctx, LogAccess::ReadOnly, false).await?;
    for stream in ["stdout", "stderr"] {
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/{stream}/stream"),
                Some(&token),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response.into_response());
        wait_for_no_leases(&ctx).await?;
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn early_public_stderr_subscription_does_not_require_secret_stdout_access() -> Result<()> {
    use attune_common::{
        output_policy::{OutputPolicy, OutputVisibility, StdoutPolicy},
        repositories::{
            identity::{IdentityRepository, UpdateIdentityInput},
            Update,
        },
    };
    use futures::StreamExt;
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture_with_policy(
        &ctx,
        LogAccess::ReadOnly,
        OutputPolicy {
            stdout: Some(StdoutPolicy::Secret),
            stderr: Some(OutputVisibility::Public),
            error: None,
        },
    )
    .await?;
    assert!(
        attune_common::repositories::runtime_read::RuntimeReadRepository::source_admission(
            &ctx.pool, id
        )
        .await?
        .is_none(),
        "exercise delegated discovery without a recorded admission"
    );
    let response = ctx
        .get(
            &format!("/api/v1/executions/{id}/logs/stderr/stream"),
            Some(&token),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_response().into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(10), body.next())
        .await?
        .unwrap()?;
    assert!(
        String::from_utf8_lossy(&chunk).contains("Log allocation pending"),
        "delegated log discovery should use protected framing before allocation"
    );
    assert_eq!(
        ctx.get(
            &format!("/api/v1/executions/{id}/logs/stdout/stream"),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let identity = ctx.user.as_ref().unwrap().id;
    IdentityRepository::update(
        &ctx.pool,
        identity,
        UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    let chunk = tokio::time::timeout(Duration::from_secs(10), body.next())
        .await?
        .unwrap()?;
    assert!(
        String::from_utf8_lossy(&chunk).contains("event: error"),
        "channel-scoped guard must still reauthorize the delegated reader"
    );
    drop(body);
    wait_for_no_leases(&ctx).await?;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn opted_in_execution_log_token_is_narrow_and_requires_active_owner() -> Result<()> {
    use attune_common::repositories::{
        identity::{IdentityRepository, UpdateIdentityInput},
        Update,
    };
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture(&ctx, LogAccess::Named, true).await?;
    let (other, _) = bound_stream_fixture(&ctx, LogAccess::Named, true).await?;
    let response = ctx
        .get(
            &format!("/api/v1/executions/{id}/logs/stdout/stream"),
            Some(&token),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response.into_response());
    wait_for_no_leases(&ctx).await?;
    assert_eq!(
        ctx.get(
            &format!("/api/v1/executions/{other}/logs/stdout/stream"),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let identity = ctx.user.as_ref().unwrap().id;
    IdentityRepository::update(
        &ctx.pool,
        identity,
        UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    assert_eq!(
        ctx.get(
            &format!("/api/v1/executions/{id}/logs/stdout/stream"),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );
    wait_for_no_leases(&ctx).await?;
    Ok(())
}

#[tokio::test]
async fn standard_and_explicit_log_decrypt_access_remain_scoped_to_own_execution() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture(&ctx, LogAccess::Standard, true).await?;
    let (other, _) = bound_stream_fixture(&ctx, LogAccess::Standard, true).await?;
    for stream in ["stdout", "stderr"] {
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/{stream}/stream"),
                Some(&token),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response.into_response());
        wait_for_no_leases(&ctx).await?;
        assert_eq!(
            ctx.get(
                &format!("/api/v1/executions/{other}/logs/{stream}/stream"),
                Some(&token),
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    wait_for_no_leases(&ctx).await?;
    Ok(())
}

#[tokio::test]
async fn empty_ref_denial_precedes_log_stream_lease_admission() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(1, 1)
        .await?
        .with_auth()
        .await?;
    let (id, token) = bound_stream_fixture(&ctx, LogAccess::Disabled, true).await?;
    let (occupied, reader) = stream_fixture(&ctx).await?;
    let open = ctx
        .get(
            &format!("/api/v1/executions/{occupied}/logs/stdout/stream"),
            Some(&reader),
        )
        .await?;
    assert_eq!(open.status(), StatusCode::OK);
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&ctx.pool).await?,
        1
    );
    assert_eq!(
        ctx.get(
            &format!("/api/v1/executions/{id}/logs/stdout/stream"),
            Some(&token),
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN,
        "missing opt-in must be denied before a saturated stream limit returns 429"
    );
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&ctx.pool).await?,
        1
    );
    drop(open.into_response());
    wait_for_no_leases(&ctx).await?;
    Ok(())
}

async fn wait_for_no_leases(ctx: &TestContext) -> Result<()> {
    for _ in 0..50 {
        if ExecutionLogStreamLeaseRepository::active_count(&ctx.pool).await? == 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err("execution log stream lease was not released".into())
}

#[tokio::test]
async fn inline_stdout_stream_reports_only_availability() -> Result<()> {
    use attune_common::{
        models::{
            ArtifactClassification, ArtifactType, ArtifactVisibility, LogStreamBackend, OwnerType,
            RetentionPolicyType,
        },
        repositories::{
            artifact::{ArtifactRepository, ArtifactVersionRepository, CreateArtifactInput},
            execution::UpdateExecutionInput,
            file_evidence_retention::FileEvidenceRetentionRepository,
            log_stream::LogStreamRepository,
            FindById, Update,
        },
    };
    use futures::StreamExt;
    let ctx = TestContext::new_with_stream_limits(2, 2)
        .await?
        .with_auth()
        .await?;
    let (id, token) = stream_fixture(&ctx).await?;
    let execution = ExecutionRepository::get_by_id(&ctx.pool, id).await?;
    let mut tx = ctx.pool.begin().await?;
    FileEvidenceRetentionRepository::lock_capture(&mut tx).await?;
    let parent = ArtifactRepository::create_or_get(
        &mut tx,
        CreateArtifactInput {
            r#ref: format!("{}.stdout.log", execution.action_ref),
            scope: OwnerType::Action,
            owner: execution.action_ref.clone(),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::RuntimeLog,
            retention_policy: RetentionPolicyType::Days,
            retention_limit: 7,
            name: None,
            description: None,
            content_type: Some("text/plain".into()),
            data: None,
        },
    )
    .await?;
    tx.commit().await?;
    let old_version = ArtifactVersionRepository::create_log_pending(
        &ctx.pool,
        parent.id,
        &parent.r#ref,
        LogStreamBackend::SharedFile,
        "text/plain".into(),
        Some(id),
        None,
        Some("legacy-fixture".into()),
    )
    .await?;
    assert!(old_version.version <= i64::from(i32::MAX));
    assert!(old_version.meta.is_none());
    LogStreamRepository::create_with_backend(
        &ctx.pool,
        old_version.id,
        LogStreamBackend::SharedFile,
        1024,
        100,
    )
    .await?;
    let path = format!("/api/v1/executions/{id}/logs/stdout/stream");
    let response = ctx.get(&path, Some(&token)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut open_stream = response.into_response().into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(5), open_stream.next())
        .await?
        .unwrap()?;
    assert!(String::from_utf8_lossy(&chunk).contains("Log stream found"));
    ExecutionRepository::update(
        &ctx.pool,
        id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Completed),
            result: Some(serde_json::json!({
                "stdout": "fixture result body",
                "runtime_log_capture": {"stdout": "inline", "stderr": "empty"}
            })),
            ..Default::default()
        },
    )
    .await?;

    let chunk = tokio::time::timeout(Duration::from_secs(5), open_stream.next())
        .await?
        .unwrap()?;
    assert!(String::from_utf8_lossy(&chunk).contains("event: attempt_replaced"));
    drop(open_stream);
    wait_for_no_leases(&ctx).await?;

    for (suffix, event) in [
        ("", "event: inline"),
        ("?offset=1", "inline_stdout_offset_beyond_end"),
    ] {
        let response = ctx.get(&format!("{path}{suffix}"), Some(&token)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let text = tokio::time::timeout(Duration::from_secs(5), response.text()).await??;
        assert!(text.contains(event), "{text}");
        assert!(!text.contains("fixture result body"));
    }

    let response = ctx
        .get(&format!("/api/v1/executions/{id}"), Some(&token))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let detail: serde_json::Value = response.json().await?;
    assert_eq!(detail["data"]["log_delivery"]["stdout"]["state"], "inline");
    assert!(detail["data"]["log_delivery"]["stdout"]["artifact_version"].is_null());
    assert_eq!(detail["data"]["result"]["stdout"], "fixture result body");
    assert!(
        ArtifactVersionRepository::find_by_id(&ctx.pool, old_version.id)
            .await?
            .is_some()
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn protected_inline_stdout_notice_is_fenced_by_shutdown() -> Result<()> {
    use attune_common::repositories::{execution::UpdateExecutionInput, Update};
    use futures::{FutureExt, StreamExt};
    use std::panic::AssertUnwindSafe;

    let ctx = TestContext::new_with_stream_limits(1, 1)
        .await?
        .with_auth()
        .await?;
    let result = AssertUnwindSafe(async {
        let (id, token) = bound_stream_fixture(&ctx, LogAccess::Named, false).await?;
        let path = format!("/api/v1/executions/{id}/logs/stdout/stream");
        let response = ctx.get(&path, Some(&token)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_response().into_body().into_data_stream();
        let waiting = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await?
            .expect("initial waiting event")?;
        assert!(String::from_utf8_lossy(&waiting).contains("Log allocation pending"));

        ExecutionRepository::update(
            &ctx.pool,
            id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Completed),
                result: Some(serde_json::json!({
                    "stdout": "fixture result body",
                    "runtime_log_capture": {"stdout": "inline", "stderr": "empty"}
                })),
                ..Default::default()
            },
        )
        .await?;
        ctx.state.execution_log_streams.begin_shutdown();

        let event = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await?
            .expect("terminal shutdown event")?;
        let event = String::from_utf8_lossy(&event);
        assert!(event.contains("server_shutting_down"), "{event}");
        assert!(!event.contains("event: inline"), "{event}");
        assert!(tokio::time::timeout(Duration::from_secs(5), body.next())
            .await?
            .is_none());
        drop(body);
        wait_for_no_leases(&ctx).await?;
        Ok(())
    })
    .catch_unwind()
    .await;
    let cleanup = ctx.cleanup().await;
    match result {
        Ok(result) => result.and(cleanup.map_err(Into::into)),
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("Execution log fixture cleanup failed: {error}");
            }
            std::panic::resume_unwind(panic)
        }
    }
}

#[tokio::test]
async fn route_returns_429_and_dropping_sse_body_releases_lease() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(2, 1)
        .await?
        .with_auth()
        .await?;
    let (execution_id, token) = stream_fixture(&ctx).await?;
    let path = format!("/api/v1/executions/{execution_id}/logs/stdout/stream");

    let first = ctx.get(&path, Some(&token)).await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&ctx.pool).await?,
        1
    );

    let rejected = ctx.get(&path, Some(&token)).await?;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rejected.headers()["retry-after"], "1");
    let body: serde_json::Value = rejected.json().await?;
    assert_eq!(body["code"], "TOO_MANY_REQUESTS");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("close another stream"));

    drop(first.into_response());
    wait_for_no_leases(&ctx).await?;

    let replacement = ctx.get(&path, Some(&token)).await?;
    assert_eq!(replacement.status(), StatusCode::OK);
    drop(replacement.into_response());
    wait_for_no_leases(&ctx).await?;
    Ok(())
}

#[tokio::test]
async fn server_shutdown_waits_for_reconnect_and_lease_release() -> Result<()> {
    let ctx = TestContext::new_with_stream_limits(1, 1)
        .await?
        .with_auth()
        .await?;
    let (execution_id, token) = stream_fixture(&ctx).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = attune_api::server::Server::new(ctx.state.clone());
    let mut server_task = tokio::spawn(server.run_with_listener(listener));
    let response = reqwest::Client::new()
        .get(format!(
            "http://{address}/api/v1/executions/{execution_id}/logs/stdout/stream"
        ))
        .bearer_auth(token)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let mut release_blocker = ctx.pool.begin().await?;
    sqlx::query("SELECT id FROM execution_log_stream_lease FOR UPDATE")
        .fetch_one(&mut *release_blocker)
        .await?;

    ctx.state.execution_log_streams.begin_shutdown();
    let body = tokio::time::timeout(Duration::from_secs(1), response.text()).await??;
    assert!(body.contains("event: error"));
    assert!(body.contains("server_shutting_down"));
    assert!(body.contains("reconnect using the last event ID"));

    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut server_task)
            .await
            .is_err()
    );
    release_blocker.rollback().await?;
    tokio::time::timeout(Duration::from_secs(1), &mut server_task).await???;
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&ctx.pool).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn terminal_empty_logs_finish_without_stream_rows_on_both_reader_paths() -> Result<()> {
    use attune_common::repositories::{execution::UpdateExecutionInput, Update};
    for protected in [false, true] {
        let ctx = TestContext::new_with_stream_limits(4, 4)
            .await?
            .with_auth()
            .await?;
        let (id, token) = stream_fixture_kind(&ctx, protected).await?;
        for status in [
            ExecutionStatus::Completed,
            ExecutionStatus::Failed,
            ExecutionStatus::Cancelled,
            ExecutionStatus::Timeout,
        ] {
            ExecutionRepository::update(&ctx.pool, id, UpdateExecutionInput {
                status: Some(status), result: Some(serde_json::json!({"runtime_log_capture":{"stdout":"empty","stderr":"empty"}})),
                ..Default::default()
            }).await?;
            for stream in ["stdout", "stderr"] {
                let response = ctx
                    .get(
                        &format!("/api/v1/executions/{id}/logs/{stream}/stream"),
                        Some(&token),
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let text = tokio::time::timeout(Duration::from_secs(5), response.text()).await??;
                assert!(
                    text.contains("event: done"),
                    "protected={protected}, {status:?}: {text}"
                );
                assert!(!text.contains("event: error"), "{text}");
                let response = ctx
                    .get(
                        &format!("/api/v1/executions/{id}/logs/{stream}/stream?offset=1"),
                        Some(&token),
                    )
                    .await?;
                let text = tokio::time::timeout(Duration::from_secs(5), response.text()).await??;
                assert!(text.contains("event: error"), "{text}");
                assert!(!text.contains("event: done"), "{text}");
                wait_for_no_leases(&ctx).await?;
            }
        }
        wait_for_no_leases(&ctx).await?;
        ctx.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_or_incomplete_capture_never_becomes_successful_empty_output() -> Result<()> {
    use attune_common::repositories::{execution::UpdateExecutionInput, Update};
    for protected in [false, true] {
        let ctx = TestContext::new_with_stream_limits(2, 2)
            .await?
            .with_auth()
            .await?;
        let (id, token) = stream_fixture_kind(&ctx, protected).await?;
        for result in [
            serde_json::json!({}),
            serde_json::json!({"logs_incomplete":true,"runtime_log_capture":{"stdout":"incomplete"}}),
        ] {
            ExecutionRepository::update(
                &ctx.pool,
                id,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Failed),
                    result: Some(result),
                    ..Default::default()
                },
            )
            .await?;
            let response = ctx
                .get(
                    &format!("/api/v1/executions/{id}/logs/stdout/stream"),
                    Some(&token),
                )
                .await?;
            let text = tokio::time::timeout(Duration::from_secs(10), response.text()).await??;
            assert!(text.contains("event: error"), "{text}");
            assert!(!text.contains("event: done"), "{text}");
        }
        wait_for_no_leases(&ctx).await?;
        ctx.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn incomplete_sibling_does_not_erase_positive_empty_stream_evidence() -> Result<()> {
    use attune_common::repositories::{execution::UpdateExecutionInput, Update};
    for sensitive in [false, true] {
        let ctx = TestContext::new_with_stream_limits(2, 2)
            .await?
            .with_auth()
            .await?;
        let (id, token) = stream_fixture_kind(&ctx, sensitive).await?;
        ExecutionRepository::update(&ctx.pool,id,UpdateExecutionInput {
            status:Some(ExecutionStatus::Completed),
            result:Some(serde_json::json!({"logs_incomplete":true,"runtime_log_capture":{"stdout":"empty","stderr":"incomplete"}})),
            ..Default::default()
        }).await?;
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/stdout/stream"),
                Some(&token),
            )
            .await?;
        let text = tokio::time::timeout(Duration::from_secs(10), response.text()).await??;
        assert!(text.contains("event: done"), "{text}");
        assert!(!text.contains("event: error"), "{text}");
        let response = ctx
            .get(
                &format!("/api/v1/executions/{id}/logs/stderr/stream"),
                Some(&token),
            )
            .await?;
        let text = tokio::time::timeout(Duration::from_secs(10), response.text()).await??;
        assert!(text.contains("event: error"), "{text}");
        assert!(!text.contains("event: done"), "{text}");
        wait_for_no_leases(&ctx).await?;
        ctx.cleanup().await?;
    }
    Ok(())
}
