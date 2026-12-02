//! Integration tests for coordinated pack environment claims.

use attune_common::models::enums::{WorkerStatus, WorkerType};
use attune_common::pack_environment::{
    PackEnvironmentManager, PackEnvironmentStatus, UpsertCoordinatedEnvironmentInput,
};
use attune_common::repositories::runtime::{
    CreateRuntimeInput, CreateWorkerInput, RuntimeRepository, WorkerRepository,
};
use attune_common::repositories::runtime_version::{
    CreateRuntimeVersionInput, RuntimeVersionRepository,
};
use attune_common::repositories::{Create, FindById};
use serde_json::json;
use tempfile::TempDir;

mod helpers;
use helpers::{create_test_pool, PackFixture};

async fn setup_runtime_fixture() -> (
    attune_common::test_database::TestDatabase,
    TempDir,
    attune_common::models::Pack,
    attune_common::models::Runtime,
    attune_common::models::RuntimeVersion,
    attune_common::models::Worker,
    attune_common::models::Worker,
) {
    let pool = create_test_pool()
        .await
        .expect("Failed to create test pool");
    let temp_dir = TempDir::new().expect("Failed to create temp dir");

    let pack = PackFixture::new_unique("pack_env_coordination")
        .create(&pool)
        .await
        .expect("Failed to create pack");

    let runtime = RuntimeRepository::create(
        &pool,
        CreateRuntimeInput {
            r#ref: format!("{}.python", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            description: Some("Python runtime".to_string()),
            name: "Python".to_string(),
            aliases: vec!["python".to_string()],
            distributions: json!({}),
            installation: None,
            execution_config: json!({
                "interpreter": {
                    "binary": "python3",
                    "args": ["-u"],
                    "file_extension": ".py"
                },
                "environment": {
                    "env_type": "virtualenv",
                    "dir_name": ".venv",
                    "create_command": ["python3", "-m", "venv", "{env_dir}"],
                    "interpreter_path": "{env_dir}/bin/python3"
                },
                "dependencies": {
                    "manifest_file": "requirements.txt",
                    "install_command": ["{interpreter}", "-m", "pip", "install", "-r", "{manifest_path}"]
                }
            }),
            auto_detected: false,
            detection_config: json!({}),
        },
    )
    .await
    .expect("Failed to create runtime");

    let runtime_version = RuntimeVersionRepository::create(
        &pool,
        CreateRuntimeVersionInput {
            runtime: runtime.id,
            runtime_ref: runtime.r#ref.clone(),
            version: "3.12.0".to_string(),
            version_major: Some(3),
            version_minor: Some(12),
            version_patch: Some(0),
            execution_config: runtime.execution_config.clone(),
            distributions: json!({}),
            is_default: true,
            available: true,
            meta: json!({}),
        },
    )
    .await
    .expect("Failed to create runtime version");

    let worker_a = WorkerRepository::create(
        &pool,
        CreateWorkerInput {
            name: format!("worker-a-{}", pack.r#ref),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(WorkerStatus::Active),
            capabilities: Some(json!({})),
            meta: None,
        },
    )
    .await
    .expect("Failed to create worker A");

    let worker_b = WorkerRepository::create(
        &pool,
        CreateWorkerInput {
            name: format!("worker-b-{}", pack.r#ref),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(WorkerStatus::Active),
            capabilities: Some(json!({})),
            meta: None,
        },
    )
    .await
    .expect("Failed to create worker B");

    (
        pool,
        temp_dir,
        pack,
        runtime,
        runtime_version,
        worker_a,
        worker_b,
    )
}

#[tokio::test]
async fn coordinated_environment_claims_single_owner_and_retrys_after_failure() {
    let (pool, temp_dir, pack, runtime, runtime_version, worker_a, worker_b) =
        setup_runtime_fixture().await;
    let manager =
        PackEnvironmentManager::with_base_path(pool.clone(), temp_dir.path().to_path_buf());
    let env_path = temp_dir.path().join("runtime_envs").join("python-3.12");

    let target = manager
        .upsert_coordinated_environment(UpsertCoordinatedEnvironmentInput {
            pack_id: pack.id,
            pack_ref: &pack.r#ref,
            runtime_id: runtime.id,
            runtime_ref: &runtime.r#ref,
            runtime_version: Some(&runtime_version),
            env_path: &env_path,
            manifest_checksum: Some("checksum-a"),
        })
        .await
        .expect("Failed to create coordinated environment");

    let first_claim = manager
        .claim_coordinated_environment(&target.env_key, worker_a.id, 300)
        .await
        .expect("First claim query failed");
    assert_eq!(
        first_claim.as_ref().and_then(|row| row.claimed_by_worker),
        Some(worker_a.id)
    );

    let second_claim = manager
        .claim_coordinated_environment(&target.env_key, worker_b.id, 300)
        .await
        .expect("Second claim query failed");
    assert!(
        second_claim.is_none(),
        "second worker should not steal an active claim"
    );

    assert!(manager
        .mark_coordinated_environment_failed(&target.env_key, worker_a.id, "install failed")
        .await
        .expect("Failed to mark coordinated environment as failed"));

    let retried_claim = manager
        .claim_coordinated_environment(&target.env_key, worker_b.id, 300)
        .await
        .expect("Retry claim query failed")
        .expect("second worker should be able to claim after failure");
    assert_eq!(retried_claim.claimed_by_worker, Some(worker_b.id));
}

#[tokio::test]
async fn coordinated_environment_becomes_outdated_when_manifest_checksum_changes() {
    let (pool, temp_dir, pack, runtime, runtime_version, worker_a, _worker_b) =
        setup_runtime_fixture().await;
    let manager =
        PackEnvironmentManager::with_base_path(pool.clone(), temp_dir.path().to_path_buf());
    let env_path = temp_dir.path().join("runtime_envs").join("python-3.12");

    let target = manager
        .upsert_coordinated_environment(UpsertCoordinatedEnvironmentInput {
            pack_id: pack.id,
            pack_ref: &pack.r#ref,
            runtime_id: runtime.id,
            runtime_ref: &runtime.r#ref,
            runtime_version: Some(&runtime_version),
            env_path: &env_path,
            manifest_checksum: Some("checksum-a"),
        })
        .await
        .expect("Failed to create coordinated environment");

    manager
        .claim_coordinated_environment(&target.env_key, worker_a.id, 300)
        .await
        .expect("Claim query failed")
        .expect("worker should claim target");

    assert!(manager
        .mark_coordinated_environment_ready(&target.env_key, worker_a.id, Some("checksum-a"))
        .await
        .expect("Failed to mark coordinated environment ready"));

    let updated = manager
        .upsert_coordinated_environment(UpsertCoordinatedEnvironmentInput {
            pack_id: pack.id,
            pack_ref: &pack.r#ref,
            runtime_id: runtime.id,
            runtime_ref: &runtime.r#ref,
            runtime_version: Some(&runtime_version),
            env_path: &env_path,
            manifest_checksum: Some("checksum-b"),
        })
        .await
        .expect("Failed to update coordinated environment");

    assert_eq!(updated.status, PackEnvironmentStatus::Outdated);
    assert_eq!(updated.manifest_checksum.as_deref(), Some("checksum-b"));

    let fetched = manager
        .get_coordinated_environment(&updated.env_key)
        .await
        .expect("Failed to fetch updated coordinated environment")
        .expect("coordinated environment should exist");
    assert_eq!(fetched.status, PackEnvironmentStatus::Outdated);
    assert_eq!(fetched.manifest_checksum.as_deref(), Some("checksum-b"));

    let runtime_version_id = fetched
        .runtime_version
        .expect("runtime version should be stored");
    let stored_version = RuntimeVersionRepository::find_by_id(&pool, runtime_version_id)
        .await
        .expect("Failed to load runtime version")
        .expect("runtime version should exist");
    assert_eq!(stored_version.version, "3.12.0");
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_environment_rebuilds_after_root_change_and_keeps_the_old_directory() {
    let (pool, temp, pack, runtime, _, worker, _) = setup_runtime_fixture().await;
    let old_root = temp.path().join("old");
    let new_root = temp.path().join("new");
    let pack_path = temp.path().join("pack");
    let old_path = old_root.join(&pack.r#ref).join("python");
    std::fs::create_dir_all(&old_path).unwrap();
    std::fs::create_dir(&pack_path).unwrap();
    std::fs::write(old_path.join("keep"), "previous environment").unwrap();
    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(json!({
            "installers": [{
                "name": "record-install",
                "command": "sh",
                "args": ["-c", r#"printf installed >> "$1/count"
i=0
while [ ! -f "$1/release" ]; do
    [ "$i" -lt 200 ] || exit 18
    i=$((i + 1))
    sleep 0.05
done
"#, "fixture", "{pack_path}"]
            }]
        }))
        .execute(&*pool)
        .await
        .unwrap();
    let previous = PackEnvironmentManager::with_base_path(pool.clone(), old_root);
    let old = previous
        .upsert_coordinated_environment(UpsertCoordinatedEnvironmentInput {
            pack_id: pack.id,
            pack_ref: &pack.r#ref,
            runtime_id: runtime.id,
            runtime_ref: &runtime.r#ref,
            runtime_version: None,
            env_path: &old_path,
            manifest_checksum: None,
        })
        .await
        .unwrap();
    previous
        .claim_coordinated_environment(&old.env_key, worker.id, 300)
        .await
        .unwrap()
        .unwrap();
    let schema = pool.schema().to_owned();
    let single_connection = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', quote_ident($1), false)")
                    .bind(schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let current =
        PackEnvironmentManager::with_base_path(single_connection.clone(), new_root.clone());
    let ensure =
        || current.ensure_environment(pack.id, &pack.r#ref, runtime.id, &runtime.r#ref, &pack_path);
    assert!(ensure()
        .await
        .unwrap_err()
        .to_string()
        .contains("An installer still owns"));
    assert!(current
        .delete_environment(pack.id, runtime.id)
        .await
        .unwrap_err()
        .to_string()
        .contains("An installer still owns"));
    assert!(previous
        .mark_coordinated_environment_ready(&old.env_key, worker.id, None)
        .await
        .unwrap());
    let new_path = new_root.join(&pack.r#ref).join("python");
    let pending = attune_common::runtime_paths::try_write_runtime_environment(&new_root, &new_path)
        .unwrap()
        .unwrap();
    pending.mark_pending().unwrap();
    assert!(ensure()
        .await
        .unwrap_err()
        .to_string()
        .contains("busy or awaiting setup cleanup"));
    assert!(!new_path.exists());
    pending.clear_pending().unwrap();
    drop(pending);
    let observe_install = async {
        let observation = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !pack_path.join("count").is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // A second caller must read the committed claim through the same
            // single-connection pool while the installer is still running.
            let installing = ensure().await?;
            let coordinated = current
                .upsert_coordinated_environment(UpsertCoordinatedEnvironmentInput {
                    pack_id: pack.id,
                    pack_ref: &pack.r#ref,
                    runtime_id: runtime.id,
                    runtime_ref: &runtime.r#ref,
                    runtime_version: None,
                    env_path: &new_root.join(&pack.r#ref).join("alternate"),
                    manifest_checksum: Some("alternate-checksum"),
                })
                .await?;
            let blocked = attune_common::runtime_cache::stage_pack_runtime_environment_removal(
                &new_root,
                &pack.r#ref,
                &[],
            )
            .err()
            .is_some_and(|error| error.to_string().contains("A legacy installer still owns"));
            Ok::<_, attune_common::Error>((installing, coordinated, blocked))
        })
        .await;
        std::fs::write(pack_path.join("release"), b"done").unwrap();
        observation
    };
    let (completed, observation) = tokio::join!(ensure(), observe_install);
    let completed = completed.expect("installer did not finish");
    let (installing, coordinated, blocked) = observation
        .expect("installer claim could not be observed while the command was blocked")
        .unwrap();
    assert_eq!(installing.status, PackEnvironmentStatus::Installing);
    assert_eq!(coordinated.status, PackEnvironmentStatus::Installing);
    assert_eq!(coordinated.manifest_checksum, None);
    assert_eq!(std::path::Path::new(&coordinated.env_path), new_path);
    assert!(blocked, "pack removal must wait for the installer");
    assert_eq!(completed.status, PackEnvironmentStatus::Ready);
    assert_eq!(std::path::Path::new(&completed.env_path), new_path);
    let staged = attune_common::runtime_cache::stage_pack_runtime_environment_removal(
        &new_root,
        &pack.r#ref,
        &[],
    )
    .expect("pack should be removable when the installer releases its lock");
    assert!(!new_path.exists());
    drop(staged);
    assert!(new_path.is_dir());
    single_connection.close().await;
    assert_eq!(
        std::fs::read_to_string(pack_path.join("count")).unwrap(),
        "installed"
    );

    // A manager with another configured root can remove the record without
    // removing a directory it no longer owns.
    previous
        .delete_environment(pack.id, runtime.id)
        .await
        .unwrap();
    assert!(previous
        .get_environment(pack.id, runtime.id)
        .await
        .unwrap()
        .is_none());
    assert!(new_root.join(&pack.r#ref).join("python").is_dir());
    assert_eq!(
        std::fs::read_to_string(old_path.join("keep")).unwrap(),
        "previous environment"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_install_returns_the_original_error_if_status_storage_fails() {
    let (pool, temp, pack, runtime, _, _, _) = setup_runtime_fixture().await;
    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(json!({
            "installers": [{
                "name": "fixture-failure",
                "command": "sh",
                "args": ["-c", "exit 17"]
            }]
        }))
        .execute(&*pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE pack_environment ADD CHECK (status <> 'failed')")
        .execute(&*pool)
        .await
        .unwrap();
    let manager = PackEnvironmentManager::with_base_path(pool.clone(), temp.path().join("envs"));
    let error = manager
        .ensure_environment(
            pack.id,
            &pack.r#ref,
            runtime.id,
            &runtime.r#ref,
            temp.path(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("fixture-failure") && error.contains("17"),
        "{error}"
    );
}
