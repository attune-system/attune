//! Integration tests for Artifact repository
//!
//! Tests cover CRUD operations, specialized queries, constraints,
//! enum handling, timestamps, and edge cases.

#[path = "support/object_log.rs"]
mod object_log_fixture;

use attune_common::models::enums::{
    ArtifactBodyState, ArtifactClassification, ArtifactType, ArtifactVisibility, LogStreamBackend,
    OwnerType, RetentionPolicyType,
};
use attune_common::repositories::artifact::{
    ArtifactRepository, ArtifactSearchFilters, ArtifactVersionRepository, CreateArtifactInput,
    CreateArtifactVersionInput, ExecutionLogKey, LogFailureStage, UpdateArtifactInput,
};
use attune_common::repositories::log_stream::LogStreamRepository;
use attune_common::repositories::maintenance::MaintenanceRepository;
use attune_common::repositories::{Create, Delete, FindById, FindByRef, List, Patch, Update};
use attune_common::Error;
use serde_json::Value;
use sqlx::postgres::PgListener;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod helpers;
use helpers::{create_test_pool, set_created_for_test, set_updated_for_test};

// Global counter for unique IDs across all tests
static GLOBAL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Test fixture for creating unique artifact data
struct ArtifactFixture {
    sequence: AtomicU64,
    test_id: String,
}

impl ArtifactFixture {
    fn new(test_name: &str) -> Self {
        let global_count = GLOBAL_COUNTER.fetch_add(1, Ordering::SeqCst);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        // Create unique test ID from test name, timestamp, and global counter
        let mut hasher = DefaultHasher::new();
        test_name.hash(&mut hasher);
        timestamp.hash(&mut hasher);
        global_count.hash(&mut hasher);
        let hash = hasher.finish();

        let test_id = format!("test_{}_{:x}", global_count, hash);

        Self {
            sequence: AtomicU64::new(0),
            test_id,
        }
    }

    fn unique_ref(&self, prefix: &str) -> String {
        let seq = self.sequence.fetch_add(1, Ordering::SeqCst);
        format!("{}_{}_ref_{}", prefix, self.test_id, seq)
    }

    fn unique_owner(&self, prefix: &str) -> String {
        let seq = self.sequence.fetch_add(1, Ordering::SeqCst);
        format!("{}_{}_owner_{}", prefix, self.test_id, seq)
    }

    fn create_input(&self, ref_suffix: &str) -> CreateArtifactInput {
        CreateArtifactInput {
            r#ref: self.unique_ref(ref_suffix),
            scope: OwnerType::System,
            owner: self.unique_owner("system"),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::default(),
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 5,
            name: None,
            description: None,
            content_type: None,
            data: None,
        }
    }
}

async fn setup_db() -> attune_common::test_database::TestDatabase {
    create_test_pool()
        .await
        .expect("Failed to create test pool")
}

#[tokio::test]
async fn sensor_download_retains_artifact_ownership() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("sensor_download_owner");
    let mut input = fixture.create_input("sensor_download");
    input.scope = OwnerType::Sensor;
    let change = UpdateArtifactInput {
        owner: Some(fixture.unique_owner("new_sensor")),
        ..Default::default()
    };
    let outcome = async {
        let artifact = ArtifactRepository::create(&pool, input).await?;
        let mut receipt = pool.begin().await?;
        let retained =
            ArtifactRepository::find_metadata_by_id_for_share(&mut receipt, artifact.id).await?;

        let mut writer = pool.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '100ms'")
            .execute(&mut *writer)
            .await?;
        let update_while_retained =
            ArtifactRepository::update(&mut *writer, artifact.id, change.clone()).await;
        writer.rollback().await?;

        receipt.commit().await?;
        let updated = ArtifactRepository::update(&pool, artifact.id, change.clone()).await?;
        Ok::<_, Error>((artifact, retained, update_while_retained, updated))
    }
    .await;
    pool.cleanup().await.unwrap();
    let (artifact, retained, update_while_retained, updated) = outcome.unwrap();

    assert_eq!(retained.unwrap().owner, artifact.owner);
    assert!(matches!(
        update_while_retained,
        Err(Error::Database(sqlx::Error::Database(error))) if error.code().as_deref() == Some("55P03")
    ));
    assert_eq!(Some(updated.owner), change.owner);
}

#[tokio::test]
async fn execution_log_allocation_bypasses_parent_advisory_locks() {
    let db = setup_db().await;
    let pool = db.pool();
    let fixture = ArtifactFixture::new("execution_log_allocation");
    let mut input = fixture.create_input("scoped_log");
    input.classification = ArtifactClassification::RuntimeLog;
    input.visibility = ArtifactVisibility::Private;
    input.retention_limit = 1;
    let parent = ArtifactRepository::create(pool, input.clone())
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let historical = ArtifactVersionRepository::create_log_pending_with_conn(
        &mut tx,
        parent.id,
        &parent.r#ref,
        LogStreamBackend::SharedFile,
        1,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    attune_common::repositories::log_stream::LogStreamRepository::create_with_backend_with_conn(
        &mut tx,
        historical.id,
        LogStreamBackend::SharedFile,
        1024,
        500,
    )
    .await
    .unwrap();
    ArtifactVersionRepository::mark_log_body_ready_in_transaction(
        &mut tx,
        historical.id,
        1,
        &"a".repeat(64),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();

    let ordinary_legacy = ArtifactVersionRepository::create(
        pool,
        CreateArtifactVersionInput {
            artifact: parent.id,
            content_type: Some("text/plain".into()),
            execution: Some(1),
            content: Some(b"ordinary legacy upload".to_vec()),
            content_json: None,
            file_path: None,
            meta: None,
            created_by: None,
        },
    )
    .await
    .unwrap();
    assert!(ordinary_legacy.version > historical.version);
    let legacy_producer =
        ArtifactVersionRepository::find_execution_log(pool, parent.id, 1, "stdout")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(legacy_producer.id, historical.id);

    let mut adoption = pool.begin().await.unwrap();
    ArtifactRepository::find_or_create_execution_log_parent(&mut adoption, input.clone())
        .await
        .unwrap();
    adoption.commit().await.unwrap();

    let mut listener = PgListener::connect_with(pool).await.unwrap();
    listener.listen_all(["artifact_updated"]).await.unwrap();
    let mut old_locks = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('workflow_log_artifact'),hashtext($1))")
        .bind(&parent.r#ref)
        .execute(&mut *old_locks)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('artifact_version'),hashtext($1))")
        .bind(parent.id.to_string())
        .execute(&mut *old_locks)
        .await
        .unwrap();

    let attempt = uuid::Uuid::new_v4();
    let allocate = |execution, attempt, assignment| {
        let input = input.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL lock_timeout='2s'")
                .execute(&mut *tx)
                .await
                .unwrap();
            let artifact = ArtifactRepository::find_or_create_execution_log_parent(&mut tx, input)
                .await
                .unwrap();
            let artifact = ArtifactRepository::pin_log_parent(&mut tx, artifact.id)
                .await
                .unwrap();
            let allocation = ArtifactVersionRepository::allocate_execution_log(
                &mut tx,
                &artifact,
                ExecutionLogKey {
                    execution,
                    channel: "stdout",
                    attempt,
                    assignment,
                },
                LogStreamBackend::SharedFile,
                1024,
                500,
            )
            .await
            .unwrap();
            (tx, allocation)
        }
    };
    let (first_tx, (first, first_stream, created)) = allocate(2, attempt, None).await;
    assert!(created);
    let (second_tx, (second, _, created)) = allocate(3, attempt, None).await;
    assert!(created);
    assert!(second.version > first.version);
    // The second execution can commit while the first holds its parent pin
    // and neither of the old advisory locks has been released.
    second_tx.commit().await.unwrap();
    first_tx.commit().await.unwrap();

    let (replay_tx, (replay, replay_stream, created)) = allocate(2, attempt, None).await;
    assert!(!created);
    assert_eq!((replay.id, replay_stream.id), (first.id, first_stream.id));
    replay_tx.commit().await.unwrap();
    let (replacement_tx, (replacement, _, created)) = allocate(2, uuid::Uuid::new_v4(), None).await;
    assert!(created);
    assert_ne!(replacement.file_path, first.file_path);
    replacement_tx.commit().await.unwrap();
    let (manager_tx, (manager, _, created)) = allocate(2, attempt, Some(10)).await;
    assert!(created);
    assert_ne!(manager.id, first.id);
    manager_tx.commit().await.unwrap();
    old_locks.rollback().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notice = listener.recv().await.unwrap();
            let payload: Value = serde_json::from_str(notice.payload()).unwrap();
            if payload["artifact_version_id"] == first.id {
                assert_eq!(payload["execution"], 2);
                assert_eq!(payload["version"], first.version);
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(listener);

    let old = ArtifactVersionRepository::find_execution_log(pool, parent.id, 1, "stdout")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (old.version, old.file_path),
        (historical.version, historical.file_path)
    );
    let latest = ArtifactVersionRepository::find_by_artifact_and_execution(pool, parent.id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.id, manager.id);
    assert_eq!(
        ArtifactVersionRepository::find_by_version(pool, parent.id, first.version)
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );

    // Reverse publication order must preserve metadata and ready-version
    // retention order, despite other higher ordinals still being pending.
    for (id, size) in [(second.id, 20), (first.id, 10)] {
        let mut tx = pool.begin().await.unwrap();
        ArtifactVersionRepository::mark_log_body_ready_in_transaction(
            &mut tx,
            id,
            size,
            &"a".repeat(64),
        )
        .await
        .unwrap()
        .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(
        ArtifactRepository::get_by_id(pool, parent.id)
            .await
            .unwrap()
            .size_bytes,
        Some(20)
    );
    let expired = MaintenanceRepository::find_expired_artifact_versions(pool, 10)
        .await
        .unwrap();
    assert!(expired.iter().any(|version| version.id == first.id));
    assert!(expired.iter().any(|version| version.id == historical.id));
    assert!(!expired.iter().any(|version| version.id == second.id));

    let mut cleanup = pool.begin().await.unwrap();
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut cleanup)
        .await
        .unwrap();
    ArtifactRepository::find_by_id_for_update(&mut cleanup, parent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        MaintenanceRepository::delete_artifact_version_and_refresh_with_conn(
            &mut cleanup,
            first.id,
            parent.id,
        )
        .await
        .unwrap(),
        (true, false)
    );
    cleanup.commit().await.unwrap();
    assert!(
        LogStreamRepository::find_by_artifact_version(pool, first.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        ArtifactRepository::get_by_id(pool, parent.id)
            .await
            .unwrap()
            .size_bytes,
        Some(20)
    );
    let ordinary = ArtifactVersionRepository::create(
        pool,
        CreateArtifactVersionInput {
            artifact: parent.id,
            content_type: Some("text/plain".into()),
            execution: Some(2),
            content: Some(b"ordinary append".to_vec()),
            content_json: None,
            file_path: None,
            meta: None,
            created_by: None,
        },
    )
    .await
    .unwrap();
    assert!(ordinary.version > manager.version);
    let newest = ArtifactVersionRepository::find_latest(pool, parent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(newest.id, ordinary.id);
    let producer = ArtifactVersionRepository::find_execution_log(pool, parent.id, 2, "stdout")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(producer.id, manager.id);

    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn log_pending_paths_are_version_scoped_when_artifact_refs_overlap() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("overlapping_log_paths");
    for backend in [
        LogStreamBackend::SharedFile,
        LogStreamBackend::ObjectSegments,
    ] {
        let mut first_input = fixture.create_input("overlapping_log");
        first_input.classification = ArtifactClassification::RuntimeLog;
        let mut second_input = first_input.clone();
        second_input.owner = fixture.unique_owner("other_owner");
        let first = ArtifactRepository::create(&pool, first_input)
            .await
            .unwrap();
        let second = ArtifactRepository::create(&pool, second_input)
            .await
            .unwrap();
        for transactional in [false, true] {
            let mut versions = Vec::new();
            for artifact in [&first, &second] {
                let version = if transactional {
                    let mut tx = pool.begin().await.unwrap();
                    let version = ArtifactVersionRepository::create_log_pending_with_conn(
                        &mut tx,
                        artifact.id,
                        &artifact.r#ref,
                        backend,
                        42,
                        serde_json::json!({"stream": "stderr"}),
                    )
                    .await
                    .unwrap();
                    tx.commit().await.unwrap();
                    version
                } else {
                    ArtifactVersionRepository::create_log_pending(
                        &pool,
                        artifact.id,
                        &artifact.r#ref,
                        backend,
                        "text/plain".to_string(),
                        Some(42),
                        None,
                        None,
                    )
                    .await
                    .unwrap()
                };
                versions.push(version);
            }
            assert_eq!(versions[0].version, versions[1].version);
            assert_ne!(
                versions[0].file_path, versions[1].file_path,
                "Different versions must never share a runtime log authorization path"
            );
            for version in versions {
                let path = version.file_path.as_deref().unwrap();
                assert!(path.starts_with(&format!("files/versions/{}/", version.id)));
                assert_eq!(
                    ArtifactVersionRepository::find_unique_by_file_path(&pool, path)
                        .await
                        .unwrap()
                        .unwrap()
                        .id,
                    version.id
                );
            }
        }
    }
    pool.cleanup().await.unwrap();
}

#[tokio::test]
async fn test_file_path_scope_queries_are_exact() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("file_path_scope_queries");
    let execution_id = 9_876_543_210_i64;
    let sensor_ref = fixture.unique_owner("sensor");
    let mut input = fixture.create_input("scoped_path");
    input.scope = OwnerType::Sensor;
    input.owner = sensor_ref.clone();
    let artifact = ArtifactRepository::create(&pool, input).await.unwrap();
    let file_path = format!("scoped/{}/v1.txt", fixture.test_id);

    let legacy = ArtifactVersionRepository::create(
        &pool,
        CreateArtifactVersionInput {
            artifact: artifact.id,
            execution: Some(execution_id),
            content_type: Some("text/plain".to_string()),
            content: None,
            content_json: None,
            file_path: Some(file_path.clone()),
            meta: None,
            created_by: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(legacy.body_state, None);
    assert_eq!(legacy.object_key, None);

    assert!(ArtifactVersionRepository::file_path_owned_by_execution(
        &pool,
        &file_path,
        execution_id
    )
    .await
    .unwrap());
    assert!(!ArtifactVersionRepository::file_path_owned_by_execution(
        &pool,
        &file_path,
        execution_id + 1
    )
    .await
    .unwrap());
    assert!(
        ArtifactVersionRepository::file_path_owned_by_sensor(&pool, &file_path, &sensor_ref)
            .await
            .unwrap()
    );
    assert!(!ArtifactVersionRepository::file_path_owned_by_sensor(
        &pool,
        &file_path,
        "other.sensor"
    )
    .await
    .unwrap());

    let mut other_input = fixture.create_input("conflicting_path");
    other_input.scope = OwnerType::Sensor;
    other_input.owner = "other.sensor".to_string();
    let other_artifact = ArtifactRepository::create(&pool, other_input)
        .await
        .unwrap();
    ArtifactVersionRepository::create(
        &pool,
        CreateArtifactVersionInput {
            artifact: other_artifact.id,
            execution: Some(execution_id + 1),
            content_type: Some("text/plain".to_string()),
            content: None,
            content_json: None,
            file_path: Some(file_path.clone()),
            meta: None,
            created_by: None,
        },
    )
    .await
    .unwrap();

    assert!(!ArtifactVersionRepository::file_path_owned_by_execution(
        &pool,
        &file_path,
        execution_id
    )
    .await
    .unwrap());
    assert!(
        !ArtifactVersionRepository::file_path_owned_by_sensor(&pool, &file_path, &sensor_ref)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn test_object_body_lifecycle_is_reserved_verified_and_immutable() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("object_body_lifecycle");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("object"))
        .await
        .unwrap();
    let pending = ArtifactVersionRepository::create_file_backed(
        &pool,
        artifact.id,
        &artifact.r#ref,
        "text/plain".to_string(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    assert_eq!(pending.body_state, Some(ArtifactBodyState::Pending));
    let pending_key = pending.object_key.as_deref().unwrap();
    let pending_upload_id = pending_key
        .strip_prefix(&format!("artifacts/{}/uploads/", artifact.id))
        .unwrap();
    uuid::Uuid::parse_str(pending_upload_id).unwrap();
    assert_eq!(pending.size_bytes, None);
    assert_eq!(pending.provider_version, None);
    assert_eq!(pending.sha256, None);

    let digest = "a".repeat(64);
    let ready = ArtifactVersionRepository::mark_body_ready(
        &pool,
        pending.id,
        "e:provider-version",
        17,
        &digest,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
    assert_eq!(ready.size_bytes, Some(17));
    assert_eq!(
        ready.provider_version.as_deref(),
        Some("e:provider-version")
    );
    assert_eq!(ready.sha256.as_deref(), Some(digest.as_str()));
    assert!(ArtifactVersionRepository::mark_body_ready(
        &pool,
        pending.id,
        "e:different",
        18,
        &"b".repeat(64),
    )
    .await
    .unwrap()
    .is_none());
    assert!(
        ArtifactVersionRepository::update_size_bytes(&pool, pending.id, 18)
            .await
            .is_err()
    );

    let deleting = ArtifactVersionRepository::mark_body_deleting(&pool, pending.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleting.body_state, Some(ArtifactBodyState::Deleting));

    let next = ArtifactVersionRepository::create_object_pending(
        &pool,
        artifact.id,
        None,
        "application/octet-stream".to_string(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(next.version, 2);
    assert_eq!(next.body_state, Some(ArtifactBodyState::Pending));
    let next_key = next.object_key.as_deref().unwrap();
    let next_upload_id = next_key
        .strip_prefix(&format!("artifacts/{}/uploads/", artifact.id))
        .unwrap();
    uuid::Uuid::parse_str(next_upload_id).unwrap();
    assert_ne!(next.object_key, pending.object_key);
}

#[tokio::test]
async fn test_log_stream_commits_in_order_and_seals_before_ready() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("immutable_log_stream");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("log_stream"))
        .await
        .unwrap();
    let version = ArtifactVersionRepository::create_log_pending(
        &pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::ObjectSegments,
        "text/plain".to_string(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(version.object_key.is_some());
    let stream = LogStreamRepository::create(&pool, version.id, 1024, 500)
        .await
        .unwrap();
    assert_eq!(stream.backend, LogStreamBackend::ObjectSegments);

    let mut tx = pool.begin().await.unwrap();
    let locked = LogStreamRepository::lock(&mut tx, stream.id).await.unwrap();
    assert!(LogStreamRepository::commit_segment(
        &mut tx,
        &locked,
        1,
        3,
        &"b".repeat(64),
        "logs/test/1",
        "provider-1",
    )
    .await
    .is_err());
    LogStreamRepository::commit_segment(
        &mut tx,
        &locked,
        0,
        3,
        &"a".repeat(64),
        "logs/test/0",
        "provider-0",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    object_log_fixture::admission(&mut tx).await.unwrap();
    let locked = LogStreamRepository::lock(&mut tx, stream.id).await.unwrap();
    assert_eq!(locked.next_sequence, 1);
    assert_eq!(locked.total_bytes, 3);
    object_log_fixture::seal(&mut tx, stream.id, false)
        .await
        .unwrap();
    ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut tx,
        version.id,
        "segments:1",
        locked.total_bytes,
        &"a".repeat(64),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();

    let sealed = LogStreamRepository::find_by_artifact_version(&pool, version.id)
        .await
        .unwrap()
        .unwrap();
    let ready = ArtifactVersionRepository::find_by_id(&pool, version.id)
        .await
        .unwrap()
        .unwrap();
    assert!(sealed.sealed);
    assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
}

#[tokio::test]
async fn log_segment_range_query_returns_only_intersecting_rows() {
    const SEGMENT_BYTES: i64 = 64 * 1024;
    const TEN_MIB_SEGMENTS: i64 = 10 * 1024 * 1024 / SEGMENT_BYTES;

    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("log_segment_range_query");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("range_query"))
        .await
        .unwrap();
    let version = ArtifactVersionRepository::create_log_pending(
        &pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::ObjectSegments,
        "text/plain".to_string(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let mut stream = LogStreamRepository::create(&pool, version.id, 64 * 1024, 500)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for sequence in 0..TEN_MIB_SEGMENTS {
        LogStreamRepository::commit_segment(
            &mut tx,
            &stream,
            sequence,
            SEGMENT_BYTES,
            &"a".repeat(64),
            &format!("logs/range-query/{sequence}"),
            &format!("v:{sequence}"),
        )
        .await
        .unwrap();
        stream.next_sequence += 1;
        stream.total_bytes += SEGMENT_BYTES;
    }
    tx.commit().await.unwrap();

    let one_mib_start = 4 * 1024 * 1024;
    let rows = LogStreamRepository::segments_in_byte_range(
        &pool,
        stream.id,
        one_mib_start,
        one_mib_start + 1024 * 1024,
    )
    .await
    .unwrap();

    assert_eq!(TEN_MIB_SEGMENTS, 160);
    assert_eq!(rows.len(), 16);
    assert_eq!(rows.first().unwrap().byte_start, one_mib_start);
    assert_eq!(rows.last().unwrap().byte_end, one_mib_start + 1024 * 1024);
}

#[tokio::test]
async fn log_stream_commit_and_seal_emit_compact_transactional_wakeups() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("log_stream_notifications");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("log_stream_notify"))
        .await
        .unwrap();
    let version = ArtifactVersionRepository::create_log_pending(
        &pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::ObjectSegments,
        "text/plain".to_string(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let stream = LogStreamRepository::create(&pool, version.id, 100_000, 500)
        .await
        .unwrap();
    let committed_bytes = 70_000 + GLOBAL_COUNTER.fetch_add(1, Ordering::SeqCst) as i64;
    let mut listener = PgListener::connect_with(&pool).await.unwrap();
    listener.listen("log_stream_changed").await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    let locked = LogStreamRepository::lock(&mut tx, stream.id).await.unwrap();
    LogStreamRepository::commit_segment(
        &mut tx,
        &locked,
        0,
        committed_bytes,
        &"a".repeat(64),
        &format!("logs/{}/notify", stream.id),
        "provider-notify",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let committed =
        receive_log_stream_change(&mut listener, stream.id, version.id, committed_bytes, false)
            .await;
    assert_eq!(committed.as_object().unwrap().len(), 4);

    let mut tx = pool.begin().await.unwrap();
    object_log_fixture::admission(&mut tx).await.unwrap();
    object_log_fixture::seal(&mut tx, stream.id, false)
        .await
        .unwrap();
    ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut tx,
        version.id,
        "segments:1",
        committed_bytes,
        &"a".repeat(64),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();

    let sealed =
        receive_log_stream_change(&mut listener, stream.id, version.id, committed_bytes, true)
            .await;
    assert_eq!(sealed.as_object().unwrap().len(), 4);
}

async fn receive_log_stream_change(
    listener: &mut PgListener,
    stream_id: i64,
    artifact_version_id: i64,
    total_bytes: i64,
    sealed: bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notification = listener.recv().await.unwrap();
            let payload: Value = serde_json::from_str(notification.payload()).unwrap();
            if payload["stream_id"] == stream_id
                && payload["artifact_version_id"] == artifact_version_id
                && payload["total_bytes"] == total_bytes
                && payload["sealed"] == sealed
            {
                return payload;
            }
        }
    })
    .await
    .expect("log stream notification timeout")
}

#[tokio::test]
async fn shared_file_log_stream_persists_backend_without_object_metadata() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("shared_file_log_stream");
    let mut input = fixture.create_input("shared_log");
    input.retention_limit = 1;
    let artifact = ArtifactRepository::create(&pool, input).await.unwrap();
    let version = ArtifactVersionRepository::create_log_pending(
        &pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::SharedFile,
        "text/plain".to_string(),
        None,
        None,
        Some("worker".to_string()),
    )
    .await
    .unwrap();
    let stream = LogStreamRepository::create_with_backend(
        &pool,
        version.id,
        LogStreamBackend::SharedFile,
        1024,
        500,
    )
    .await
    .unwrap();
    assert_eq!(stream.backend, LogStreamBackend::SharedFile);
    assert!(version.object_key.is_none());

    let mut tx = pool.begin().await.unwrap();
    LogStreamRepository::seal_shared_file(&mut tx, stream.id, 4, true)
        .await
        .unwrap();
    let ready = ArtifactVersionRepository::mark_log_body_ready_in_transaction(
        &mut tx,
        version.id,
        4,
        &"a".repeat(64),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
    assert_eq!(ready.size_bytes, Some(4));
    assert!(ready.object_key.is_none());
    assert!(ready.provider_version.is_none());
    assert!(LogStreamRepository::segments(&pool, stream.id)
        .await
        .unwrap()
        .is_empty());

    let newer = ArtifactVersionRepository::create_log_pending(
        &pool,
        artifact.id,
        &artifact.r#ref,
        LogStreamBackend::SharedFile,
        "text/plain".to_string(),
        None,
        None,
        Some("worker".to_string()),
    )
    .await
    .unwrap();
    LogStreamRepository::create_with_backend(
        &pool,
        newer.id,
        LogStreamBackend::SharedFile,
        1024,
        500,
    )
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    ArtifactVersionRepository::mark_log_body_ready_in_transaction(
        &mut tx,
        newer.id,
        1,
        &"b".repeat(64),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();

    let expired = MaintenanceRepository::find_expired_artifact_versions(&pool, 10)
        .await
        .unwrap();
    assert!(expired.iter().any(|candidate| candidate.id == version.id));
}

#[tokio::test]
async fn supervisor_reclaims_sealed_object_logs_after_retention_override() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("object_log_retention_override");
    let mut input = fixture.create_input("object_log");
    input.retention_limit = 9;
    let artifact = ArtifactRepository::create(&pool, input).await.unwrap();
    let mut versions = Vec::new();
    for index in 0..3 {
        let version = ArtifactVersionRepository::create_log_pending(
            &pool,
            artifact.id,
            &artifact.r#ref,
            LogStreamBackend::ObjectSegments,
            "text/plain".into(),
            None,
            None,
            Some("sensor".into()),
        )
        .await
        .unwrap();
        let stream = LogStreamRepository::create(&pool, version.id, 1024, 500)
            .await
            .unwrap();
        if index < 2 {
            let mut tx = pool.begin().await.unwrap();
            object_log_fixture::admission(&mut tx).await.unwrap();
            object_log_fixture::seal(&mut tx, stream.id, false)
                .await
                .unwrap();
            ArtifactVersionRepository::mark_body_ready_in_transaction(
                &mut tx,
                version.id,
                "segments:0",
                0,
                &"a".repeat(64),
            )
            .await
            .unwrap()
            .unwrap();
            tx.commit().await.unwrap();
        }
        versions.push(version.id);
    }
    ArtifactRepository::update(
        &pool,
        artifact.id,
        UpdateArtifactInput {
            retention_policy: Some(RetentionPolicyType::Versions),
            retention_limit: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let expired = MaintenanceRepository::find_expired_artifact_versions(&pool, 10)
        .await
        .unwrap();
    assert!(expired.iter().any(|candidate| candidate.id == versions[0]));
    assert!(!expired.iter().any(|candidate| candidate.id == versions[1]));
    assert!(!expired.iter().any(|candidate| candidate.id == versions[2]));
}

#[tokio::test]
async fn test_log_failure_state_is_sanitized_and_cannot_be_overwritten_by_ready() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("degraded_log_state");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("degraded_log"))
        .await
        .unwrap();
    let version = ArtifactVersionRepository::create_file_backed(
        &pool,
        artifact.id,
        &artifact.r#ref,
        "text/plain".to_string(),
        None,
        Some(serde_json::json!({"kind": "test_log"})),
        None,
    )
    .await
    .unwrap();

    let degraded =
        ArtifactVersionRepository::mark_log_degraded(&pool, version.id, LogFailureStage::Write)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(degraded.meta.as_ref().unwrap()["kind"], "test_log");
    assert_eq!(degraded.meta.as_ref().unwrap()["log_state"], "degraded");
    assert_eq!(degraded.meta.as_ref().unwrap()["log_failure"], "write");

    assert!(ArtifactVersionRepository::mark_log_ready(&pool, version.id)
        .await
        .unwrap()
        .is_none());
    let persisted = ArtifactVersionRepository::find_by_id(&pool, version.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.meta.unwrap()["log_state"], "degraded");
}

#[tokio::test]
async fn test_successful_log_seal_state_is_ready() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("ready_log_state");
    let artifact = ArtifactRepository::create(&pool, fixture.create_input("ready_log"))
        .await
        .unwrap();
    let version = ArtifactVersionRepository::create_file_backed(
        &pool,
        artifact.id,
        &artifact.r#ref,
        "text/plain".to_string(),
        None,
        Some(serde_json::json!({"kind": "test_log"})),
        None,
    )
    .await
    .unwrap();

    let ready = ArtifactVersionRepository::mark_log_ready(&pool, version.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.meta.as_ref().unwrap()["kind"], "test_log");
    assert_eq!(ready.meta.as_ref().unwrap()["log_state"], "ready");
    assert!(ready.meta.as_ref().unwrap().get("log_failure").is_none());
}

// ============================================================================
// Basic CRUD Tests
// ============================================================================

#[tokio::test]
async fn test_create_artifact() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("create_artifact");
    let input = fixture.create_input("basic");

    let artifact = ArtifactRepository::create(&pool, input.clone())
        .await
        .expect("Failed to create artifact");

    assert!(artifact.id > 0);
    assert_eq!(artifact.r#ref, input.r#ref);
    assert_eq!(artifact.scope, input.scope);
    assert_eq!(artifact.owner, input.owner);
    assert_eq!(artifact.r#type, input.r#type);
    assert_eq!(artifact.retention_policy, input.retention_policy);
    assert_eq!(artifact.retention_limit, input.retention_limit);
}

#[tokio::test]
async fn test_find_by_id_exists() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_id_exists");
    let input = fixture.create_input("find");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let found = ArtifactRepository::find_by_id(&pool, created.id)
        .await
        .expect("Failed to query artifact")
        .expect("Artifact not found");

    assert_eq!(found.id, created.id);
    assert_eq!(found.r#ref, created.r#ref);
    assert_eq!(found.scope, created.scope);
    assert_eq!(found.owner, created.owner);
}

#[tokio::test]
async fn test_find_by_id_not_exists() {
    let pool = setup_db().await;
    let non_existent_id = 999_999_999_999i64;

    let found = ArtifactRepository::find_by_id(&pool, non_existent_id)
        .await
        .expect("Failed to query artifact");

    assert!(found.is_none());
}

#[tokio::test]
async fn test_get_by_id_not_found_error() {
    let pool = setup_db().await;
    let non_existent_id = 999_999_999_998i64;

    let result = ArtifactRepository::get_by_id(&pool, non_existent_id).await;

    assert!(result.is_err());
    match result {
        Err(Error::NotFound { entity, .. }) => {
            assert_eq!(entity, "artifact");
        }
        _ => panic!("Expected NotFound error"),
    }
}

#[tokio::test]
async fn test_find_by_ref_exists() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_ref_exists");
    let input = fixture.create_input("ref_test");

    let created = ArtifactRepository::create(&pool, input.clone())
        .await
        .expect("Failed to create artifact");

    let found = ArtifactRepository::find_by_ref(&pool, &input.r#ref)
        .await
        .expect("Failed to query artifact")
        .expect("Artifact not found");

    assert_eq!(found.id, created.id);
    assert_eq!(found.r#ref, created.r#ref);
}

#[tokio::test]
async fn test_find_by_ref_not_exists() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_ref_not_exists");

    let found = ArtifactRepository::find_by_ref(&pool, &fixture.unique_ref("nonexistent"))
        .await
        .expect("Failed to query artifact");

    assert!(found.is_none());
}

#[tokio::test]
async fn test_list_artifacts() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("list");

    // Create multiple artifacts
    for i in 0..3 {
        let input = fixture.create_input(&format!("list_{}", i));
        ArtifactRepository::create(&pool, input)
            .await
            .expect("Failed to create artifact");
    }

    let artifacts = ArtifactRepository::list(&pool)
        .await
        .expect("Failed to list artifacts");

    // Should have at least the 3 we created
    assert!(artifacts.len() >= 3);

    // Should be ordered by created DESC (newest first)
    for i in 0..artifacts.len().saturating_sub(1) {
        assert!(artifacts[i].created >= artifacts[i + 1].created);
    }
}

#[tokio::test]
async fn test_search_artifacts_by_classification() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("search_by_classification");

    let mut general_input = fixture.create_input("general");
    general_input.classification = ArtifactClassification::General;
    let general = ArtifactRepository::create(&pool, general_input)
        .await
        .expect("Failed to create general artifact");

    let mut runtime_log_input = fixture.create_input("runtime_log");
    runtime_log_input.r#ref = format!("{}.stdout.log", fixture.unique_ref("runtime"));
    runtime_log_input.classification = ArtifactClassification::RuntimeLog;
    let runtime_log = ArtifactRepository::create(&pool, runtime_log_input)
        .await
        .expect("Failed to create runtime log artifact");

    let result = ArtifactRepository::search(
        &pool,
        &ArtifactSearchFilters {
            classification: Some(ArtifactClassification::RuntimeLog),
            limit: 50,
            offset: 0,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to search artifacts by classification");

    assert!(result
        .rows
        .iter()
        .any(|artifact| artifact.id == runtime_log.id));
    assert!(!result.rows.iter().any(|artifact| artifact.id == general.id));
}

#[tokio::test]
async fn test_update_artifact_ref() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("update_ref");
    let input = fixture.create_input("original");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let new_ref = fixture.unique_ref("updated");
    let update_input = UpdateArtifactInput {
        r#ref: Some(new_ref.clone()),
        ..Default::default()
    };

    let updated = ArtifactRepository::update(&pool, created.id, update_input)
        .await
        .expect("Failed to update artifact");

    assert_eq!(updated.id, created.id);
    assert_eq!(updated.r#ref, new_ref);
    assert_eq!(updated.scope, created.scope);
    assert!(updated.updated > created.updated);
}

#[tokio::test]
async fn test_update_artifact_all_fields() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("update_all");
    let input = fixture.create_input("original");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let update_input = UpdateArtifactInput {
        r#ref: Some(fixture.unique_ref("all_updated")),
        scope: Some(OwnerType::Identity),
        owner: Some(fixture.unique_owner("identity")),
        r#type: Some(ArtifactType::FileImage),
        visibility: Some(ArtifactVisibility::Public),
        classification: Some(ArtifactClassification::General),
        retention_policy: Some(RetentionPolicyType::Days),
        retention_limit: Some(30),
        name: Some(Patch::Set("Updated Name".to_string())),
        description: Some(Patch::Set("Updated description".to_string())),
        content_type: Some(Patch::Set("image/png".to_string())),
        size_bytes: Some(12345),
        data: Some(Patch::Set(serde_json::json!({"key": "value"}))),
    };

    let updated = ArtifactRepository::update(&pool, created.id, update_input.clone())
        .await
        .expect("Failed to update artifact");

    assert_eq!(updated.r#ref, update_input.r#ref.unwrap());
    assert_eq!(updated.scope, update_input.scope.unwrap());
    assert_eq!(updated.owner, update_input.owner.unwrap());
    assert_eq!(updated.r#type, update_input.r#type.unwrap());
    assert_eq!(
        updated.retention_policy,
        update_input.retention_policy.unwrap()
    );
    assert_eq!(
        updated.retention_limit,
        update_input.retention_limit.unwrap()
    );
}

#[tokio::test]
async fn test_update_artifact_no_changes() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("update_no_changes");
    let input = fixture.create_input("nochange");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let update_input = UpdateArtifactInput::default();

    let updated = ArtifactRepository::update(&pool, created.id, update_input)
        .await
        .expect("Failed to update artifact");

    assert_eq!(updated.id, created.id);
    assert_eq!(updated.r#ref, created.r#ref);
    assert_eq!(updated.updated, created.updated);
}

#[tokio::test]
async fn test_delete_artifact() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("delete");
    let input = fixture.create_input("delete");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let deleted = ArtifactRepository::delete(&pool, created.id)
        .await
        .expect("Failed to delete artifact");

    assert!(deleted);

    let found = ArtifactRepository::find_by_id(&pool, created.id)
        .await
        .expect("Failed to query artifact");

    assert!(found.is_none());
}

#[tokio::test]
async fn test_delete_artifact_not_exists() {
    let pool = setup_db().await;
    let non_existent_id = 999_999_999_997i64;

    let deleted = ArtifactRepository::delete(&pool, non_existent_id)
        .await
        .expect("Failed to delete artifact");

    assert!(!deleted);
}

// ============================================================================
// Enum Type Tests
// ============================================================================

#[tokio::test]
async fn test_artifact_all_types() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("all_types");

    let types = vec![
        ArtifactType::FileBinary,
        ArtifactType::FileDataTable,
        ArtifactType::FileImage,
        ArtifactType::FileText,
        ArtifactType::Other,
        ArtifactType::Progress,
        ArtifactType::Url,
    ];

    for artifact_type in types {
        let mut input = fixture.create_input(&format!("{:?}", artifact_type));
        input.r#type = artifact_type;

        let created = ArtifactRepository::create(&pool, input)
            .await
            .expect("Failed to create artifact");

        assert_eq!(created.r#type, artifact_type);
    }
}

#[tokio::test]
async fn test_artifact_all_scopes() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("all_scopes");

    let scopes = vec![
        OwnerType::System,
        OwnerType::Identity,
        OwnerType::Pack,
        OwnerType::Action,
        OwnerType::Sensor,
    ];

    for scope in scopes {
        let mut input = fixture.create_input(&format!("{:?}", scope));
        input.scope = scope;

        let created = ArtifactRepository::create(&pool, input)
            .await
            .expect("Failed to create artifact");

        assert_eq!(created.scope, scope);
    }
}

#[tokio::test]
async fn test_artifact_all_retention_policies() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("all_retention");

    let policies = vec![
        RetentionPolicyType::Versions,
        RetentionPolicyType::Days,
        RetentionPolicyType::Hours,
        RetentionPolicyType::Minutes,
    ];

    for policy in policies {
        let mut input = fixture.create_input(&format!("{:?}", policy));
        input.retention_policy = policy;

        let created = ArtifactRepository::create(&pool, input)
            .await
            .expect("Failed to create artifact");

        assert_eq!(created.retention_policy, policy);
    }
}

// ============================================================================
// Specialized Query Tests
// ============================================================================

#[tokio::test]
async fn test_find_by_scope() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_scope");

    // Create artifacts with different scopes
    let mut identity_input = fixture.create_input("identity_scope");
    identity_input.scope = OwnerType::Identity;
    let identity_artifact = ArtifactRepository::create(&pool, identity_input)
        .await
        .expect("Failed to create identity artifact");

    let mut system_input = fixture.create_input("system_scope");
    system_input.scope = OwnerType::System;
    ArtifactRepository::create(&pool, system_input)
        .await
        .expect("Failed to create system artifact");

    // Find by identity scope
    let identity_artifacts = ArtifactRepository::find_by_scope(&pool, OwnerType::Identity)
        .await
        .expect("Failed to find by scope");

    assert!(identity_artifacts
        .iter()
        .any(|a| a.id == identity_artifact.id));
    assert!(identity_artifacts
        .iter()
        .all(|a| a.scope == OwnerType::Identity));
}

#[tokio::test]
async fn test_find_by_owner() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_owner");

    let owner1 = fixture.unique_owner("owner1");
    let owner2 = fixture.unique_owner("owner2");

    // Create artifacts with different owners
    let mut input1 = fixture.create_input("owner1");
    input1.owner = owner1.clone();
    let artifact1 = ArtifactRepository::create(&pool, input1)
        .await
        .expect("Failed to create artifact 1");

    let mut input2 = fixture.create_input("owner2");
    input2.owner = owner2.clone();
    ArtifactRepository::create(&pool, input2)
        .await
        .expect("Failed to create artifact 2");

    // Find by owner1
    let owner1_artifacts = ArtifactRepository::find_by_owner(&pool, &owner1)
        .await
        .expect("Failed to find by owner");

    assert!(owner1_artifacts.iter().any(|a| a.id == artifact1.id));
    assert!(owner1_artifacts.iter().all(|a| a.owner == owner1));
}

#[tokio::test]
async fn test_find_by_type() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_type");

    // Create artifacts with different types
    let mut image_input = fixture.create_input("image");
    image_input.r#type = ArtifactType::FileImage;
    let image_artifact = ArtifactRepository::create(&pool, image_input)
        .await
        .expect("Failed to create image artifact");

    let mut text_input = fixture.create_input("text");
    text_input.r#type = ArtifactType::FileText;
    ArtifactRepository::create(&pool, text_input)
        .await
        .expect("Failed to create text artifact");

    // Find by image type
    let image_artifacts = ArtifactRepository::find_by_type(&pool, ArtifactType::FileImage)
        .await
        .expect("Failed to find by type");

    assert!(image_artifacts.iter().any(|a| a.id == image_artifact.id));
    assert!(image_artifacts
        .iter()
        .all(|a| a.r#type == ArtifactType::FileImage));
}

#[tokio::test]
async fn test_find_by_scope_and_owner() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_scope_and_owner");

    let pack_owner = fixture.unique_owner("pack");

    // Create artifact with pack scope and specific owner
    let mut pack_input = fixture.create_input("pack");
    pack_input.scope = OwnerType::Pack;
    pack_input.owner = pack_owner.clone();
    let pack_artifact = ArtifactRepository::create(&pool, pack_input)
        .await
        .expect("Failed to create pack artifact");

    // Create artifact with same scope but different owner
    let mut other_input = fixture.create_input("other");
    other_input.scope = OwnerType::Pack;
    other_input.owner = fixture.unique_owner("other");
    ArtifactRepository::create(&pool, other_input)
        .await
        .expect("Failed to create other artifact");

    // Find by scope and owner
    let artifacts =
        ArtifactRepository::find_by_scope_and_owner(&pool, OwnerType::Pack, &pack_owner)
            .await
            .expect("Failed to find by scope and owner");

    assert!(artifacts.iter().any(|a| a.id == pack_artifact.id));
    assert!(artifacts
        .iter()
        .all(|a| a.scope == OwnerType::Pack && a.owner == pack_owner));
}

#[tokio::test]
async fn test_find_by_retention_policy() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("find_by_retention");

    // Create artifacts with different retention policies
    let mut days_input = fixture.create_input("days");
    days_input.retention_policy = RetentionPolicyType::Days;
    let days_artifact = ArtifactRepository::create(&pool, days_input)
        .await
        .expect("Failed to create days artifact");

    let mut hours_input = fixture.create_input("hours");
    hours_input.retention_policy = RetentionPolicyType::Hours;
    ArtifactRepository::create(&pool, hours_input)
        .await
        .expect("Failed to create hours artifact");

    // Find by days retention policy
    let days_artifacts =
        ArtifactRepository::find_by_retention_policy(&pool, RetentionPolicyType::Days)
            .await
            .expect("Failed to find by retention policy");

    assert!(days_artifacts.iter().any(|a| a.id == days_artifact.id));
    assert!(days_artifacts
        .iter()
        .all(|a| a.retention_policy == RetentionPolicyType::Days));
}

// ============================================================================
// Timestamp Tests
// ============================================================================

#[tokio::test]
async fn test_timestamps_auto_set_on_create() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("timestamps_create");
    let input = fixture.create_input("timestamps");

    let artifact = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    assert!(artifact.created.timestamp() > 0);
    assert!(artifact.updated.timestamp() > 0);
    assert_eq!(artifact.created, artifact.updated);
}

#[tokio::test]
async fn test_updated_timestamp_changes_on_update() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("timestamps_update");
    let input = fixture.create_input("update_time");

    let created = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact");

    let original_updated = created.updated - chrono::Duration::seconds(1);
    set_updated_for_test(&pool, "artifact", created.id, original_updated).await;

    let update_input = UpdateArtifactInput {
        r#ref: Some(fixture.unique_ref("updated")),
        ..Default::default()
    };

    let updated = ArtifactRepository::update(&pool, created.id, update_input)
        .await
        .expect("Failed to update artifact");

    assert_eq!(updated.created, created.created);
    assert!(updated.updated > original_updated);
}

// ============================================================================
// Edge Cases and Validation Tests
// ============================================================================

#[tokio::test]
async fn test_artifact_with_empty_owner() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("empty_owner");
    let mut input = fixture.create_input("empty");
    input.owner = String::new();

    let artifact = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact with empty owner");

    assert_eq!(artifact.owner, "");
}

#[tokio::test]
async fn test_artifact_ref_rejects_path_separators() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("special_chars");
    let mut input = fixture.create_input("special");
    input.r#ref = format!(
        "{}_test/path/to/file-with-special_chars.txt",
        fixture.unique_ref("spec")
    );

    let error = ArtifactRepository::create(&pool, input)
        .await
        .expect_err("Artifact refs with path separators must be rejected");
    assert!(error.to_string().contains("must use dots"));
}

#[tokio::test]
async fn test_artifact_with_zero_retention_limit() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("zero_retention");
    let mut input = fixture.create_input("zero");
    input.retention_limit = 0;

    let artifact = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact with zero retention limit");

    assert_eq!(artifact.retention_limit, 0);
}

#[tokio::test]
async fn test_artifact_with_negative_retention_limit() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("negative_retention");
    let mut input = fixture.create_input("negative");
    input.retention_limit = -1;

    let artifact = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact with negative retention limit");

    assert_eq!(artifact.retention_limit, -1);
}

#[tokio::test]
async fn test_artifact_with_large_retention_limit() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("large_retention");
    let mut input = fixture.create_input("large");
    input.retention_limit = i32::MAX;

    let artifact = ArtifactRepository::create(&pool, input)
        .await
        .expect("Failed to create artifact with large retention limit");

    assert_eq!(artifact.retention_limit, i32::MAX);
}

#[tokio::test]
async fn test_artifact_with_long_ref() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("long_ref");
    let mut input = fixture.create_input("long");
    input.r#ref = format!("{}_{}", fixture.unique_ref("long"), "a".repeat(500));

    let artifact = ArtifactRepository::create(&pool, input.clone())
        .await
        .expect("Failed to create artifact with long ref");

    assert_eq!(artifact.r#ref, input.r#ref);
}

#[tokio::test]
async fn test_multiple_artifacts_same_ref_allowed() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("duplicate_ref");
    let same_ref = fixture.unique_ref("same");

    // Create first artifact
    let mut input1 = fixture.create_input("dup1");
    input1.r#ref = same_ref.clone();
    let artifact1 = ArtifactRepository::create(&pool, input1)
        .await
        .expect("Failed to create first artifact");

    // Create second artifact with same ref (should be allowed)
    let mut input2 = fixture.create_input("dup2");
    input2.r#ref = same_ref.clone();
    let artifact2 = ArtifactRepository::create(&pool, input2)
        .await
        .expect("Failed to create second artifact with same ref");

    assert_ne!(artifact1.id, artifact2.id);
    assert_eq!(artifact1.r#ref, artifact2.r#ref);
}

// ============================================================================
// Query Result Ordering Tests
// ============================================================================

#[tokio::test]
async fn test_find_by_scope_ordered_by_created() {
    let pool = setup_db().await;
    let fixture = ArtifactFixture::new("scope_ordering");

    // Create multiple artifacts with same scope
    let mut artifacts = Vec::new();
    for i in 0..3 {
        let mut input = fixture.create_input(&format!("order_{}", i));
        input.scope = OwnerType::Action;

        let artifact = ArtifactRepository::create(&pool, input)
            .await
            .expect("Failed to create artifact");
        artifacts.push(artifact);
    }
    set_created_for_test(
        &pool,
        "artifact",
        &artifacts
            .iter()
            .map(|artifact| artifact.id)
            .collect::<Vec<_>>(),
        chrono::Utc::now() - chrono::Duration::seconds(1),
    )
    .await;

    let found = ArtifactRepository::find_by_scope(&pool, OwnerType::Action)
        .await
        .expect("Failed to find by scope");

    // Find our test artifacts in the results
    let test_artifacts: Vec<_> = found
        .iter()
        .filter(|a| artifacts.iter().any(|ta| ta.id == a.id))
        .collect();

    assert_eq!(
        test_artifacts
            .iter()
            .map(|artifact| artifact.id)
            .collect::<Vec<_>>(),
        artifacts
            .iter()
            .rev()
            .map(|artifact| artifact.id)
            .collect::<Vec<_>>()
    );
}
