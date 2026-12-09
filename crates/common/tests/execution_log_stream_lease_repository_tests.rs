mod helpers;

use attune_common::repositories::execution_log_stream_lease::{
    ExecutionLogStreamAdmission, ExecutionLogStreamLeaseRepository,
};
use helpers::create_test_pool;

fn acquired_lease(
    admission: ExecutionLogStreamAdmission,
) -> (uuid::Uuid, chrono::DateTime<chrono::Utc>) {
    match admission {
        ExecutionLogStreamAdmission::Acquired {
            lease_id,
            expires_at,
        } => (lease_id, expires_at),
        other => panic!("expected acquired lease, got {other:?}"),
    }
}

#[tokio::test]
async fn concurrent_replicas_enforce_cluster_global_limit() {
    let database = create_test_pool().await.expect("test database");
    let first_replica = database.pool().clone();
    let second_replica = database.pool().clone();

    let (first, second, third) = tokio::join!(
        ExecutionLogStreamLeaseRepository::acquire(&first_replica, 1, 2, 2, 30),
        ExecutionLogStreamLeaseRepository::acquire(&second_replica, 2, 2, 2, 30),
        ExecutionLogStreamLeaseRepository::acquire(&first_replica, 3, 2, 2, 30),
    );
    let admissions = [first.unwrap(), second.unwrap(), third.unwrap()];

    assert_eq!(
        admissions
            .iter()
            .filter(|result| matches!(result, ExecutionLogStreamAdmission::Acquired { .. }))
            .count(),
        2
    );
    assert_eq!(
        admissions
            .iter()
            .filter(|result| matches!(result, ExecutionLogStreamAdmission::GlobalLimit))
            .count(),
        1
    );
}

#[tokio::test]
async fn concurrent_replicas_scope_limit_to_signed_identity() {
    let database = create_test_pool().await.expect("test database");
    let first_replica = database.pool().clone();
    let second_replica = database.pool().clone();

    let (first, second, other_identity) = tokio::join!(
        ExecutionLogStreamLeaseRepository::acquire(&first_replica, 7, 3, 1, 30),
        ExecutionLogStreamLeaseRepository::acquire(&second_replica, 7, 3, 1, 30),
        ExecutionLogStreamLeaseRepository::acquire(&second_replica, 8, 3, 1, 30),
    );
    let same_identity = [first.unwrap(), second.unwrap()];

    assert_eq!(
        same_identity
            .iter()
            .filter(|result| matches!(result, ExecutionLogStreamAdmission::Acquired { .. }))
            .count(),
        1
    );
    assert_eq!(
        same_identity
            .iter()
            .filter(|result| matches!(result, ExecutionLogStreamAdmission::IdentityLimit))
            .count(),
        1
    );
    assert!(matches!(
        other_identity.unwrap(),
        ExecutionLogStreamAdmission::Acquired { .. }
    ));
}

#[tokio::test]
async fn expired_lease_is_recovered_after_replica_crash() {
    let database = create_test_pool().await.expect("test database");
    let (abandoned_lease, initial_expires_at) = acquired_lease(
        ExecutionLogStreamLeaseRepository::acquire(&database, 1, 1, 1, 300)
            .await
            .unwrap(),
    );
    assert!(matches!(
        ExecutionLogStreamLeaseRepository::acquire(&database, 2, 1, 1, 30)
            .await
            .unwrap(),
        ExecutionLogStreamAdmission::GlobalLimit
    ));

    let expired: bool = sqlx::query_scalar(
        "UPDATE execution_log_stream_lease \
         SET expires_at = clock_timestamp() - INTERVAL '1 second' \
         WHERE id = $1 \
         RETURNING expires_at <= clock_timestamp()",
    )
    .bind(abandoned_lease)
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert!(
        expired,
        "database did not observe the abandoned lease as expired"
    );

    let recovered = ExecutionLogStreamLeaseRepository::acquire(&database, 2, 1, 1, 300)
        .await
        .unwrap();
    assert!(
        matches!(recovered, ExecutionLogStreamAdmission::Acquired { .. }),
        "expired lease was not recovered: initial_expires_at={initial_expires_at}, expired={expired}, admission={recovered:?}"
    );
}

#[tokio::test]
async fn release_and_renewal_control_lease_lifetime() {
    let database = create_test_pool().await.expect("test database");
    let (lease, initial_expires_at) = acquired_lease(
        ExecutionLogStreamLeaseRepository::acquire(&database, 1, 1, 1, 300)
            .await
            .unwrap(),
    );

    assert!(
        ExecutionLogStreamLeaseRepository::renew(&database, lease, 600)
            .await
            .unwrap()
    );
    let (renewed_expires_at, database_now): (
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    ) = sqlx::query_as(
        "SELECT expires_at, clock_timestamp() \
         FROM execution_log_stream_lease \
         WHERE id = $1",
    )
    .bind(lease)
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert!(
        renewed_expires_at > initial_expires_at,
        "renewal did not extend lease: initial={initial_expires_at}, renewed={renewed_expires_at}"
    );
    assert!(
        renewed_expires_at > database_now,
        "renewed lease is not active: database_now={database_now}, expires_at={renewed_expires_at}"
    );
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&database)
            .await
            .unwrap(),
        1
    );
    assert!(ExecutionLogStreamLeaseRepository::release(&database, lease)
        .await
        .unwrap());
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(&database)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn slot_admission_bypasses_old_lock_and_respects_lowered_limit() {
    let database = create_test_pool().await.unwrap();
    let pool = database.pool();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('execution_log_stream_admission', 0))",
    )
    .execute(&mut *blocker)
    .await
    .unwrap();

    let claim = |global, per_identity| async move {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ExecutionLogStreamLeaseRepository::acquire(pool, 1, global, per_identity, 30),
        )
        .await
        .expect("admission waited behind the former advisory lock")
        .unwrap()
    };
    let (first, _) = acquired_lease(claim(3, 3).await);
    let (second, _) = acquired_lease(claim(3, 3).await);
    let (third, _) = acquired_lease(claim(3, 3).await);
    assert!(ExecutionLogStreamLeaseRepository::release(pool, first)
        .await
        .unwrap());
    assert_eq!(claim(2, 2).await, ExecutionLogStreamAdmission::GlobalLimit);
    assert_eq!(
        claim(3, 2).await,
        ExecutionLogStreamAdmission::IdentityLimit
    );
    assert!(ExecutionLogStreamLeaseRepository::release(pool, second)
        .await
        .unwrap());
    let (replacement, _) = acquired_lease(claim(2, 2).await);
    assert_ne!(replacement, first);
    assert!(!ExecutionLogStreamLeaseRepository::renew(pool, first, 30)
        .await
        .unwrap());
    assert!(ExecutionLogStreamLeaseRepository::release(pool, third)
        .await
        .unwrap());
    assert!(
        ExecutionLogStreamLeaseRepository::release(pool, replacement)
            .await
            .unwrap()
    );
    blocker.rollback().await.unwrap();
    database.cleanup().await.unwrap();
}

#[tokio::test]
async fn lowered_global_limit_cannot_admit_from_a_stale_snapshot() {
    lower_limit_race(2, 3, ExecutionLogStreamAdmission::GlobalLimit).await;
}

#[tokio::test]
async fn lowered_identity_limit_cannot_admit_from_a_stale_snapshot() {
    lower_limit_race(3, 2, ExecutionLogStreamAdmission::IdentityLimit).await;
}

async fn lower_limit_race(
    global: usize,
    per_identity: usize,
    expected: ExecutionLogStreamAdmission,
) {
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration;

    let database = create_test_pool().await.unwrap();
    let pool = database.pool();
    let search_path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(pool)
        .await
        .unwrap();
    let lower_replica = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(
            pool.connect_options()
                .as_ref()
                .clone()
                .application_name("lower_limit"),
        )
        .await
        .unwrap();

    let (released, _) = acquired_lease(
        ExecutionLogStreamLeaseRepository::acquire(pool, 1, 3, 3, 300)
            .await
            .unwrap(),
    );
    acquired_lease(
        ExecutionLogStreamLeaseRepository::acquire(pool, 1, 3, 3, 300)
            .await
            .unwrap(),
    );

    // Pause both claims after selection. Only the lower replica waits when
    // selecting slot zero, so a higher-replica retry can still use that slot.
    sqlx::raw_sql(
        "CREATE FUNCTION pause_test_log_lease() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.global_slot = 2 OR current_setting('application_name') = 'lower_limit' THEN
                 PERFORM pg_advisory_xact_lock(90721, NEW.global_slot::int);
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER pause_test_log_lease BEFORE INSERT ON execution_log_stream_lease
         FOR EACH ROW EXECUTE FUNCTION pause_test_log_lease()",
    )
    .execute(pool)
    .await
    .unwrap();

    let mut hold_higher = pool.begin().await.unwrap();
    let mut hold_lower = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(90721, 2)")
        .execute(&mut *hold_higher)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(90721, 0)")
        .execute(&mut *hold_lower)
        .await
        .unwrap();

    let wait_for_insert = |slot: i64| async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks
                     WHERE locktype = 'advisory' AND database =
                         (SELECT oid FROM pg_database WHERE datname = current_database())
                       AND classid = 90721 AND objid::bigint = $1 AND NOT granted)",
                )
                .bind(slot)
                .fetch_one(pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the replica did not reach its gated insert");
    };
    let higher_pool = pool.clone();
    let higher = tokio::spawn(async move {
        ExecutionLogStreamLeaseRepository::acquire(&higher_pool, 1, 3, 3, 300).await
    });
    wait_for_insert(2).await;
    assert!(ExecutionLogStreamLeaseRepository::release(pool, released)
        .await
        .unwrap());
    let lower_pool = lower_replica.clone();
    let mut lower = tokio::spawn(async move {
        ExecutionLogStreamLeaseRepository::acquire(&lower_pool, 1, global, per_identity, 300).await
    });
    tokio::select! {
        () = wait_for_insert(0) => {}
        result = &mut lower => panic!("lower-limit admission completed before its gated insert: {result:?}"),
    }

    hold_higher.commit().await.unwrap();
    acquired_lease(
        tokio::time::timeout(Duration::from_secs(10), higher)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    );
    hold_lower.commit().await.unwrap();
    let lower = tokio::time::timeout(Duration::from_secs(10), lower)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(lower, expected);
    assert_eq!(
        ExecutionLogStreamLeaseRepository::active_count(pool)
            .await
            .unwrap(),
        2
    );
    lower_replica.close().await;
    database.cleanup().await.unwrap();
}
