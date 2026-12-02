mod helpers;

use attune_api::authz::AuthorizationService;
use attune_common::{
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
use serde_json::{json, Value};

use helpers::TestContext;

struct SensorLogFixture {
    ctx: TestContext,
    pack: attune_common::models::Pack,
    sensor: attune_common::models::Sensor,
    workload: attune_common::models::OwnedSensorWorkload,
    binding: i64,
    artifact: attune_common::models::Artifact,
}

async fn sensor_log_fixture() -> helpers::Result<SensorLogFixture> {
    use attune_common::repositories::{
        component_lifecycle::PackProjectionIds,
        file_evidence_retention::FileEvidenceRetentionRepository,
        pack::PackRepository,
        runtime::{CreateWorkerInput, WorkerRepository},
        schema_type::SchemaTypeRepository,
        sensor_schema::SensorSchemaRepository,
        sensor_workload::{
            AcquireSensorWorkloadInput, AcquireSensorWorkloadOutcome, SensorWorkloadRepository,
        },
    };
    let ctx = TestContext::new().await?.with_auth().await?;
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
    let worker = WorkerRepository::create(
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
    )
    .await?;
    let lease = match SensorWorkloadRepository::acquire_or_renew(
        &ctx.pool,
        AcquireSensorWorkloadInput {
            sensor_id: sensor.id,
            worker_id: worker.id,
            worker_instance: uuid::Uuid::new_v4(),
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
    Ok(SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        binding,
        artifact,
    })
}

#[tokio::test]
async fn sensor_artifacts_bind_file_delivery_and_log_reads_to_the_owning_workload(
) -> helpers::Result<()> {
    use attune_common::auth::jwt::{
        generate_sensor_token_with_cache_authority_and_workload_fence, validate_token,
    };
    use attune_common::repositories::{
        artifact::ArtifactVersionRepository,
        file_evidence_retention::FileEvidenceRetentionRepository,
        log_stream::LogStreamRepository,
        schema_type::SchemaTypeRepository,
        sensor_schema::SensorSchemaRepository,
        sensor_workload::{
            AcquireSensorWorkloadInput, AcquireSensorWorkloadOutcome, SensorWorkloadRepository,
        },
    };
    let SensorLogFixture {
        ctx,
        pack,
        sensor,
        workload,
        binding,
        artifact,
    } = sensor_log_fixture().await?;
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
    SensorSchemaRepository::attach_log_version(&mut tx, log.id, binding).await?;
    tx.commit().await?;
    let other_token = credential("other.sensor", workload.fence())?;
    let other = attune_api::auth::middleware::AuthenticatedUser {
        claims: validate_token(&other_token, &ctx.state.jwt_config)?,
    };
    let error = attune_api::secret_disclosure::authorize_sensor_runtime_log(
        &ctx.state,
        &other,
        log.id,
        &sensor.r#ref,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        attune_api::middleware::ApiError::Forbidden(ref message)
            if message == "Sensor log is outside the credential scope"
    ));

    let endpoint = "/api/v1/artifacts/ref/sensor_file_fixture/versions/file";
    let denied = ctx
        .post(
            endpoint,
            json!({"scope":"sensor","owner":"other.sensor","type":"file_text"}),
            Some(&own_token),
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let allocation = ctx
        .post(
            endpoint,
            json!({"scope":"sensor","owner":sensor.r#ref,"type":"file_text"}),
            Some(&own_token),
        )
        .await?;
    assert_eq!(allocation.status(), StatusCode::CREATED);
    let body: Value = allocation.json().await?;
    let path = body["data"]["file_path"].as_str().unwrap();
    let app = attune_api::server::Server::new(ctx.state.clone()).router();
    use axum::{body::Body, http::Request};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    assert!(
        LogStreamRepository::find_by_artifact_version(&ctx.pool, log.id)
            .await?
            .is_none()
    );
    let response = app
        .clone()
        .oneshot(
            Request::delete(format!(
                "/api/v1/internal/files/{}",
                log.file_path.as_deref().unwrap(),
            ))
            .header("authorization", format!("Bearer {own_token}"))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024).await?,
        "Runtime logs require their dedicated delivery endpoints"
    );

    let bytes = b"sensor file fixture";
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
    assert_eq!(
        axum::body::to_bytes(missing_digest.into_body(), 1024).await?,
        "This upload requires an allocated immutable version, size and digest"
    );
    let response = app
        .clone()
        .oneshot(
            Request::put(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {own_token}"))
                .header("content-length", bytes.len())
                .header("x-attune-sha256", hex::encode(Sha256::digest(bytes)))
                .body(Body::from(bytes.as_slice()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = app
        .oneshot(
            Request::get(format!("/api/v1/internal/files/{path}"))
                .header("authorization", format!("Bearer {own_token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await?
            .as_ref(),
        bytes
    );

    assert!(SensorWorkloadRepository::release(&ctx.pool, workload.fence()).await?);
    let AcquireSensorWorkloadOutcome::Acquired(lease) = SensorWorkloadRepository::acquire_or_renew(
        &ctx.pool,
        AcquireSensorWorkloadInput {
            sensor_id: sensor.id,
            worker_id: workload.worker_id,
            worker_instance: uuid::Uuid::new_v4(),
            lease_seconds: 300,
        },
    )
    .await?
    else {
        panic!("replacement sensor workload lease unavailable");
    };
    let replacement = SensorWorkloadRepository::begin_process(&ctx.pool, lease)
        .await?
        .unwrap();
    assert_ne!(replacement.generation, workload.generation);
    let mut tx = ctx.pool.begin().await?;
    FileEvidenceRetentionRepository::lock_capture(&mut tx).await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    SensorSchemaRepository::admit(
        &mut tx,
        &replacement,
        ctx.state.config.security.encryption_key.as_deref(),
    )
    .await?;
    tx.commit().await?;
    let same_sensor = attune_api::auth::middleware::AuthenticatedUser {
        claims: validate_token(
            &credential(&sensor.r#ref, replacement.fence())?,
            &ctx.state.jwt_config,
        )?,
    };
    let error = attune_api::secret_disclosure::authorize_sensor_runtime_log(
        &ctx.state,
        &same_sensor,
        log.id,
        &sensor.r#ref,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        attune_api::middleware::ApiError::Forbidden(ref message)
            if message == "Sensor log is outside the credential scope"
    ));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn sensor_log_metadata_checks_authority_after_lookup() -> helpers::Result<()> {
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
    } = sensor_log_fixture().await?;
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
    SensorSchemaRepository::attach_log_version(&mut tx, version.id, binding).await?;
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
    SensorSchemaRepository::attach_log_version(&mut tx, sealed.id, binding).await?;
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
            &ctx,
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
    ctx.cleanup().await?;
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
