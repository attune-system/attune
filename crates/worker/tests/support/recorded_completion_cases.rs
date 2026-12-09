use super::*;
use attune_common::{
    artifact_transport::{ArtifactFileTransport, VolumeTransport},
    auth::jwt::JwtConfig,
    models::{LogStreamBackend, RetentionPolicyType, WorkerType},
    repositories::{
        runtime::{CreateWorkerInput, WorkerRepository},
        worker_delivery::WorkerDeliveryRepository,
    },
};
use attune_worker::completion::{allocate_log, register, CompletionTransport};
use std::sync::Arc;
use uuid::Uuid;

#[tokio::test]
async fn recorded_shared_volume_completion_is_bounded_and_revalidates_terminal_source() {
    attune_common::auth::crypto_provider::install();
    let fixture = fixture(true).await;
    let worker = WorkerRepository::create(
        &fixture.db,
        CreateWorkerInput {
            name: "completion-worker".into(),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(attune_common::models::WorkerStatus::Active),
            capabilities: None,
            meta: None,
        },
    )
    .await
    .unwrap();
    let execution = ExecutionRepository::update(
        &fixture.db,
        fixture.execution,
        UpdateExecutionInput {
            worker: Some(worker.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let instance = Uuid::new_v4();
    let mutation = sqlx::query("UPDATE execution SET executable_snapshot=jsonb_set(executable_snapshot,'{executable,action,id}',to_jsonb($2::bigint)) WHERE id=$1")
        .bind(execution.id).bind(i64::MAX).execute(&fixture.db).await.unwrap_err();
    assert!(matches!(mutation, sqlx::Error::Database(ref error)
        if error.message().contains("Admitted runtime executable metadata is immutable")));
    // A stale caller copy must not choose the completion owner or deadline.
    let mut stale = execution.clone();
    stale.action_ref = "untrusted.reused_name".into();
    stale.timeout_seconds = Some(1);
    stale
        .executable_snapshot
        .as_mut()
        .unwrap()
        .executable
        .action
        .id = i64::MAX;
    let pinned: attune_common::models::ExecutionExecutableSnapshot =
        execution.executable_snapshot.clone().unwrap();
    let expected_timeout = [
        execution.timeout_seconds,
        execution
            .workflow_task
            .as_ref()
            .and_then(|task| task.timeout_seconds),
        pinned.executable.action.timeout_seconds,
    ]
    .into_iter()
    .flatten()
    .filter_map(|seconds| u64::try_from(seconds).ok())
    .find(|seconds| *seconds > 0)
    .unwrap_or_else(attune_common::config::app_default_execution_timeout_seconds);
    let registered_after = chrono::Utc::now();
    let context = register(fixture.db.pool(), &stale, worker.id, instance)
        .await
        .unwrap()
        .unwrap();
    assert!(
        context.deadline
            >= registered_after + chrono::Duration::seconds(expected_timeout as i64 + 60)
    );
    let allocate = |stream| {
        allocate_log(
            fixture.db.pool(),
            &stale,
            &context,
            stream,
            LogStreamBackend::SharedFile,
            RetentionPolicyType::Versions,
            10,
            1024,
            500,
            4,
        )
    };
    let (first, duplicate) =
        tokio::join!(Box::pin(allocate("stdout")), Box::pin(allocate("stdout")));
    let (path, version) = first.unwrap();
    assert_eq!(duplicate.unwrap(), (path.clone(), version));
    let (stderr_path, stderr_version) = allocate("stderr").await.unwrap();
    assert_ne!(stderr_path, path);
    assert_ne!(stderr_version, version);
    let pinned_root = attune_common::worker_delivery::log_reference(&execution, "stdout").unwrap();
    assert!(path.starts_with(&format!(
        "files/versions/{version}/{}/",
        pinned_root.replace('.', "/")
    )));
    let mut stale_context = context.clone();
    stale_context.attempt = Uuid::new_v4();
    assert!(allocate_log(
        fixture.db.pool(),
        &execution,
        &stale_context,
        "stderr",
        LogStreamBackend::SharedFile,
        RetentionPolicyType::Versions,
        10,
        1024,
        500,
        4
    )
    .await
    .is_err());
    let root = tempfile::tempdir().unwrap();
    let base: Arc<dyn ArtifactFileTransport> =
        Arc::new(VolumeTransport::new(root.path().to_str().unwrap()));
    assert!(CompletionTransport::for_version(
        fixture.db.pool(),
        version,
        worker.id,
        Uuid::new_v4(),
        base.clone(),
        "http://127.0.0.1:1",
        &JwtConfig::default()
    )
    .await
    .is_err());
    let transport = CompletionTransport::for_version(
        fixture.db.pool(),
        version,
        worker.id,
        instance,
        base,
        "http://127.0.0.1:1",
        &JwtConfig::default(),
    )
    .await
    .unwrap();
    ExecutionRepository::update(
        &fixture.db,
        execution.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(allocate("stdout").await.is_err());
    let encoded = attune_common::runtime_read_log::encode(
        "worker-completion-frame-test-key",
        execution.id,
        version,
        0,
        b"abcd",
    )
    .unwrap();
    assert!(encoded.len() > 4);
    // Simulate bytes reaching storage while their DB transaction rolls back.
    let on_disk = root.path().join(&path);
    tokio::fs::create_dir_all(on_disk.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&on_disk, b"x").await.unwrap();
    assert!(transport.append_log_file(&path, &encoded).await.is_err());
    assert_eq!(tokio::fs::read(&on_disk).await.unwrap(), b"x");
    tokio::fs::write(&on_disk, b"").await.unwrap();
    transport.append_log_file(&path, &encoded).await.unwrap();
    let stream_before =
        attune_common::repositories::log_stream::LogStreamRepository::find_by_artifact_version(
            fixture.db.pool(),
            version,
        )
        .await
        .unwrap()
        .unwrap();
    // The replay reached the shared file first. The original allocator's
    // delayed initialization must leave both the bytes and frontier intact.
    transport
        .write_file(&path, b"", Some("text/plain"))
        .await
        .unwrap();
    let stream_after =
        attune_common::repositories::log_stream::LogStreamRepository::find_by_artifact_version(
            fixture.db.pool(),
            version,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stream_after.next_sequence, stream_after.total_bytes),
        (stream_before.next_sequence, stream_before.total_bytes),
    );
    let oversized =
        vec![b'x'; attune_common::runtime_read_log::maximum_encoded_bytes(4).unwrap() as usize];
    assert!(transport.append_log_file(&path, &oversized).await.is_err());
    assert_eq!(
        tokio::fs::read(root.path().join(&path)).await.unwrap(),
        encoded
    );
    let mut conn = fixture.db.acquire().await.unwrap();
    assert!(
        WorkerDeliveryRepository::start(&mut conn, execution.id, worker.id)
            .await
            .is_err()
    );
    drop(conn);
    assert!(transport.open_reader(&path, 0).await.is_err());
    assert!(transport.delete_file(&path).await.is_err());
    IdentityRepository::update(
        &fixture.db,
        fixture.sponsor,
        UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Revocation is checked before any shared file append, even when terminal.
    assert!(transport.append_log_file(&path, b"").await.is_err());
    drop(transport);
    root.close().unwrap();
    fixture.db.cleanup().await.unwrap();
}

#[tokio::test]
async fn empty_selection_still_registers_a_purpose_specific_worker_delivery_permit() {
    attune_common::auth::crypto_provider::install();
    use attune_worker::recorded_credentials::{
        mint_recorded_execution_token, RecordedConsumerReadiness,
    };
    let fixture = match build_fixture(true, vec![]).await {
        Ok(fixture) => fixture,
        Err(_) => panic!("empty API selection still admits separately authorized inputs"),
    };
    let worker = WorkerRepository::create(
        &fixture.db,
        CreateWorkerInput {
            name: "empty-completion-worker".into(),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(attune_common::models::WorkerStatus::Active),
            capabilities: None,
            meta: None,
        },
    )
    .await
    .unwrap();
    let execution = ExecutionRepository::update(
        &fixture.db,
        fixture.execution,
        UpdateExecutionInput {
            worker: Some(worker.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(execution.permission_set_refs.is_empty());
    let config = JwtConfig::default();
    assert!(mint_recorded_execution_token(
        fixture.db.pool(),
        &execution,
        worker.id,
        Uuid::new_v4(),
        60,
        &config,
        RecordedConsumerReadiness::default()
    )
    .await
    .unwrap()
    .is_none());
    let instance = Uuid::new_v4();
    let context = register(fixture.db.pool(), &execution, worker.id, instance)
        .await
        .unwrap()
        .unwrap();
    let (_, version) = allocate_log(
        fixture.db.pool(),
        &execution,
        &context,
        "stderr",
        LogStreamBackend::SharedFile,
        RetentionPolicyType::Versions,
        10,
        1024,
        500,
        0,
    )
    .await
    .unwrap();
    let mut conn = fixture.db.acquire().await.unwrap();
    let permit = WorkerDeliveryRepository::for_version(&mut conn, version)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(permit.context, context.id);
    let token = attune_common::worker_delivery::mint(&context, &permit, &config).unwrap();
    let claims = attune_common::auth::jwt::validate_token(&token, &config).unwrap();
    assert!(attune_common::worker_delivery::credential(&claims)
        .unwrap()
        .is_some());
    assert!(claims.admitted_execution_credential().unwrap().is_none());
    drop(conn);
    fixture.db.cleanup().await.unwrap();
}
