mod helpers;

use attune_api::authz::AuthorizationService;
use attune_common::{
    auth::WorkerTokenProvider,
    models::enums::{
        ArtifactClassification, ArtifactType, ArtifactVisibility, OwnerType, RetentionPolicyType,
    },
    repositories::{
        artifact::{ArtifactRepository, CreateArtifactInput},
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        runtime::{CreateRuntimeInput, RuntimeRepository},
        trigger::{CreateSensorInput, SensorRepository},
        Create,
    },
};
use axum::http::StatusCode;
use futures::FutureExt;
use serde_json::{json, Value};
use std::panic::{resume_unwind, AssertUnwindSafe};

use helpers::TestContext;

struct SensorLogFixture {
    ctx: TestContext,
    pack: attune_common::models::Pack,
    sensor: attune_common::models::Sensor,
    workload: attune_common::models::OwnedSensorWorkload,
    manager: WorkerTokenProvider,
    binding: i64,
    artifact: attune_common::models::Artifact,
}

async fn finish_sensor_fixture<T>(
    ctx: TestContext,
    outcome: std::thread::Result<helpers::Result<T>>,
) -> helpers::Result<T> {
    let cleanup = ctx.cleanup().await;
    match outcome {
        Ok(Ok(value)) => cleanup.map(|()| value),
        Ok(Err(error)) => {
            if let Err(cleanup_error) = cleanup {
                eprintln!("Sensor log fixture cleanup failed: {cleanup_error}");
            }
            Err(error)
        }
        Err(panic) => {
            if let Err(cleanup_error) = cleanup {
                eprintln!("Sensor log fixture cleanup failed: {cleanup_error}");
            }
            resume_unwind(panic)
        }
    }
}

async fn sensor_log_fixture() -> helpers::Result<SensorLogFixture> {
    use attune_common::repositories::{
        component_lifecycle::PackProjectionIds,
        pack::PackRepository,
        runtime::{CreateWorkerInput, WorkerRepository},
        sensor_schema::SensorSchemaRepository,
    };
    let mut ctx = TestContext::new().await?;
    let setup = AssertUnwindSafe(async {
        ctx.authenticate().await?;
        let identity = ctx.user.as_ref().unwrap().id;
        let pack = helpers::create_test_pack(&ctx.pool, "c_sensor_tail").await?;
        PackRepository::set_installed_by(&ctx.pool, pack.id, identity).await?;
        let runtime = RuntimeRepository::create(
            &ctx.pool,
            CreateRuntimeInput {
                r#ref: format!("{}.native", pack.r#ref),
                pack: Some(pack.id),
                pack_ref: Some(pack.r#ref.clone()),
                name: "native".into(),
                description: None,
                aliases: vec![],
                distributions: json!({}),
                installation: None,
                execution_config: json!({}),
                auto_detected: false,
                detection_config: json!({}),
            },
        )
        .await?;
        let sensor = SensorRepository::create(
            &ctx.pool,
            CreateSensorInput {
                r#ref: format!("{}.tail", pack.r#ref),
                pack: Some(pack.id),
                pack_ref: Some(pack.r#ref.clone()),
                label: "Tail receipt consumer".into(),
                description: None,
                entrypoint: "tail".into(),
                runtime: runtime.id,
                runtime_ref: runtime.r#ref.clone(),
                runtime_version_constraint: None,
                enabled: true,
                param_schema: Some(json!({"credential":{"type":"string","secret":true}})),
                config: Some(json!({"credential":"c-tail-protected-input"})),
                worker_selector: json!({}),
                worker_tolerations: json!([]),
                worker_affinity: json!({}),
                log_retention_policy: None,
                log_retention_limit: None,
                artifact_retention_policy: None,
                artifact_retention_limit: None,
            },
        )
        .await?;
        helpers::activate_test_pack_release_with_projections(
            &ctx.pool,
            &pack,
            &PackProjectionIds {
                runtimes: vec![runtime.id],
                sensors: vec![sensor.id],
                ..Default::default()
            },
        )
        .await?;
        let manager =
            WorkerTokenProvider::new(identity, "unregistered", (*ctx.state.jwt_config).clone());
        let worker = WorkerRepository::register_incarnation(
            &ctx.pool,
            CreateWorkerInput {
                name: "c-sensor-tail-worker".into(),
                worker_type: attune_common::models::WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: Some(attune_common::models::WorkerStatus::Active),
                capabilities: Some(json!({})),
                meta: None,
            },
            attune_common::models::WorkerRole::Sensor,
            manager.instance_id(),
        )
        .await?;
        manager.set_worker_id(worker.id.to_string());
        let workload =
            admit_sensor_fixture_workload(&ctx, sensor.id, worker.id, manager.instance_id())
                .await?;
        let (binding, _, _) =
            SensorSchemaRepository::find(&ctx.pool, workload.workload_id, workload.generation)
                .await?
                .unwrap();
        let artifact = ArtifactRepository::create(
            &ctx.pool,
            CreateArtifactInput {
                r#ref: format!("sensor.{}.stdout", sensor.r#ref),
                scope: OwnerType::Sensor,
                owner: sensor.r#ref.clone(),
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::RuntimeLog,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 4,
                name: None,
                description: None,
                content_type: Some("text/plain".into()),
                data: None,
            },
        )
        .await?;
        Ok((pack, sensor, workload, manager, binding, artifact))
    })
    .catch_unwind()
    .await;
    let (pack, sensor, workload, manager, binding, artifact) = match setup {
        Ok(Ok(fixture)) => fixture,
        Ok(Err(error)) => return finish_sensor_fixture(ctx, Ok(Err(error))).await,
        Err(panic) => return finish_sensor_fixture(ctx, Err(panic)).await,
    };
    Ok(SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        manager,
        binding,
        artifact,
    })
}

async fn admit_sensor_fixture_workload(
    ctx: &TestContext,
    sensor_id: i64,
    worker_id: i64,
    worker_instance: uuid::Uuid,
) -> helpers::Result<attune_common::models::OwnedSensorWorkload> {
    use attune_common::repositories::{
        file_evidence_retention::FileEvidenceRetentionRepository,
        schema_type::SchemaTypeRepository,
        sensor_schema::SensorSchemaRepository,
        sensor_workload::{
            AcquireSensorWorkloadInput, AcquireSensorWorkloadOutcome, SensorWorkloadRepository,
        },
    };
    let lease = match SensorWorkloadRepository::acquire_or_renew(
        &ctx.pool,
        AcquireSensorWorkloadInput {
            sensor_id,
            worker_id,
            worker_instance,
            lease_seconds: 300,
        },
    )
    .await?
    {
        AcquireSensorWorkloadOutcome::Acquired(lease) => lease,
        _ => panic!("sensor tail fixture lease unavailable"),
    };
    let workload = SensorWorkloadRepository::begin_process(&ctx.pool, lease)
        .await?
        .unwrap();
    let mut tx = ctx.pool.begin().await?;
    FileEvidenceRetentionRepository::lock_capture(&mut tx).await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    SensorSchemaRepository::admit(
        &mut tx,
        &workload,
        ctx.state.config.security.encryption_key.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(workload)
}

#[tokio::test]
async fn sensor_artifacts_bind_file_delivery_and_log_reads_to_the_owning_workload(
) -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(sensor_artifact_delivery_case(&fixture))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

async fn sensor_artifact_delivery_case(fixture: &SensorLogFixture) -> helpers::Result<()> {
    use attune_common::auth::jwt::{
        generate_sensor_token_with_cache_authority_and_workload_fence, validate_token,
    };
    use attune_common::blob_store::{body_from_bytes, sha256, ObjectKey};
    use attune_common::repositories::{
        artifact::ArtifactVersionRepository, log_stream::LogStreamRepository,
        sensor_schema::SensorSchemaRepository,
    };
    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        binding,
        artifact,
        manager,
    } = fixture;
    let credential = |reference: &str, fence| {
        generate_sensor_token_with_cache_authority_and_workload_fence(
            ctx.user.as_ref().unwrap().id,
            reference,
            vec![],
            Some(&pack.r#ref),
            &[],
            &[],
            fence,
            &ctx.state.jwt_config,
            Some(120),
        )
    };
    let own_token = credential(&sensor.r#ref, workload.fence())?;
    let mut tx = ctx.pool.begin().await?;
    let log = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        "text/plain".into(),
        None,
        None,
        None,
    )
    .await?;
    SensorSchemaRepository::attach_log_version(&mut tx, log.id, *binding).await?;
    const CONTENT: &str = "sensor workload log\n";
    let key = ObjectKey::new(log.object_key.as_deref().unwrap())?;
    let stored = ctx
        .state
        .blob_store
        .put(
            &key,
            body_from_bytes(axum::body::Bytes::from_static(CONTENT.as_bytes())),
            sha256(CONTENT.as_bytes()),
        )
        .await?;
    assert!(ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut tx,
        log.id,
        stored.provider_version.as_stored(),
        stored.size as i64,
        &hex::encode(stored.sha256),
    )
    .await?
    .is_some());
    assert!(ArtifactVersionRepository::mark_log_ready(&mut *tx, log.id)
        .await?
        .is_some());
    tx.commit().await?;
    let other_token = credential("other.sensor", workload.fence())?;
    let input = CreateArtifactInput {
        r#ref: format!("{}.progress", sensor.r#ref),
        scope: OwnerType::Sensor,
        owner: sensor.r#ref.clone(),
        r#type: ArtifactType::Progress,
        visibility: ArtifactVisibility::Private,
        classification: ArtifactClassification::General,
        retention_policy: RetentionPolicyType::Versions,
        retention_limit: 10,
        name: None,
        description: None,
        content_type: None,
        data: None,
    };
    let progress = ArtifactRepository::create(&ctx.pool, input.clone()).await?;
    let foreign = ArtifactRepository::create(
        &ctx.pool,
        CreateArtifactInput {
            r#ref: format!("{}.foreign_progress", sensor.r#ref),
            owner: "other.sensor".into(),
            ..input
        },
    )
    .await?;
    for (reference, expected) in [
        (&progress.r#ref, StatusCode::BAD_REQUEST),
        (&foreign.r#ref, StatusCode::FORBIDDEN),
    ] {
        let response = ctx
            .post(
                &format!("/api/v1/artifacts/ref/{reference}/versions/file"),
                json!({"type":"file_text"}),
                Some(&own_token),
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    let progress_url = format!("/api/v1/artifacts/{}/progress", progress.id);
    let entry = json!({"count":1});
    let denied = ctx
        .post(
            &format!("/api/v1/artifacts/{}/progress", foreign.id),
            json!({"entry":entry}),
            Some(&own_token),
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let appended = ctx
        .post(&progress_url, json!({"entry":entry}), Some(&own_token))
        .await?;
    assert_eq!(appended.status(), StatusCode::OK);
    let payload: Value = appended.json().await?;
    assert_eq!(payload["data"]["id"], progress.id);
    assert!(payload["data"].get("data").is_none_or(Value::is_null));
    let updated = ArtifactRepository::find_by_id(&ctx.pool, progress.id)
        .await?
        .unwrap();
    assert_eq!(updated.data, Some(json!([entry])));
    for (token, expected) in [
        (
            &own_token,
            "Sensor log secret disclosure requires retained identity access",
        ),
        (&other_token, "Sensor log is outside the credential scope"),
    ] {
        let user = attune_api::auth::middleware::AuthenticatedUser {
            claims: validate_token(token, &ctx.state.jwt_config)?,
        };
        let denied = attune_api::secret_disclosure::authorize_sensor_runtime_log(
            &ctx.state,
            &user,
            log.id,
            &sensor.r#ref,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(denied, attune_api::middleware::ApiError::Forbidden(ref message) if message == expected),
            "{denied}"
        );
    }
    let download = format!(
        "/api/v1/artifacts/{}/versions/{}/download",
        artifact.id, log.version
    );
    grant_fixture_log_read(fixture).await?;
    // Pack-scoped diagnostics require a retained identity with decrypt authority.
    let owner_log = ctx.get(&download, ctx.token()).await?;
    let status = owner_log.status();
    let body = owner_log.text().await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, CONTENT);
    let own_log = ctx.get(&download, Some(&own_token)).await?;
    assert_eq!(own_log.status(), StatusCode::NOT_FOUND);
    let other_log = ctx.get(&download, Some(&other_token)).await?;
    assert_eq!(other_log.status(), StatusCode::UNAUTHORIZED);

    let mut tx = ctx.pool.begin().await?;
    let live = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        "text/plain".into(),
        None,
        None,
        None,
    )
    .await?;
    SensorSchemaRepository::attach_log_version(&mut tx, live.id, *binding).await?;
    LogStreamRepository::create_with_backend_with_conn(
        &mut tx,
        live.id,
        attune_common::models::LogStreamBackend::ObjectSegments,
        1024,
        1000,
    )
    .await?;
    tx.commit().await?;
    let app = attune_api::server::Server::new(ctx.state.clone()).router();
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    assert!(
        LogStreamRepository::find_by_artifact_version(&ctx.pool, log.id)
            .await?
            .is_none()
    );
    let log_path = log.file_path.as_deref().unwrap();
    let deleted = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/v1/internal/files/{log_path}"))
                .header("authorization", format!("Bearer {}", ctx.token().unwrap()))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(deleted.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        axum::body::to_bytes(deleted.into_body(), 256).await?,
        "Runtime logs require their dedicated delivery endpoints"
    );
    let appended = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/logs/{}/segments/0", live.id))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::from(CONTENT))?,
        )
        .await?;
    assert_eq!(appended.status(), StatusCode::CREATED);
    for path in [
        format!(
            "/api/v1/artifacts/{}/versions/{}/download",
            artifact.id, live.version
        ),
        format!("/api/v1/artifacts/{}/download", artifact.id),
    ] {
        let allowed = ctx.get(&path, ctx.token()).await?;
        assert_eq!(allowed.status(), StatusCode::OK);
        assert_eq!(allowed.text().await?, CONTENT);
        let denied = ctx.get(&path, Some(&other_token)).await?;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }

    let mut snapshots = Vec::new();
    for (uri, range, content) in [
        (
            format!(
                "/api/v1/artifacts/{}/versions/{}/download",
                artifact.id, live.version
            ),
            Some("bytes=0-5"),
            "sensor",
        ),
        (
            format!("/api/v1/artifacts/{}/download", artifact.id),
            None,
            CONTENT,
        ),
    ] {
        let mut request =
            Request::get(uri).header("authorization", format!("Bearer {}", ctx.token().unwrap()));
        if let Some(range) = range {
            request = request.header("range", range);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        let expected = if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        snapshots.push((response.into_body(), content));
    }
    let appended = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/logs/{}/segments/1", live.id))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::from("later bytes"))?,
        )
        .await?;
    assert_eq!(appended.status(), StatusCode::CREATED);
    let sealed = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/internal/logs/{}/seal", live.id))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::empty())?,
        )
        .await?;
    let status = sealed.status();
    let detail = axum::body::to_bytes(sealed.into_body(), 4096).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&detail)
    );
    for (body, content) in snapshots {
        assert_eq!(axum::body::to_bytes(body, content.len()).await?, content);
    }
    use attune_common::audit::{
        event_type,
        repository::{AuditEventFilters, AuditRepository},
    };
    ctx.flush_audit().await?;
    let audits = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some(event_type::artifact::DOWNLOADED.into()),
            resource_type: Some("artifact".into()),
            resource_id: Some(artifact.id),
            ..Default::default()
        },
    )
    .await?;
    let mut snapshot_sizes = Vec::new();
    for event in audits {
        if let Some(details) = event.details.filter(|json| json["version_id"] == live.id) {
            assert_eq!(details["delivery"], "live_snapshot");
            snapshot_sizes.push(details["bytes_delivered"].as_u64().unwrap());
        }
    }
    snapshot_sizes.sort_unstable();
    assert_eq!(
        snapshot_sizes,
        [
            6,
            CONTENT.len() as u64,
            CONTENT.len() as u64,
            CONTENT.len() as u64
        ]
    );
    let endpoint = "/api/v1/artifacts/ref/sensor_file_fixture/versions/file";
    let denied = ctx
        .post(
            endpoint,
            json!({"scope":"sensor","owner":"other.sensor","type":"file_text"}),
            Some(&own_token),
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let public_create = ctx
        .post(endpoint, json!({"visibility":"public"}), Some(&own_token))
        .await?;
    assert_eq!(public_create.status(), StatusCode::FORBIDDEN);
    use attune_common::repositories::FindByRef;
    assert!(
        ArtifactRepository::find_by_ref(&ctx.pool, "sensor_file_fixture")
            .await?
            .is_none()
    );
    let invalid_retention = json!({"retention_limit": 0});
    let invalid_create = ctx
        .post(endpoint, invalid_retention.clone(), Some(&own_token))
        .await?;
    assert_eq!(invalid_create.status(), StatusCode::BAD_REQUEST);
    let blocking_file = std::path::Path::new(&ctx.state.config.artifacts_dir).join("files");
    tokio::fs::write(&blocking_file, b"file where a directory is required").await?;
    let allocation_request = json!({});
    let failed = ctx
        .post(endpoint, allocation_request.clone(), Some(&own_token))
        .await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        ArtifactRepository::find_by_ref(&ctx.pool, "sensor_file_fixture")
            .await?
            .is_none()
    );
    tokio::fs::remove_file(blocking_file).await?;
    let allocation = ctx
        .post(endpoint, allocation_request, Some(&own_token))
        .await?;
    assert_eq!(allocation.status(), StatusCode::CREATED);
    let body: Value = allocation.json().await?;
    let artifact_path = format!("/api/v1/artifacts/{}", body["data"]["artifact"]);
    let update = ctx
        .put(
            &artifact_path,
            json!({"retention_limit":6}),
            Some(&own_token),
        )
        .await?;
    assert_eq!(update.status(), StatusCode::FORBIDDEN);
    let staged = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        None,
        0,
        i64::MAX,
        10,
        Some(attune_common::models::ArtifactBodyState::Pending),
    )
    .await?;
    assert_eq!(staged.len(), 1);
    assert_eq!(body["data"]["id"].as_i64(), Some(staged[0].id));
    let path = body["data"]["file_path"].as_str().unwrap();
    let bytes = b"sensor file fixture";
    let staging_path = std::path::Path::new(&ctx.state.config.artifacts_dir).join(path);
    tokio::fs::write(&staging_path, bytes).await?;
    let deleted = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(deleted.status(), StatusCode::FORBIDDEN);
    assert_eq!(tokio::fs::read(&staging_path).await?, bytes);
    for (method, uri) in [
        (
            "GET",
            format!("{artifact_path}/versions/{}/download", staged[0].version),
        ),
        ("GET", format!("{artifact_path}/download")),
        ("GET", format!("{artifact_path}/stream")),
        ("GET", format!("/api/v1/internal/files/{path}")),
        ("HEAD", format!("/api/v1/internal/files/{path}")),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {own_token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    let missing_digest = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {own_token}"))
                .header("content-length", bytes.len())
                .body(Body::from(bytes.as_slice()))?,
        )
        .await?;
    assert_eq!(missing_digest.status(), StatusCode::FORBIDDEN);

    let response = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {own_token}"))
                .header("content-length", bytes.len())
                .header(
                    "x-attune-sha256",
                    attune_common::runtime_cache::sha256_bytes(bytes),
                )
                .body(Body::from(bytes.as_slice()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let candidates = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        None,
        0,
        i64::MAX,
        10,
        Some(attune_common::models::ArtifactBodyState::Ready),
    )
    .await?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, staged[0].id);
    assert_eq!(
        candidates[0].body_state,
        Some(attune_common::models::ArtifactBodyState::Ready)
    );
    use attune_common::repositories::FindById;
    let published = ArtifactRepository::find_by_id(&ctx.pool, staged[0].artifact)
        .await?
        .unwrap();
    assert_eq!(published.scope, OwnerType::Sensor);
    assert_eq!(published.owner, sensor.r#ref);
    assert_eq!(published.visibility, ArtifactVisibility::Private);
    assert_eq!(published.size_bytes, Some(bytes.len() as i64));
    // Published object-backed content does not depend on the local staged bytes.
    tokio::fs::remove_file(std::path::Path::new(&ctx.state.config.artifacts_dir).join(path))
        .await?;
    let stream = app
        .clone()
        .oneshot(
            Request::get(format!("{artifact_path}/stream"))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(stream.status(), StatusCode::OK);
    let frames = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(stream.into_body(), 2048),
    )
    .await??;
    let frames = std::str::from_utf8(&frames)?;
    assert!(frames.contains("data: sensor file fixture"));
    assert!(frames.contains("event: done"));
    let mut opened = Vec::new();
    for uri in [
        format!("{artifact_path}/versions/{}/download", staged[0].version),
        format!("{artifact_path}/download"),
    ] {
        let ranged = app
            .clone()
            .oneshot(
                Request::get(&uri)
                    .header("authorization", format!("Bearer {own_token}"))
                    .header("range", "bytes=0-5")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            axum::body::to_bytes(ranged.into_body(), 1024).await?,
            &bytes[..6]
        );
        let response = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("authorization", format!("Bearer {own_token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        opened.push(response.into_body());
    }
    let reuse = ctx
        .post(endpoint, invalid_retention, Some(&own_token))
        .await?;
    assert_eq!(reuse.status(), StatusCode::CREATED);
    let reused: Value = reuse.json().await?;
    assert_eq!(reused["data"]["artifact"].as_i64(), Some(published.id));
    let later =
        ArtifactVersionRepository::find_by_id(&ctx.pool, reused["data"]["id"].as_i64().unwrap())
            .await?
            .unwrap();
    let before_launch = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        Some(later.created),
        0,
        i64::MAX,
        10,
        None,
    )
    .await?;
    assert_eq!(
        before_launch
            .iter()
            .map(|version| version.id)
            .collect::<Vec<_>>(),
        [staged[0].id]
    );
    let page = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        None,
        0,
        i64::MAX,
        1,
        None,
    )
    .await?;
    assert_eq!(
        page.iter().map(|version| version.id).collect::<Vec<_>>(),
        [staged[0].id]
    );
    let page = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        None,
        staged[0].id,
        i64::MAX,
        1,
        None,
    )
    .await?;
    assert_eq!(
        page.iter().map(|version| version.id).collect::<Vec<_>>(),
        [later.id]
    );
    let reused_artifact = ArtifactRepository::find_by_id(&ctx.pool, published.id)
        .await?
        .unwrap();
    assert_eq!(reused_artifact.retention_limit, published.retention_limit);
    let internal_path = format!("/api/v1/internal/files/{path}");
    let internal_read = |method: &str, range: Option<&str>| {
        let mut request = Request::builder()
            .method(method)
            .uri(&internal_path)
            .header("authorization", format!("Bearer {own_token}"));
        if let Some(range) = range {
            request = request.header("range", range);
        }
        request.body(Body::empty())
    };
    let response = app.clone().oneshot(internal_read("GET", None)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await?
            .as_ref(),
        bytes
    );
    let head = app.clone().oneshot(internal_read("HEAD", None)?).await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["content-length"], bytes.len().to_string());
    let unsatisfiable_range = format!("bytes={}-", bytes.len());
    let range = app
        .clone()
        .oneshot(internal_read("GET", Some(unsatisfiable_range.as_str()))?)
        .await?;
    assert_eq!(range.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        range.headers()["content-range"],
        format!("bytes */{}", bytes.len())
    );
    let pending_download = app.clone().oneshot(internal_read("GET", None)?).await?;
    assert_eq!(pending_download.status(), StatusCode::OK);
    opened.push(pending_download.into_body());
    use attune_common::repositories::sensor_workload::SensorWorkloadRepository;
    assert!(SensorWorkloadRepository::release(&ctx.pool, workload.fence()).await?);
    for body in opened {
        use futures::StreamExt;
        let denied = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut frames = body.into_data_stream();
            while let Some(frame) = frames.next().await {
                match frame {
                    Ok(bytes) => {
                        assert!(bytes.is_empty(), "Revoked download emitted artifact bytes")
                    }
                    Err(_) => return true,
                }
            }
            false
        })
        .await?;
        assert!(denied, "Revoked download must fail before serving data");
    }
    let range = app
        .clone()
        .oneshot(internal_read("GET", Some(unsatisfiable_range.as_str()))?)
        .await?;
    assert_eq!(range.status(), StatusCode::UNAUTHORIZED);
    assert!(!range.headers().contains_key("content-range"));
    let head = app.oneshot(internal_read("HEAD", None)?).await?;
    assert_eq!(head.status(), StatusCode::UNAUTHORIZED);
    ctx.flush_audit().await?;
    let audits = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some(event_type::artifact::DOWNLOADED.into()),
            resource_type: Some("artifact".into()),
            resource_id: Some(published.id),
            ..Default::default()
        },
    )
    .await?;
    let ranges: Vec<_> = audits
        .iter()
        .filter_map(|event| event.details.as_ref())
        .filter(|details| details["delivery"] == "verified_range")
        .collect();
    assert_eq!(ranges.len(), 2);
    assert!(ranges.iter().all(|details| details["bytes_delivered"] == 6));
    let replacement =
        admit_sensor_fixture_workload(ctx, sensor.id, workload.worker_id, manager.instance_id())
            .await?;
    assert_ne!(replacement.fence(), workload.fence());
    let replacement_token = credential(&sensor.r#ref, replacement.fence())?;
    let user = attune_api::auth::middleware::AuthenticatedUser {
        claims: validate_token(&replacement_token, &ctx.state.jwt_config)?,
    };
    let denied = attune_api::secret_disclosure::authorize_sensor_runtime_log(
        &ctx.state,
        &user,
        log.id,
        &sensor.r#ref,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(denied, attune_api::middleware::ApiError::Forbidden(ref message) if message == "Sensor log is outside the credential scope"),
        "{denied}"
    );
    Ok(())
}

async fn grant_fixture_log_read(fixture: &SensorLogFixture) -> helpers::Result<()> {
    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        artifact,
        ..
    } = fixture;
    let permission = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!("{}.fixture_log_reader", pack.r#ref),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([
                {"resource":"artifacts","actions":["read"],"constraints":{"refs":[artifact.r#ref]}},
                {"resource":"triggers","actions":["update","decrypt"],"constraints":{"refs":[sensor.r#ref]}},
                {"resource":"packs","actions":["read"],"constraints":{"refs":[pack.r#ref]}}
            ]),
        },
    )
    .await?;
    let identity = ctx.user.as_ref().unwrap().id;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: permission.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    attune_api::authz::AuthorizationService::invalidate_permission_set_caches().await;
    Ok(())
}

#[tokio::test]
async fn shared_log_stays_open_until_sealed() -> helpers::Result<()> {
    use attune_common::auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence;
    let fixture = sensor_log_fixture().await?;
    let result = AssertUnwindSafe(async {
        grant_fixture_log_read(&fixture).await?;
        let token = generate_sensor_token_with_cache_authority_and_workload_fence(
            fixture.ctx.user.as_ref().unwrap().id,
            &fixture.sensor.r#ref,
            vec![],
            Some(&fixture.pack.r#ref),
            &[],
            &[],
            fixture.workload.fence(),
            &fixture.ctx.state.jwt_config,
            Some(120),
        )?;
        shared_log_case(&fixture, &token).await
    })
    .catch_unwind()
    .await;
    finish_sensor_fixture(fixture.ctx, result).await
}

async fn shared_log_case(fixture: &SensorLogFixture, sensor_token: &str) -> helpers::Result<()> {
    use attune_common::models::LogStreamBackend;
    use attune_common::repositories::{
        artifact::ArtifactVersionRepository, log_stream::LogStreamRepository,
        sensor_schema::SensorSchemaRepository, trigger::UpdateSensorInput,
    };
    use axum::{body::Body, http::Request};
    use futures::StreamExt;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tower::ServiceExt;

    let SensorLogFixture {
        ctx,
        artifact,
        binding,
        sensor,
        ..
    } = fixture;
    let version = ArtifactVersionRepository::create_log_pending(
        &ctx.pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::SharedFile,
        "text/plain".into(),
        None,
        None,
        None,
    )
    .await?;
    let mut tx = ctx.pool.begin().await?;
    SensorSchemaRepository::attach_log_version(&mut tx, version.id, *binding).await?;
    LogStreamRepository::create_with_backend_with_conn(
        &mut tx,
        version.id,
        LogStreamBackend::SharedFile,
        1024,
        1000,
    )
    .await?;
    let path = std::path::Path::new(&ctx.state.config.artifacts_dir)
        .join(version.file_path.as_ref().unwrap());
    tokio::fs::create_dir_all(path.parent().unwrap()).await?;
    tokio::fs::write(&path, b"initial log bytes").await?;
    tx.commit().await?;

    let unavailable = path.with_extension("unavailable-fixture");
    tokio::fs::rename(&path, &unavailable).await?;
    let downloads = async {
        let mut statuses = Vec::new();
        for url in [
            format!("/api/v1/artifacts/{}/download", artifact.id),
            format!(
                "/api/v1/artifacts/{}/versions/{}/download",
                artifact.id, version.version
            ),
        ] {
            statuses.push(ctx.get(&url, ctx.token()).await?.status());
        }
        Ok::<_, Box<dyn std::error::Error>>(statuses)
    }
    .await;
    tokio::fs::rename(unavailable, &path).await?;
    assert_eq!(downloads?, [StatusCode::NOT_FOUND, StatusCode::NOT_FOUND]);

    let app = attune_api::server::Server::new(ctx.state.clone()).router();
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/artifacts/{}/stream", artifact.id))
                .header("authorization", format!("Bearer {}", ctx.token().unwrap()))
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    assert_eq!(status, StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let short_response = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/artifacts/{}/stream", artifact.id))
                .header("authorization", format!("Bearer {}", ctx.token().unwrap()))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(short_response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut idle = 0;
        let mut initial = false;
        while idle < 25 {
            let frame = frames.next().await.expect("unsealed shared log closed")?;
            let frame = std::str::from_utf8(&frame)?;
            assert!(
                !frame.contains("event: done") && !frame.contains("event: error"),
                "{frame}"
            );
            initial |= frame.contains("event: content") && frame.contains("initial log bytes");
            idle += usize::from(frame.starts_with(": no-change"));
        }
        assert!(initial);
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;

    tokio::fs::write(&path, b"").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let frame = frames
            .next()
            .await
            .expect("shared tail closed on truncation")?;
        assert!(std::str::from_utf8(&frame)?.contains("event: waiting"));
        // Drive the initial snapshot while the file is still empty.
        frames
            .next()
            .await
            .expect("shared tail closed on empty snapshot")?;
        tokio::fs::write(&path, b"replacement log bytes").await?;
        let frame = frames
            .next()
            .await
            .expect("shared tail closed before replacement")?;
        let frame = std::str::from_utf8(&frame)?;
        assert!(
            frame.contains("event: content") && frame.contains("replacement log bytes"),
            "{frame}"
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;

    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await?;
    file.write_all(b"\ntrailing log bytes").await?;
    file.shutdown().await?;
    drop(file);
    let metadata_url = format!("/api/v1/artifacts/{}", artifact.id);
    let enabled_read = ctx.get(&metadata_url, Some(sensor_token)).await?;
    assert_eq!(enabled_read.status(), StatusCode::OK);
    SensorRepository::update(
        &ctx.pool,
        sensor.id,
        UpdateSensorInput {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;
    let disabled_read = ctx.get(&metadata_url, Some(sensor_token)).await?;
    assert_eq!(disabled_read.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/internal/logs/{}/seal", version.id))
                .header("authorization", format!("Bearer {sensor_token}"))
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let detail = axum::body::to_bytes(response.into_body(), 4096).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&detail)
    );
    // Simulate an oversized copy on the replica serving the stream.
    let mut oversized = tokio::fs::read(&path).await?;
    oversized.extend_from_slice(b"\nbytes beyond the sealed log");
    tokio::fs::rename(&path, path.with_extension("published-fixture")).await?;
    tokio::fs::write(&path, oversized).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut trailing = false;
        while let Some(frame) = frames.next().await {
            let frame = frame?;
            let frame = std::str::from_utf8(&frame)?;
            assert!(!frame.contains("event: error"), "{frame}");
            assert!(!frame.contains("bytes beyond the sealed log"), "{frame}");
            trailing |= frame.contains("event: append") && frame.contains("trailing log bytes");
            if frame.contains("event: done") {
                assert!(trailing);
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
        }
        panic!("sealed shared log ended without done");
    })
    .await??;
    let fresh = app
        .oneshot(
            Request::get(format!("/api/v1/artifacts/{}/stream", artifact.id))
                .header("authorization", format!("Bearer {}", ctx.token().unwrap()))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(fresh.status(), StatusCode::OK);
    let frames = tokio::time::timeout(
        Duration::from_secs(5),
        axum::body::to_bytes(fresh.into_body(), 4096),
    )
    .await??;
    let frames = std::str::from_utf8(&frames)?;
    assert!(frames.contains("trailing log bytes"));
    assert!(frames.contains("event: done"));
    assert!(!frames.contains("bytes beyond the sealed log"));
    tokio::fs::rename(&path, path.with_extension("sealed-fixture")).await?;
    tokio::fs::write(&path, b"short replica").await?;
    let mut short_frames = short_response.into_body().into_data_stream();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = short_frames.next().await {
            let frame = frame?;
            let frame = std::str::from_utf8(&frame)?;
            assert!(!frame.contains("event: done"), "{frame}");
            if frame.contains("event: error") {
                assert!(frame.contains("artifact_stream_read_failed"), "{frame}");
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
        }
        panic!("short sealed shared log ended without a read error");
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn sensor_artifact_metadata_requires_the_current_workload() -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(sensor_metadata_case(&fixture, false))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

#[tokio::test]
async fn releasing_a_live_sensor_workload_revokes_both_artifact_metadata_routes(
) -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(sensor_metadata_case(&fixture, true))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

#[tokio::test]
async fn sensor_allocation_withholds_path_when_authority_expires_during_commit(
) -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(sensor_allocation_commit_case(&fixture))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

async fn sensor_allocation_commit_case(fixture: &SensorLogFixture) -> helpers::Result<()> {
    use attune_common::auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence;
    use attune_common::repositories::{artifact::ArtifactVersionRepository, FindByRef};

    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        ..
    } = fixture;
    let token = generate_sensor_token_with_cache_authority_and_workload_fence(
        ctx.user.as_ref().unwrap().id,
        &sensor.r#ref,
        vec![],
        Some(&pack.r#ref),
        &[],
        &[],
        workload.fence(),
        &ctx.state.jwt_config,
        Some(120),
    )?;
    sqlx::raw_sql(
        "CREATE FUNCTION test_wait_for_sensor_allocation_commit() RETURNS trigger LANGUAGE plpgsql AS
          $$ BEGIN PERFORM pg_advisory_xact_lock(741285); RETURN NEW; END; $$;
         CREATE CONSTRAINT TRIGGER test_sensor_allocation_commit
         AFTER INSERT ON artifact_version DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION test_wait_for_sensor_allocation_commit()",
    )
    .execute(&ctx.pool)
    .await?;
    let blocker = hold_sensor_commit_gate(&ctx.pool).await?;
    let (response, ()) = tokio::try_join!(
        ctx.post(
            "/api/v1/artifacts/ref/sensor_commit_fixture/versions/file",
            json!({}),
            Some(&token),
        ),
        expire_sensor_lease_at_commit(blocker),
    )?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response: Value = response.json().await?;
    assert!(response.get("data").is_none());
    assert!(
        ArtifactRepository::find_by_ref(&ctx.pool, "sensor_commit_fixture")
            .await?
            .is_some()
    );
    let staged = ArtifactVersionRepository::find_sensor_file_delivery_candidates(
        &ctx.pool,
        &sensor.r#ref,
        None,
        0,
        i64::MAX,
        10,
        Some(attune_common::models::ArtifactBodyState::Pending),
    )
    .await?;
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].body_state,
        Some(attune_common::models::ArtifactBodyState::Pending)
    );
    Ok(())
}

async fn hold_sensor_commit_gate(
    pool: &sqlx::PgPool,
) -> helpers::Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(741285)")
        .execute(&mut *blocker)
        .await?;
    Ok(blocker)
}

async fn expire_sensor_lease_at_commit(
    mut blocker: sqlx::Transaction<'_, sqlx::Postgres>,
) -> helpers::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                     WHERE locktype = 'advisory' AND NOT granted
                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *blocker)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    // The route has sampled the full fixture lease and reached COMMIT.
    // Advance its monotonic clock past that deadline while COMMIT is held.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    tokio::time::resume();
    blocker.commit().await?;
    Ok(())
}

#[tokio::test]
async fn sensor_progress_withholds_acknowledgement_when_the_lease_expires_at_commit(
) -> helpers::Result<()> {
    use attune_common::auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence;
    use attune_common::repositories::FindById;

    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(async {
        let SensorLogFixture { ctx, pack, sensor, workload, .. } = &fixture;
        let credential = generate_sensor_token_with_cache_authority_and_workload_fence(
            ctx.user.as_ref().unwrap().id, &sensor.r#ref, vec![], Some(&pack.r#ref),
            &[], &[], workload.fence(), &ctx.state.jwt_config, Some(120),
        )?;
        let progress = ArtifactRepository::create(&ctx.pool, CreateArtifactInput {
            r#ref: format!("{}.progress", sensor.r#ref),
            scope: OwnerType::Sensor,
            owner: sensor.r#ref.clone(),
            r#type: ArtifactType::Progress,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 10,
            name: None,
            description: None,
            content_type: None,
            data: None,
        }).await?;
        sqlx::raw_sql(
            "CREATE FUNCTION test_wait_for_sensor_progress_commit() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock(741285); RETURN NEW; END; $$;
             CREATE CONSTRAINT TRIGGER test_sensor_progress_commit
             AFTER UPDATE ON artifact DEFERRABLE INITIALLY DEFERRED
             FOR EACH ROW EXECUTE FUNCTION test_wait_for_sensor_progress_commit()",
        ).execute(&ctx.pool).await?;
        let blocker = hold_sensor_commit_gate(&ctx.pool).await?;
        let path = format!("/api/v1/artifacts/{}/progress", progress.id);
        let entry = json!({"count": 1});
        let (response, ()) = tokio::try_join!(
            ctx.post(&path, json!({"entry": entry}), Some(&credential)),
            expire_sensor_lease_at_commit(blocker),
        )?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: Value = response.json().await?;
        assert!(body.get("data").is_none());
        let stored = ArtifactRepository::find_by_id(&ctx.pool, progress.id).await?.unwrap();
        assert_eq!(stored.data, Some(json!([entry])));
        Ok(())
    }).catch_unwind().await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

async fn sensor_metadata_case(
    fixture: &SensorLogFixture,
    release_live: bool,
) -> helpers::Result<()> {
    use attune_common::auth::jwt::{
        generate_sensor_token_with_cache_authority_and_workload_fence, validate_token,
    };
    use attune_common::repositories::sensor_workload::SensorWorkloadRepository;
    use std::time::Duration;
    use tokio::time::timeout;

    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        artifact,
        ..
    } = fixture;
    let fresh = generate_sensor_token_with_cache_authority_and_workload_fence(
        ctx.user.as_ref().unwrap().id,
        &sensor.r#ref,
        vec![],
        Some(&pack.r#ref),
        &[],
        &[],
        workload.fence(),
        &ctx.state.jwt_config,
        Some(120),
    )?;
    let admitted = attune_api::auth::middleware::AuthenticatedUser {
        claims: validate_token(&fresh, &ctx.state.jwt_config)?,
    };
    use attune_api::auth::middleware::RequireAuth;
    use attune_api::routes::artifacts::{get_artifact, get_artifact_by_ref};
    use axum::extract::{Path, State};
    let by_id = |state| {
        Box::pin(get_artifact(
            RequireAuth(admitted.clone()),
            State(state),
            Path(artifact.id),
        ))
    };
    let by_ref = || {
        Box::pin(get_artifact_by_ref(
            RequireAuth(admitted.clone()),
            State(ctx.state.clone()),
            Path(artifact.r#ref.clone()),
        ))
    };
    use axum::response::IntoResponse;
    assert!(ArtifactRepository::update_size_bytes(&ctx.pool, artifact.id, 10).await?);
    for response in [
        by_id(ctx.state.clone()).await?.into_response(),
        by_ref().await?.into_response(),
    ] {
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096).await?;
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(body["data"]["id"], artifact.id);
        assert!(body["data"]["size_bytes"].is_null());
    }
    let fence = workload.fence();
    if release_live {
        assert!(SensorWorkloadRepository::release(&ctx.pool, fence).await?);
        assert_eq!(
            by_id(ctx.state.clone()).await.err().unwrap().status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            by_ref().await.err().unwrap().status_code(),
            StatusCode::NOT_FOUND
        );
        return Ok(());
    }
    // Only the pending request uses this database clock. The fixture's other
    // connections and the real assignment deadline keep their ordinary time.
    sqlx::raw_sql(
        "CREATE TABLE test_sensor_clock (sample timestamptz NOT NULL);
         INSERT INTO test_sensor_clock SELECT pg_catalog.clock_timestamp();
         CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE
         AS $$ SELECT sample FROM test_sensor_clock $$",
    )
    .execute(&ctx.pool)
    .await?;
    let search_path = format!("{}, pg_catalog, public", ctx.schema);
    let clock_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT pg_catalog.set_config('search_path', $1, false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*ctx.pool.connect_options()).clone())
        .await?;
    let result = AssertUnwindSafe(async {
        let mut state = ctx.state.as_ref().clone();
        state.db = clock_pool.clone();
        let mut barrier = ctx.pool.begin().await?;
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier)
            .await?;
        sqlx::query("LOCK TABLE managed_sensor_runtime_state IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *barrier)
            .await?;
        let mut pending = by_id(std::sync::Arc::new(state));
        let wait_for_validation = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND pid IS NOT NULL
                 AND $1 = ANY(pg_blocking_pids(pid)))",
                )
                .bind(blocker)
                .fetch_one(&ctx.pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = &mut pending => panic!("metadata read finished before the validation wait"),
            result = timeout(Duration::from_secs(5), wait_for_validation) => result??,
        }
        let mut sensor_write = ctx.pool.begin().await?;
        let blocked = sqlx::query("SELECT id FROM sensor WHERE id = $1 FOR NO KEY UPDATE NOWAIT")
            .bind(sensor.id)
            .execute(&mut *sensor_write)
            .await
            .expect_err("scope validation must retain the enabled sensor row");
        sensor_write.rollback().await?;
        assert_eq!(
            blocked
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("55P03")
        );
        let advanced = sqlx::query(
            "UPDATE test_sensor_clock SET sample = assignment.lease_expires_at
         FROM sensor_workload_assignment AS assignment
         WHERE assignment.workload = $1 AND assignment.generation = $2",
        )
        .bind(fence.workload_id)
        .bind(fence.generation)
        .execute(&ctx.pool)
        .await?;
        assert_eq!(advanced.rows_affected(), 1);
        barrier.rollback().await?;
        assert_eq!(
            timeout(Duration::from_secs(5), pending)
                .await?
                .err()
                .unwrap()
                .status_code(),
            StatusCode::NOT_FOUND
        );

        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .catch_unwind()
    .await;
    clock_pool.close().await;
    match result {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[tokio::test]
async fn registered_manager_drains_exact_sensor_file_after_disable() -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(manager_staged_delivery_case(&fixture))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

async fn manager_staged_delivery_case(fixture: &SensorLogFixture) -> helpers::Result<()> {
    use attune_common::auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence;
    use attune_common::models::ArtifactBodyState;
    use attune_common::repositories::{
        artifact::ArtifactVersionRepository,
        artifact_upload_grant::{ArtifactUploadGrantRepository, CreateArtifactUploadGrantInput},
        sensor_workload::SensorWorkloadRepository,
        trigger::UpdateSensorInput,
    };
    use attune_common::sensor_file_delivery::{SensorFileDelivery, STAGED_UPLOAD_HEADER};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        manager,
        ..
    } = fixture;
    let own_token = generate_sensor_token_with_cache_authority_and_workload_fence(
        ctx.user.as_ref().unwrap().id,
        &sensor.r#ref,
        vec![],
        Some(&pack.r#ref),
        &[],
        &[],
        workload.fence(),
        &ctx.state.jwt_config,
        Some(120),
    )?;
    let endpoint = "/api/v1/artifacts/ref/staged_sensor_fixture/versions/file";
    let request = json!({"scope":"sensor","owner":sensor.r#ref,"type":"file_text"});
    let mut staged = Vec::new();
    for _ in 0..2 {
        let response = ctx
            .post(endpoint, request.clone(), Some(&own_token))
            .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: Value = response.json().await?;
        staged.push((
            body["data"]["id"].as_i64().unwrap(),
            body["data"]["file_path"].as_str().unwrap().to_owned(),
        ));
    }
    let (id, path) = &staged[0];
    let credential = manager.sensor_file_delivery(&SensorFileDelivery {
        sensor_id: sensor.id,
        sensor_ref: sensor.r#ref.clone(),
        fence: workload.fence(),
        version: *id,
    })?;
    assert!(attune_common::auth::jwt::validate_token(&credential, &ctx.state.jwt_config).is_err());
    let other_path = &staged[1].1;
    let app = attune_api::server::Server::new(ctx.state.clone()).router();
    let bytes = b"staged sensor file";
    let digest = attune_common::runtime_cache::sha256_bytes(bytes);
    let upload = |path: &str, token: &str, staged: bool| {
        let mut request = Request::put(format!("/api/v1/internal/files/{path}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-length", bytes.len())
            .header("x-attune-sha256", &digest);
        if staged {
            request = request.header(STAGED_UPLOAD_HEADER, "1");
        }
        request.body(Body::from(bytes.as_slice()))
    };
    let ordinary_sensor = app.clone().oneshot(upload(path, &own_token, true)?).await?;
    assert_eq!(ordinary_sensor.status(), StatusCode::FORBIDDEN);
    let denial = axum::body::to_bytes(ordinary_sensor.into_body(), 1024).await?;
    assert_eq!(
        denial,
        "Sensor file delivery credentials require staged upload and completion"
    );
    let disabled = SensorRepository::update(
        &ctx.pool,
        sensor.id,
        UpdateSensorInput {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;
    assert!(!disabled.enabled);

    let grant = ctx
        .post(
            &format!("/api/v1/internal/artifacts/direct-upload/{path}"),
            json!({"size_bytes":bytes.len(),"sha256":digest,"content_type":"text/plain"}),
            Some(&credential),
        )
        .await?;
    assert_eq!(grant.status(), StatusCode::OK);
    assert!(matches!(
        grant.json().await?,
        attune_common::artifact_transport::DirectUploadResponse::ProxyRequired
    ));
    let pending = ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
        .await?
        .unwrap();
    let now = chrono::Utc::now();
    let previous_grant = ArtifactUploadGrantRepository::create(
        &ctx.pool,
        CreateArtifactUploadGrantInput {
            token: uuid::Uuid::new_v4(),
            artifact_version: *id,
            segment_sequence: None,
            object_key: pending.object_key.unwrap(),
            expected_size: bytes.len() as i64,
            expected_sha256: digest.clone(),
            content_type: "text/plain".into(),
            expires_at: now + chrono::Duration::minutes(15),
            settle_until: now + chrono::Duration::minutes(20),
        },
    )
    .await?;
    let ordinary_worker = manager.token()?;
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, false)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for (path, token, expected) in [
        (path, &ordinary_worker, StatusCode::FORBIDDEN),
        (other_path, &credential, StatusCode::FORBIDDEN),
        (path, &credential, StatusCode::ACCEPTED),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(upload(path, token, true)?)
                .await?
                .status(),
            expected
        );
    }
    let pending = ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(pending.body_state, Some(ArtifactBodyState::Pending));
    let settled = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    let staged_provider_version = settled.staged_provider_version.as_deref().unwrap();
    assert!(pending.provider_version.is_none());
    let mut corrupt_replay = upload(path, &credential, true)?;
    *corrupt_replay.body_mut() = Body::from(vec![0; bytes.len()]);
    assert_eq!(
        app.clone().oneshot(corrupt_replay).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let replay = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(
        replay.staged_provider_version.as_deref(),
        Some(staged_provider_version)
    );
    let claims =
        attune_common::sensor_file_delivery::validate_token(&credential, &ctx.state.jwt_config)?;
    assert_eq!(settled.expires_at, previous_grant.expires_at);
    assert_eq!(settled.settle_until.timestamp(), claims.exp);
    let renew = |path: &str, token: &str| {
        Request::post(format!("/api/v1/internal/artifacts/renew-staged/{path}"))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
    };
    assert_eq!(
        app.clone()
            .oneshot(renew(other_path, &credential)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(renew(path, &ordinary_worker)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let complete = || {
        Request::post(format!("/api/v1/internal/artifacts/complete/{path}"))
            .header("authorization", format!("Bearer {credential}"))
            .header(STAGED_UPLOAD_HEADER, "1")
            .body(Body::empty())
    };
    let resume = |digest: &str| {
        Request::post(format!("/api/v1/internal/artifacts/complete-staged/{path}"))
            .header("authorization", format!("Bearer {credential}"))
            .header("x-attune-size", bytes.len())
            .header("x-attune-sha256", digest)
            .body(Body::empty())
    };
    assert_eq!(
        app.clone()
            .oneshot(resume(&"0".repeat(64))?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
            .await?
            .unwrap()
            .body_state,
        Some(ArtifactBodyState::Pending)
    );
    let (expired_signature, expired_settlement) =
        sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>(
            "UPDATE artifact_upload_grant
         SET expires_at = clock_timestamp() - INTERVAL '2 seconds',
             settle_until = clock_timestamp() - INTERVAL '1 second'
         WHERE id = $1 RETURNING expires_at, settle_until",
        )
        .bind(settled.id)
        .fetch_one(&ctx.pool)
        .await?;
    assert_eq!(
        app.clone()
            .oneshot(renew(path, &credential)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        app.clone().oneshot(complete()?).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
            .await?
            .unwrap()
            .body_state,
        Some(ArtifactBodyState::Pending)
    );
    let expired = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(
        expired.state,
        attune_common::models::enums::ArtifactUploadGrantState::Issued
    );
    assert_eq!(expired.expires_at, expired_signature);
    assert_eq!(expired.settle_until, expired_settlement);

    // Retrying the original PUT can explicitly issue a new reservation for
    // the same bytes, even though the in-flight extension was rejected.
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let replacement_grant = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(replacement_grant.id, settled.id);
    assert!(replacement_grant.expires_at > expired.expires_at);
    sqlx::query("UPDATE artifact_upload_grant SET settle_until = expires_at WHERE id = $1")
        .bind(settled.id)
        .execute(&ctx.pool)
        .await?;
    let before_renewal: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&ctx.pool)
            .await?;
    let renewed = app.clone().oneshot(renew(path, &credential)?).await?;
    let after_renewal: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&ctx.pool)
            .await?;
    assert_eq!(renewed.status(), StatusCode::NO_CONTENT);
    let remaining: u64 = renewed.headers()
        [attune_common::sensor_file_delivery::STAGED_RESERVATION_REMAINING_HEADER]
        .to_str()?
        .parse()?;
    let refreshed = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(refreshed.expires_at, replacement_grant.expires_at);
    assert!(refreshed.settle_until > replacement_grant.expires_at);
    assert_eq!(refreshed.settle_until.timestamp(), claims.exp);
    let upper = u64::try_from((refreshed.settle_until - before_renewal).num_seconds())?;
    // The route subtracts elapsed time including the settlement update, so
    // allow one request interval beyond the post-response snapshot.
    let elapsed = after_renewal - before_renewal;
    let lower = (refreshed.settle_until - after_renewal - elapsed)
        .num_seconds()
        .max(1) as u64;
    assert!((lower..=upper).contains(&remaining));

    let read = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {credential}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
    // A mutable blob can change after staging. Publication checks its bytes,
    // even if the exact provider metadata still matches the staged receipt.
    let attune_common::config::BlobStorageConfig::Filesystem { root } = &ctx.state.config.storage
    else {
        panic!("sensor staging fixture must use filesystem storage");
    };
    let object_path = root.join(&refreshed.object_key);
    // Simulate a lost receipt-retirement commit after the provider removed
    // the object but the ledger still retained its old version.
    attune_common::repositories::ObjectMaintenanceRepository::record_uploaded(
        &ctx.pool,
        &refreshed.object_key,
        refreshed.staged_provider_version.as_deref().unwrap(),
        refreshed.expected_size,
    )
    .await?;
    std::fs::remove_file(&object_path)?;
    let missing = app.clone().oneshot(resume(&digest)?).await?;
    assert_eq!(missing.status(), StatusCode::CONFLICT);
    assert_eq!(
        axum::body::to_bytes(missing.into_body(), 1024).await?,
        attune_common::sensor_file_delivery::STAGED_UPLOAD_RECEIPT_REQUIRED
    );
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let refreshed = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    let file = std::fs::File::options().write(true).open(&object_path)?;
    let modified = file.metadata()?.modified()?;
    std::fs::write(&object_path, vec![0; bytes.len()])?;
    file.set_modified(modified)?;
    drop(file);
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        app.clone().oneshot(complete()?).await?.status(),
        StatusCode::CONFLICT
    );
    let still_pending = ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(still_pending.body_state, Some(ArtifactBodyState::Pending));
    let staging_path = std::path::Path::new(&ctx.state.config.artifacts_dir).join(path);
    std::fs::write(&staging_path, bytes)?;
    let repair = app.clone().oneshot(resume(&digest)?).await?;
    assert_eq!(repair.status(), StatusCode::CONFLICT);
    assert_eq!(
        axum::body::to_bytes(repair.into_body(), 1024).await?,
        attune_common::sensor_file_delivery::STAGED_UPLOAD_RECEIPT_REQUIRED
    );
    assert!(object_path
        .metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound));
    assert_eq!(std::fs::read(&staging_path)?, bytes);
    let retired = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_ne!(retired.token, refreshed.token);
    assert!(retired.staged_provider_version.is_none());
    assert!(
        !ArtifactUploadGrantRepository::record_staged_version(
            &ctx.pool,
            refreshed.token,
            refreshed.staged_provider_version.as_deref().unwrap(),
            refreshed.expires_at,
            None,
        )
        .await?
    );
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let repaired = ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(
        app.clone().oneshot(resume(&digest)?).await?.status(),
        StatusCode::OK
    );
    let ready = ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
        .await?
        .unwrap();
    assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
    assert_eq!(ready.provider_version, repaired.staged_provider_version);
    #[cfg(unix)]
    {
        // A Ready retry can reuse the original verified handle. A same-size
        // edit with a restored timestamp must still invalidate that proof.
        let file = std::fs::File::options().write(true).open(&object_path)?;
        let modified = file.metadata()?.modified()?;
        std::fs::write(&object_path, vec![0; bytes.len()])?;
        file.set_modified(modified)?;
        let changed = app.clone().oneshot(complete()?).await?;
        std::fs::write(&object_path, bytes)?;
        file.set_modified(modified)?;
        assert_eq!(changed.status(), StatusCode::CONFLICT);
    }
    assert_eq!(
        app.clone()
            .oneshot(upload(path, &credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let residual = std::path::Path::new(&ctx.state.config.artifacts_dir).join(path);
    let mut pool_config = ctx.state.config.database.clone();
    pool_config.max_connections = 1;
    pool_config.min_connections = 0;
    pool_config.connect_timeout = 2;
    let single_connection = attune_common::db::Database::new(&pool_config).await?;
    let replica_checks = AssertUnwindSafe(async {
        let mut cleanup_state = (*ctx.state).clone();
        cleanup_state.db = single_connection.pool().clone();
        let mut remote_replica = cleanup_state.clone();
        let missing = std::path::Path::new(&ctx.state.config.artifacts_dir).join("unmounted-root");
        std::sync::Arc::make_mut(&mut remote_replica.config).artifacts_dir =
            missing.to_string_lossy().into_owned();
        let remote_app =
            attune_api::server::Server::new(std::sync::Arc::new(remote_replica)).router();
        let response = remote_app.oneshot(complete()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-attune-size"]
                .to_str()?
                .parse::<usize>()?,
            bytes.len()
        );
        let cleanup_app =
            attune_api::server::Server::new(std::sync::Arc::new(cleanup_state)).router();
        tokio::fs::create_dir(&residual).await?;
        assert_eq!(
            cleanup_app.clone().oneshot(complete()?).await?.status(),
            StatusCode::OK
        );
        let still_ready = ArtifactVersionRepository::find_by_id(&ctx.pool, *id)
            .await?
            .unwrap();
        assert_eq!(still_ready.body_state, Some(ArtifactBodyState::Ready));
        tokio::fs::remove_dir(&residual).await?;
        tokio::fs::write(&residual, bytes).await?;
        assert_eq!(
            cleanup_app.oneshot(complete()?).await?.status(),
            StatusCode::OK
        );
        assert!(!tokio::fs::try_exists(residual).await?);
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .catch_unwind()
    .await;
    single_connection.close().await;
    match replica_checks {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    let previous_credential = manager.sensor_file_delivery(&SensorFileDelivery {
        sensor_id: sensor.id,
        sensor_ref: sensor.r#ref.clone(),
        fence: workload.fence(),
        version: staged[1].0,
    })?;
    assert_eq!(
        app.clone()
            .oneshot(upload(other_path, &previous_credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let prior_reservation =
        ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, staged[1].0)
            .await?
            .unwrap();
    let complete_pending = |token: &str| {
        Request::post(format!("/api/v1/internal/artifacts/complete/{other_path}"))
            .header("authorization", format!("Bearer {token}"))
            .header(STAGED_UPLOAD_HEADER, "1")
            .body(Body::empty())
    };
    assert_eq!(
        app.clone()
            .oneshot(renew(other_path, &previous_credential)?)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(SensorWorkloadRepository::is_current_fence(&ctx.pool, workload.fence()).await?);
    assert!(SensorWorkloadRepository::release(&ctx.pool, workload.fence()).await?);
    assert_eq!(
        app.clone()
            .oneshot(complete_pending(&previous_credential)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ArtifactVersionRepository::find_by_id(&ctx.pool, staged[1].0)
            .await?
            .unwrap()
            .body_state,
        Some(ArtifactBodyState::Pending)
    );
    SensorRepository::update(
        &ctx.pool,
        sensor.id,
        UpdateSensorInput {
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await?;
    let replacement =
        admit_sensor_fixture_workload(ctx, sensor.id, workload.worker_id, manager.instance_id())
            .await?;
    assert_ne!(replacement.generation, workload.generation);
    let recovery_credential = manager.sensor_file_delivery(&SensorFileDelivery {
        sensor_id: sensor.id,
        sensor_ref: sensor.r#ref.clone(),
        fence: replacement.fence(),
        version: staged[1].0,
    })?;
    assert_eq!(
        app.clone()
            .oneshot(upload(other_path, &recovery_credential, true)?)
            .await?
            .status(),
        StatusCode::ACCEPTED
    );
    let recovered_reservation =
        ArtifactUploadGrantRepository::find_by_artifact_version(&ctx.pool, staged[1].0)
            .await?
            .unwrap();
    assert_eq!(recovered_reservation.token, prior_reservation.token);
    assert_eq!(
        app.clone()
            .oneshot(complete_pending(&recovery_credential)?)
            .await?
            .status(),
        StatusCode::OK
    );
    let recovered = ArtifactVersionRepository::find_by_id(&ctx.pool, staged[1].0)
        .await?
        .unwrap();
    assert_eq!(recovered.body_state, Some(ArtifactBodyState::Ready));
    assert!(recovered_reservation.staged_provider_version.is_some());
    assert_eq!(
        recovered.provider_version,
        recovered_reservation.staged_provider_version
    );
    sqlx::query(
        "UPDATE sensor_workload_assignment SET lease_expires_at = clock_timestamp() - INTERVAL '1 second'
         WHERE workload = $1",
    )
    .bind(replacement.workload_id)
    .execute(&ctx.pool)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(renew(other_path, &recovery_credential)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(complete_pending(&recovery_credential)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    Ok(())
}

#[tokio::test]
async fn sensor_log_metadata_checks_authority_after_lookup() -> helpers::Result<()> {
    let fixture = sensor_log_fixture().await?;
    let outcome = AssertUnwindSafe(sensor_log_metadata_lookup_case(&fixture))
        .catch_unwind()
        .await;
    finish_sensor_fixture(fixture.ctx, outcome).await
}

async fn sensor_log_metadata_lookup_case(fixture: &SensorLogFixture) -> helpers::Result<()> {
    use attune_common::{
        auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence,
        blob_store::ObjectKey,
        models::enums::LogStreamBackend,
        repositories::{
            artifact::ArtifactVersionRepository, log_stream::LogStreamRepository,
            sensor_schema::SensorSchemaRepository, Delete,
        },
    };
    use axum::{
        body::{Body, Bytes},
        http::{header, Method, Request},
    };
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    use tower::ServiceExt;

    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        binding,
        artifact,
        ..
    } = fixture;
    let mut tx = ctx.pool.begin().await?;
    let version = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        "text/plain".into(),
        None,
        None,
        None,
    )
    .await?;
    SensorSchemaRepository::attach_log_version(&mut tx, version.id, *binding).await?;
    let contents = b"fixture log";
    let digest = Sha256::digest(contents).into();
    let object_key = ObjectKey::new(version.object_key.as_deref().unwrap())?;
    let stored = ctx
        .state
        .blob_store
        .put(
            &object_key,
            futures::stream::once(async { Ok(Bytes::from_static(contents)) }).boxed(),
            digest,
        )
        .await?;
    assert!(ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut tx,
        version.id,
        stored.provider_version.as_stored(),
        contents.len() as i64,
        &hex::encode(stored.sha256),
    )
    .await?
    .is_some());
    let sealed = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        "text/plain".into(),
        None,
        None,
        None,
    )
    .await?;
    SensorSchemaRepository::attach_log_version(&mut tx, sealed.id, *binding).await?;
    LogStreamRepository::create_with_backend_with_conn(
        &mut tx,
        sealed.id,
        LogStreamBackend::ObjectSegments,
        1024,
        1000,
    )
    .await?;
    tx.commit().await?;
    let sensor_token = generate_sensor_token_with_cache_authority_and_workload_fence(
        ctx.user.as_ref().unwrap().id,
        &sensor.r#ref,
        vec![],
        Some(&pack.r#ref),
        &[],
        &[],
        workload.fence(),
        &ctx.state.jwt_config,
        Some(120),
    )?;
    let app = attune_api::server::Server::new(ctx.state.clone()).router();
    let segment = b"fixture sealed log";
    let appended = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/logs/{}/segments/0", sealed.id))
                .header(header::AUTHORIZATION, format!("Bearer {sensor_token}"))
                .body(Body::from(segment.as_slice()))?,
        )
        .await?;
    assert_eq!(appended.status(), StatusCode::CREATED);
    let sealing = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/internal/logs/{}/seal", sealed.id))
                .header(header::AUTHORIZATION, format!("Bearer {sensor_token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(sealing.status(), StatusCode::OK);
    let permission = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "fixture.ready_log_reader".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([
                {"resource":"triggers","actions":["update","decrypt"],"constraints":{"refs":[sensor.r#ref]}},
                {"resource":"packs","actions":["read"],"constraints":{"refs":[pack.r#ref]}},
                {"resource":"artifacts","actions":["read"],"constraints":{"refs":[artifact.r#ref]}}
            ]),
        },
    )
    .await?;
    let ready_path = version.file_path.as_deref().unwrap();
    let request = |path: &str, method: Method, token: &str| {
        let mut request = Request::builder()
            .uri(format!("/api/v1/internal/files/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if method == Method::GET {
            request = request.header(header::RANGE, "bytes=100-");
        }
        request.method(method).body(Body::empty())
    };
    assert_eq!(
        app.clone()
            .oneshot(request(ready_path, Method::HEAD, &sensor_token)?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    for (path, method, status, exposed_header, exposed_value) in [
        (
            ready_path,
            Method::HEAD,
            StatusCode::OK,
            header::CONTENT_LENGTH,
            contents.len().to_string(),
        ),
        (
            ready_path,
            Method::GET,
            StatusCode::RANGE_NOT_SATISFIABLE,
            header::CONTENT_RANGE,
            format!("bytes */{}", contents.len()),
        ),
        (
            sealed.file_path.as_deref().unwrap(),
            Method::HEAD,
            StatusCode::OK,
            header::CONTENT_LENGTH,
            segment.len().to_string(),
        ),
        (
            sealed.file_path.as_deref().unwrap(),
            Method::GET,
            StatusCode::RANGE_NOT_SATISFIABLE,
            header::CONTENT_RANGE,
            format!("bytes */{}", segment.len()),
        ),
    ] {
        let assignment = PermissionAssignmentRepository::create(
            &ctx.pool,
            CreatePermissionAssignmentInput {
                identity: ctx.user.as_ref().unwrap().id,
                permset: permission.id,
            },
        )
        .await?;
        let token = helpers::delegated_source::token(
            ctx,
            assignment.identity,
            std::slice::from_ref(&permission.r#ref),
        )
        .await?;
        let allowed = app
            .clone()
            .oneshot(request(path, method.clone(), &token)?)
            .await?;
        assert_eq!(allowed.status(), status);
        assert_eq!(allowed.headers()[exposed_header].to_str()?, exposed_value);

        let mut lock = ctx.pool.begin().await?;
        sqlx::query("LOCK TABLE log_stream IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await?;
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await?;
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE $1 = ANY(pg_blocking_pids(pid))
                           AND query LIKE '%FROM log_stream WHERE artifact_version%')",
                    )
                    .bind(blocker)
                    .fetch_one(&ctx.pool)
                    .await?;
                    if waiting {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            assert!(PermissionAssignmentRepository::delete(&mut *lock, assignment.id).await?);
            lock.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let request = request(path, method, &token)?;
        let (denied, ()) =
            tokio::try_join!(async { Ok(app.clone().oneshot(request).await?) }, revoke)?;
        assert!(matches!(
            denied.status(),
            StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
        ));
        assert!(!denied.headers().contains_key(header::CONTENT_RANGE));
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            // The already-authorized response contains only a fixed diagnostic.
            assert_eq!(
                axum::body::to_bytes(allowed.into_body(), 1024).await?,
                "Range starts beyond the end of the object"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn sensor_tail_collects_multiple_versions_and_requires_current_decrypt() -> helpers::Result<()>
{
    use attune_common::repositories::{
        artifact::ArtifactVersionRepository,
        file_evidence_retention::FileEvidenceRetentionRepository,
        sensor_schema::SensorSchemaRepository,
    };
    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        binding,
        artifact,
        ..
    } = sensor_log_fixture().await?;
    let identity = ctx.user.as_ref().unwrap().id;
    for content in ["old-one\nold-two\n", "new-three\nnew-four\n"] {
        let mut tx = ctx.pool.begin().await?;
        FileEvidenceRetentionRepository::lock_reclamation(&mut tx).await?;
        let version = ArtifactVersionRepository::create_file_backed_with_conn(
            &mut tx,
            artifact.id,
            &artifact.r#ref,
            "text/plain".into(),
            None,
            None,
            Some("sensor".into()),
        )
        .await?;
        SensorSchemaRepository::attach_log_version(&mut tx, version.id, binding).await?;
        let path = std::path::Path::new(&ctx.state.config.artifacts_dir)
            .join(version.file_path.as_ref().unwrap());
        tokio::fs::create_dir_all(path.parent().unwrap()).await?;
        tokio::fs::write(path, content).await?;
        tx.commit().await?;
    }
    for (suffix, actions) in [
        ("visible", json!(["update"])),
        ("plaintext", json!(["decrypt"])),
    ] {
        let permission = PermissionSetRepository::create(
            &ctx.pool,
            CreatePermissionSetInput {
                r#ref: format!("{}.tail_{}", pack.r#ref, suffix),
                pack: None,
                pack_ref: None,
                label: None,
                description: None,
                grants: json!([
                    {"resource":"triggers","actions":actions,"constraints":{"refs":[sensor.r#ref]}},
                    {"resource":"packs","actions":["read"],"constraints":{"refs":[pack.r#ref]}}
                ]),
            },
        )
        .await?;
        PermissionAssignmentRepository::create(
            &ctx.pool,
            CreatePermissionAssignmentInput {
                identity,
                permset: permission.id,
            },
        )
        .await?;
        AuthorizationService::invalidate_identity_authz_cache(identity).await;
        AuthorizationService::invalidate_permission_set_caches().await;
        let response = ctx
            .get(
                &format!("/api/v1/sensors/{}/logs/stdout?tail=3", sensor.r#ref),
                None,
            )
            .await?;
        if suffix == "visible" {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!response.text().await?.contains("old-two"));
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await?, "old-two\nnew-three\nnew-four\n");
        }
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn sensor_log_summary_identifies_created_stream_artifacts() {
    let context = TestContext::new()
        .await
        .expect("create test context")
        .with_auth()
        .await
        .expect("authenticate test user");
    let identity = context.user.as_ref().expect("authenticated identity");
    let permission_set = PermissionSetRepository::create(
        &context.pool,
        CreatePermissionSetInput {
            r#ref: format!("sensor_log_test.reader_{}", identity.id),
            pack: None,
            pack_ref: None,
            label: Some("Sensor log reader".to_string()),
            description: None,
            grants: json!([{"resource": "triggers", "actions": ["update"]}]),
        },
    )
    .await
    .expect("create sensor permission set");
    PermissionAssignmentRepository::create(
        &context.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: permission_set.id,
        },
    )
    .await
    .expect("assign sensor permission set");
    AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    AuthorizationService::invalidate_permission_set_caches().await;

    let runtime = RuntimeRepository::create(
        &context.pool,
        CreateRuntimeInput {
            r#ref: "sensor_log_test.python".to_string(),
            pack: None,
            pack_ref: None,
            description: None,
            name: "python".to_string(),
            aliases: Vec::new(),
            distributions: json!({}),
            installation: None,
            execution_config: json!({"interpreter": {"binary": "python3"}}),
            auto_detected: false,
            detection_config: json!({}),
        },
    )
    .await
    .expect("create sensor runtime");
    let sensor_ref = "sensor_log_test.socket_mode";
    SensorRepository::create(
        &context.pool,
        CreateSensorInput {
            r#ref: sensor_ref.to_string(),
            pack: None,
            pack_ref: None,
            label: "Socket Mode".to_string(),
            description: None,
            entrypoint: "socket_mode.py".to_string(),
            runtime: runtime.id,
            runtime_ref: runtime.r#ref,
            runtime_version_constraint: None,
            enabled: true,
            param_schema: None,
            config: None,
            worker_selector: json!({}),
            worker_tolerations: json!([]),
            worker_affinity: json!({}),
            log_retention_policy: None,
            log_retention_limit: None,
            artifact_retention_policy: None,
            artifact_retention_limit: None,
        },
    )
    .await
    .expect("create sensor");
    let stderr = ArtifactRepository::create(
        &context.pool,
        CreateArtifactInput {
            r#ref: format!("sensor.{sensor_ref}.stderr"),
            scope: OwnerType::Sensor,
            owner: sensor_ref.to_string(),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::RuntimeLog,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 4,
            name: None,
            description: None,
            content_type: Some("text/plain".to_string()),
            data: None,
        },
    )
    .await
    .expect("create stderr artifact");

    let response = context
        .get(&format!("/api/v1/sensors/{sensor_ref}/logs"), None)
        .await
        .expect("request sensor log summary");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("parse sensor log summary");
    assert_eq!(
        body["logs"],
        json!([
            {
                "stream": "stdout",
                "artifact_ref": format!("sensor.{sensor_ref}.stdout"),
                "artifact_id": null
            },
            {
                "stream": "stderr",
                "artifact_ref": format!("sensor.{sensor_ref}.stderr"),
                "artifact_id": stderr.id
            }
        ])
    );
}

#[tokio::test]
async fn staged_sensor_log_source_roundtrip_refresh_expiry_and_release() -> helpers::Result<()> {
    use attune_common::{
        models::LogStreamBackend,
        repositories::{
            artifact::ArtifactVersionRepository,
            file_evidence_retention::FileEvidenceRetentionRepository,
            log_stream::LogStreamRepository, sensor_schema::SensorSchemaRepository,
            sensor_workload::SensorWorkloadRepository,
        },
    };
    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        binding,
        artifact,
        ..
    } = sensor_log_fixture().await?;
    let version = ArtifactVersionRepository::create_log_pending(
        &ctx.pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::ObjectSegments,
        "text/plain".into(),
        None,
        None,
        Some("sensor".into()),
    )
    .await?;
    let mut tx = ctx.pool.begin().await?;
    FileEvidenceRetentionRepository::lock_capture(&mut tx).await?;
    SensorSchemaRepository::attach_log_version(&mut tx, version.id, binding).await?;
    tx.commit().await?;
    let stream = LogStreamRepository::create_with_backend(
        &ctx.pool,
        version.id,
        LogStreamBackend::ObjectSegments,
        1024,
        500,
    )
    .await?;
    let credential = |ttl| -> helpers::Result<attune_api::auth::middleware::AuthenticatedUser> {
        let token = attune_common::auth::jwt::generate_sensor_token_with_cache_authority_and_workload_fence(
            ctx.user.as_ref().unwrap().id, &sensor.r#ref, vec![], Some(&pack.r#ref), &[], &[], workload.fence(), &ctx.state.jwt_config, Some(ttl))?;
        Ok(attune_api::auth::middleware::AuthenticatedUser {
            claims: attune_common::auth::jwt::validate_token(&token, &ctx.state.jwt_config)?,
        })
    };
    let mut historical = None;
    for ttl in [60, 120] {
        let user = credential(ttl)?;
        let tx = ctx.pool.begin().await?;
        let mut source = attune_api::routes::internal_files::log_source::acquire(
            &ctx.state, tx, &user, &version,
        )
        .await
        .map_err(|error| anyhow::anyhow!("sensor source: {error:?}"))?;
        source
            .authorize_target(&user, &version)
            .await
            .map_err(|error| anyhow::anyhow!("sensor target: {error:?}"))?;
        let version =
            ArtifactVersionRepository::find_by_id_for_update(source.transaction(), version.id)
                .await?
                .unwrap();
        let stream = LogStreamRepository::lock(source.transaction(), stream.id).await?;
        let current = source
            .bind(
                &ctx.state,
                &user,
                &version,
                &stream,
                &axum::http::HeaderMap::new(),
                historical.as_ref(),
            )
            .await
            .map_err(|error| anyhow::anyhow!("sensor binding: {error:?}"))?;
        let projected = serde_json::to_value(&current)?;
        assert_eq!(projected["producer"]["kind"], "sensor");
        assert!(projected["producer"]["schema_binding"].is_array());
        assert!(projected["producer"]["log_generation"].is_array());
        historical = Some(current);
        source
            .commit()
            .await
            .map_err(|error| anyhow::anyhow!("sensor commit: {error:?}"))?;
    }
    let mut expired = credential(60)?;
    expired.claims.exp = 0;
    let tx = ctx.pool.begin().await?;
    assert!(attune_api::routes::internal_files::log_source::acquire(
        &ctx.state, tx, &expired, &version
    )
    .await
    .is_err());
    // Actual lifecycle release must progress after both short phase commits.
    assert!(SensorWorkloadRepository::release(&ctx.pool, workload.fence()).await?);
    let user = credential(120)?;
    let tx = ctx.pool.begin().await?;
    assert!(attune_api::routes::internal_files::log_source::acquire(
        &ctx.state, tx, &user, &version
    )
    .await
    .is_err());
    ctx.cleanup().await?;
    Ok(())
}

#[path = "support/object_seal_boundary.rs"]
mod object_seal_boundary;
#[path = "support/object_seal_producers.rs"]
mod object_seal_producers;
