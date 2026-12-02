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

#[cfg(unix)]
#[tokio::test]
async fn legacy_environment_rebuilds_under_new_root_and_honors_the_installer_path() {
    use std::os::unix::fs::PermissionsExt;
    let (pool, temp, pack, runtime, _, _, _) = setup_runtime_fixture().await;
    let pack_path = temp.path().join("pack");
    std::fs::create_dir(&pack_path).unwrap();
    let command = pack_path.join("fixture-bootstrap");
    std::fs::write(
        &command,
        "#!/bin/sh\nprintf 'ready' > \"$1/fixture-marker\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(json!({"installers":[{
            "name":"bootstrap", "command":"fixture-bootstrap",
            "args":["{env_path}"], "env":{"PATH":"{pack_path}"}
        }]}))
        .execute(&*pool)
        .await
        .unwrap();
    let original = PackEnvironmentManager::with_base_path(pool.clone(), temp.path().join("old"));
    let replacement = PackEnvironmentManager::with_base_path(pool.clone(), temp.path().join("new"));
    let old = original
        .ensure_environment(pack.id, &pack.r#ref, runtime.id, &runtime.r#ref, &pack_path)
        .await
        .unwrap();
    let old_marker = std::path::Path::new(&old.env_path).join("fixture-marker");
    assert_eq!(std::fs::read_to_string(&old_marker).unwrap(), "ready");
    assert!(!replacement
        .verify_environment(pack.id, runtime.id)
        .await
        .unwrap());
    let new = replacement
        .ensure_environment(pack.id, &pack.r#ref, runtime.id, &runtime.r#ref, &pack_path)
        .await
        .unwrap();
    assert_ne!(new.env_path, old.env_path);
    assert_eq!(new.status, PackEnvironmentStatus::Ready);
    assert!(replacement
        .verify_environment(pack.id, runtime.id)
        .await
        .unwrap());
    assert_eq!(std::fs::read_to_string(&old_marker).unwrap(), "ready");
    original
        .delete_environment(pack.id, runtime.id)
        .await
        .unwrap();
    assert!(std::path::Path::new(&new.env_path)
        .join("fixture-marker")
        .is_file());
    pool.cleanup().await.unwrap();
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
        .claim_coordinated_environment(
            &target.env_key,
            worker_a.id,
            300,
            &env_path,
            Some("checksum-a"),
        )
        .await
        .expect("First claim query failed");
    assert_eq!(
        first_claim.as_ref().and_then(|row| row.claimed_by_worker),
        Some(worker_a.id)
    );

    let second_claim = manager
        .claim_coordinated_environment(
            &target.env_key,
            worker_b.id,
            300,
            &env_path,
            Some("checksum-a"),
        )
        .await
        .expect("Second claim query failed");
    assert!(
        second_claim.is_none(),
        "second worker should not steal an active claim"
    );

    assert!(manager
        .mark_coordinated_environment_failed(&first_claim.unwrap(), "install failed")
        .await
        .expect("Failed to mark coordinated environment as failed"));

    let retried_claim = manager
        .claim_coordinated_environment(
            &target.env_key,
            worker_b.id,
            300,
            &env_path,
            Some("checksum-a"),
        )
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

    let claim = manager
        .claim_coordinated_environment(
            &target.env_key,
            worker_a.id,
            300,
            &env_path,
            Some("checksum-a"),
        )
        .await
        .expect("Claim query failed")
        .expect("worker should claim target");

    assert!(manager
        .mark_coordinated_environment_ready(&claim)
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

#[tokio::test]
async fn coordinated_finish_is_fenced_to_the_claimed_destination_and_attempt() {
    let (pool, temp, pack, runtime, _, worker, _) = setup_runtime_fixture().await;
    let original_root = temp.path().join("one");
    let replacement_root = temp.path().join("two");
    let original = PackEnvironmentManager::with_base_path(pool.clone(), original_root.clone());
    let replacement =
        PackEnvironmentManager::with_base_path(pool.clone(), replacement_root.clone());
    let original_path = original_root.join(&pack.r#ref).join("python");
    let replacement_path = replacement_root.join(&pack.r#ref).join("python");
    let input = |path| UpsertCoordinatedEnvironmentInput {
        pack_id: pack.id,
        pack_ref: &pack.r#ref,
        runtime_id: runtime.id,
        runtime_ref: &runtime.r#ref,
        runtime_version: None,
        env_path: path,
        manifest_checksum: None,
    };
    let record = original
        .upsert_coordinated_environment(input(&original_path))
        .await
        .unwrap();
    let old = original
        .claim_coordinated_environment(&record.env_key, worker.id, 300, &original_path, None)
        .await
        .unwrap()
        .unwrap();

    let live = replacement
        .upsert_coordinated_environment(input(&replacement_path))
        .await
        .unwrap();
    assert_eq!(live.env_path, original_path.to_string_lossy());
    assert!(replacement
        .claim_coordinated_environment(&live.env_key, worker.id, 300, &replacement_path, None)
        .await
        .unwrap()
        .is_none());

    sqlx::query(
        "UPDATE pack_environment SET claim_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(old.id)
    .execute(&*pool)
    .await
    .unwrap();
    let record = replacement
        .upsert_coordinated_environment(input(&replacement_path))
        .await
        .unwrap();
    let new = replacement
        .claim_coordinated_environment(&record.env_key, worker.id, 300, &replacement_path, None)
        .await
        .unwrap()
        .unwrap();
    assert!(!original
        .mark_coordinated_environment_ready(&old)
        .await
        .unwrap());
    assert!(!original
        .mark_coordinated_environment_failed(&old, "stale result")
        .await
        .unwrap());
    assert!(replacement
        .mark_coordinated_environment_ready(&new)
        .await
        .unwrap());
    let record = replacement
        .get_coordinated_environment(&new.env_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, PackEnvironmentStatus::Ready);
    assert_eq!(record.env_path, replacement_path.to_string_lossy());
    assert!(replacement
        .coordinated_environment_ready_for(pack.id, runtime.id, &replacement_path, None)
        .await
        .unwrap());
    assert!(!original
        .coordinated_environment_ready_for(pack.id, runtime.id, &original_path, None)
        .await
        .unwrap());

    assert!(replacement
        .mark_coordinated_environment_outdated(&record)
        .await
        .unwrap());
    let first = replacement
        .claim_coordinated_environment(&record.env_key, worker.id, 300, &replacement_path, None)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE pack_environment SET claim_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(first.id)
    .execute(&*pool)
    .await
    .unwrap();
    let current = replacement
        .claim_coordinated_environment(&record.env_key, worker.id, 300, &replacement_path, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.env_path, current.env_path);
    assert_eq!(first.manifest_checksum, current.manifest_checksum);
    assert_eq!(first.claimed_by_worker, current.claimed_by_worker);
    assert!(!replacement
        .mark_coordinated_environment_ready(&first)
        .await
        .unwrap());
    assert!(!replacement
        .mark_coordinated_environment_failed(&first, "stale attempt")
        .await
        .unwrap());
    assert!(replacement
        .mark_coordinated_environment_ready(&current)
        .await
        .unwrap());
    assert!(!replacement
        .mark_coordinated_environment_outdated(&record)
        .await
        .unwrap());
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
    let old_claim = previous
        .claim_coordinated_environment(&old.env_key, worker.id, 300, &old_path, None)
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
        .mark_coordinated_environment_ready(&old_claim)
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
                "args": ["-c", r#"mkdir -p "$1/bin" && cp /bin/sh "$1/bin/python" || exit 19; exit 17"#, "fixture", "{env_path}"]
            }]
        }))
        .execute(&*pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE pack_environment ADD CHECK (status <> 'failed')")
        .execute(&*pool)
        .await
        .unwrap();
    let runtime_root = temp.path().join("envs");
    let destination = runtime_root.join(&pack.r#ref).join("python");
    let manager = PackEnvironmentManager::with_base_path(pool.clone(), runtime_root.clone());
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
        !destination.exists(),
        "incomplete interpreter must be removed"
    );
    assert!(attune_common::runtime_paths::try_read_runtime_environment(
        &runtime_root,
        &destination
    )
    .unwrap()
    .is_some());
    assert!(
        error.contains("fixture-failure") && error.contains("17"),
        "{error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn optional_legacy_installer_failure_is_fatal_after_forced_teardown() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let (pool, temp, pack, runtime, _, _, _) = setup_runtime_fixture().await;
    let pack_path = temp.path();
    let runtime_root = pack_path.join("envs");
    let destination = runtime_root.join(&pack.r#ref).join("python");
    let manager = PackEnvironmentManager::with_base_path(pool.clone(), runtime_root);
    let installers = |script: &str| {
        json!({
            "installers": [{
                "name": "optional-fixture",
                "command": "sh",
                "args": ["-c", script, "fixture", "{env_path}", "{pack_path}"],
                "optional": true,
                "order": 1
            }, {
                "name": "following-installer",
                "command": "sh",
                "args": ["-c", r#"printf ready > "$1/next-started""#, "fixture", "{pack_path}"],
                "order": 2
            }]
        })
    };
    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(installers(
            r#"printf partial > "$1/partial" && printf '%s\n' "$$" > "$2/setup-pid" || exit 19
polls=0
while [ ! -f "$2/release" ]; do
    polls=$((polls + 1))
    [ "$polls" -lt 200 ] || exit 20
    sleep 0.05
done"#,
        ))
        .execute(&*pool)
        .await
        .unwrap();

    let install =
        || manager.ensure_environment(pack.id, &pack.r#ref, runtime.id, &runtime.r#ref, pack_path);
    let hold_setup_group_open = async {
        let group = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(pack_path.join("setup-pid")) {
                    if let Ok(group) = value.trim().parse::<i32>() {
                        break group;
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;

        // Keep the group alive after its leader exits. The test owns this
        // direct child and reaps it even on systems without an orphan reaper.
        let mut member = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(group)
            .kill_on_drop(true)
            .spawn()?;
        std::fs::write(pack_path.join("release"), b"")?;
        timeout(Duration::from_secs(5), member.wait())
            .await
            .map_err(std::io::Error::other)?
    };
    let (result, member_status) = tokio::join!(install(), hold_setup_group_open);
    assert_eq!(member_status.unwrap().signal(), Some(libc::SIGKILL));
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("optional-fixture") && error.contains("process-tree teardown"),
        "{error}"
    );
    assert_eq!(
        manager
            .get_environment(pack.id, runtime.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        PackEnvironmentStatus::Failed
    );
    assert!(!destination.exists(), "confirmed shutdown permits removal");
    assert!(!pack_path.join("next-started").exists());

    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(installers(
            r#"printf partial > "$1/partial" || exit 19; kill -TERM "$$""#,
        ))
        .execute(&*pool)
        .await
        .unwrap();
    let error = install().await.unwrap_err().to_string();
    assert!(
        error.contains("optional-fixture") && error.contains("exit code None"),
        "{error}"
    );
    assert_eq!(
        manager
            .get_environment(pack.id, runtime.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        PackEnvironmentStatus::Failed
    );
    assert!(!destination.exists());
    assert!(!pack_path.join("next-started").exists());

    sqlx::query("UPDATE runtime SET installers = $2 WHERE id = $1")
        .bind(runtime.id)
        .bind(installers("exit 17"))
        .execute(&*pool)
        .await
        .unwrap();
    assert_eq!(
        install().await.unwrap().status,
        PackEnvironmentStatus::Ready
    );
    assert!(pack_path.join("next-started").is_file());
}
