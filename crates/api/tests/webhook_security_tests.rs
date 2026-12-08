//! Comprehensive integration tests for webhook security features (Phase 3)
//!
//! Tests cover:
//! - HMAC signature verification (SHA256, SHA512, SHA1)
//! - Rate limiting
//! - IP whitelisting
//! - Payload size limits
//! - Event logging
//! - Error scenarios

use attune_common::repositories::{
    pack::{CreatePackInput, PackRepository},
    trigger::{CreateTriggerInput, TriggerRepository},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;

mod helpers;

use helpers::TestContext;

async fn setup_test_context() -> TestContext {
    TestContext::new()
        .await
        .expect("Failed to create webhook security test context")
}

/// Helper to create a test pack
async fn create_test_pack(pool: &PgPool, name: &str) -> i64 {
    let input = CreatePackInput {
        r#ref: name.to_string(),
        label: format!("{} Pack", name),
        description: Some(format!("Test pack for {}", name)),
        version: "1.0.0".to_string(),
        conf_schema: serde_json::json!({}),
        config: serde_json::json!({}),
        meta: serde_json::json!({}),
        tags: vec![],
        runtime_deps: vec![],
        dependencies: vec![],
        is_standard: false,
        installers: json!({}),
    };

    let pack = PackRepository::create(pool, input)
        .await
        .expect("Failed to create pack");

    pack.id
}

/// Helper to create a test trigger
async fn create_test_trigger(
    pool: &PgPool,
    pack_id: i64,
    pack_ref: &str,
    trigger_ref: &str,
) -> i64 {
    let input = CreateTriggerInput {
        r#ref: trigger_ref.to_string(),
        pack: Some(pack_id),
        pack_ref: Some(pack_ref.to_string()),
        label: format!("{} Trigger", trigger_ref),
        description: Some(format!("Test trigger {}", trigger_ref)),
        enabled: true,
        param_schema: None,
        event_config_schema: None,
        out_schema: None,
        sensor: None,
        sensor_ref: None,
        is_adhoc: false,
        reference_visibility: Default::default(),
        reference_allowed_pack_refs: Vec::new(),
    };

    let trigger = TriggerRepository::create(pool, input)
        .await
        .expect("Failed to create trigger");

    trigger.id
}

/// Helper to generate HMAC signature
fn generate_hmac_signature(payload: &[u8], secret: &str, algorithm: &str) -> String {
    use hmac::{digest::KeyInit, Hmac, Mac};
    use sha1::Sha1;
    use sha2::{Sha256, Sha512};

    match algorithm {
        "sha256" => {
            type HmacSha256 = Hmac<Sha256>;
            let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(payload);
            let result = mac.finalize();
            format!("sha256={}", hex::encode(result.into_bytes()))
        }
        "sha512" => {
            type HmacSha512 = Hmac<Sha512>;
            let mut mac = HmacSha512::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(payload);
            let result = mac.finalize();
            format!("sha512={}", hex::encode(result.into_bytes()))
        }
        "sha1" => {
            type HmacSha1 = Hmac<Sha1>;
            let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(payload);
            let result = mac.finalize();
            format!("sha1={}", hex::encode(result.into_bytes()))
        }
        _ => panic!("Unsupported algorithm: {}", algorithm),
    }
}

// ============================================================================
// HMAC SIGNATURE TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_hmac_sha256_valid() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    // Create test data
    let pack_id = create_test_pack(&ctx.pool, "hmac_sha256_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "hmac_sha256_test",
        "hmac_sha256_test.trigger",
    )
    .await;

    // Enable webhooks
    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Configure HMAC
    let hmac_secret = "test-secret-key-12345";
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha256", "secret": hmac_secret}}),
    )
    .await
    .expect("Failed to configure HMAC");

    // Prepare webhook payload
    let webhook_payload = json!({
        "payload": {
            "event": "test_event",
            "data": {"foo": "bar"}
        }
    });
    let payload_bytes = serde_json::to_vec(&webhook_payload).unwrap();

    // Generate valid signature
    let signature = generate_hmac_signature(&payload_bytes, hmac_secret, "sha256");

    // Send webhook with valid signature
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .header("x-webhook-signature", signature)
                .body(Body::from(payload_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_webhook_hmac_sha512_valid() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "hmac_sha512_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "hmac_sha512_test",
        "hmac_sha512_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    let hmac_secret = "test-secret-sha512";
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha512", "secret": hmac_secret}}),
    )
    .await
    .expect("Failed to configure HMAC");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });
    let payload_bytes = serde_json::to_vec(&webhook_payload).unwrap();
    let signature = generate_hmac_signature(&payload_bytes, hmac_secret, "sha512");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .header("x-webhook-signature", signature)
                .body(Body::from(payload_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_webhook_hmac_invalid_signature() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "hmac_invalid_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "hmac_invalid_test",
        "hmac_invalid_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    let hmac_secret = "test-secret-key";
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha256", "secret": hmac_secret}}),
    )
    .await
    .expect("Failed to configure HMAC");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Send with invalid signature
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .header("x-webhook-signature", "sha256=invalid_signature_here")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_webhook_hmac_missing_signature() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "hmac_missing_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "hmac_missing_test",
        "hmac_missing_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha256", "secret": "secret"}}),
    )
    .await
    .expect("Failed to configure HMAC");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Send without signature header
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_webhook_hmac_wrong_secret() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "hmac_wrong_secret_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "hmac_wrong_secret_test",
        "hmac_wrong_secret_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    let hmac_secret = "correct-secret";
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha256", "secret": hmac_secret}}),
    )
    .await
    .expect("Failed to configure HMAC");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });
    let payload_bytes = serde_json::to_vec(&webhook_payload).unwrap();

    // Generate signature with wrong secret
    let wrong_signature = generate_hmac_signature(&payload_bytes, "wrong-secret", "sha256");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .header("x-webhook-signature", wrong_signature)
                .body(Body::from(payload_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// RATE LIMITING TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_rate_limit_enforced() {
    let ctx = setup_test_context().await;

    let pack_id = create_test_pack(&ctx.pool, "rate_limit_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "rate_limit_test",
        "rate_limit_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Configure rate limit: 3 requests per 60 seconds
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"rate_limit": {"enabled": true, "requests": 3, "window_seconds": 60}}),
    )
    .await
    .expect("Failed to configure rate limit");

    let send = || {
        ctx.app.clone().oneshot(
            Request::post(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload": {"message": "test"}}"#))
                .unwrap(),
        )
    };

    let outcome = async {
        let mut blocker = ctx.pool.begin().await?;
        sqlx::query("LOCK TABLE webhook_admission IN SHARE MODE")
            .execute(&mut *blocker)
            .await?;
        let busy = tokio::time::timeout(std::time::Duration::from_secs(10), send()).await;
        blocker.rollback().await?;

        // A lock timeout returns a retryable response without using a slot.
        let mut statuses = vec![busy??.status()];
        for _ in 0..4 {
            statuses.push(send().await?.status());
        }

        // Move just one reservation outside the rolling window without waiting
        // for real time to pass. The old audit entries stay in the window.
        sqlx::query(
            "UPDATE webhook_admission
             SET admitted_at = now() - interval '61 seconds', expires_at = now() - interval '1 second'
             WHERE id = (SELECT MIN(id) FROM webhook_admission WHERE trigger_id = $1)",
        )
        .bind(trigger_id)
        .execute(&ctx.pool)
        .await?;

        statuses.push(send().await?.status());
        statuses.push(send().await?.status());
        let reservations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM webhook_admission WHERE trigger_id = $1")
                .bind(trigger_id)
                .fetch_one(&ctx.pool)
                .await?;
        Ok::<_, Box<dyn std::error::Error>>((statuses, reservations))
    }
    .await;

    let (statuses, reservations) = match (outcome, ctx.cleanup().await) {
        (Ok(result), Ok(())) => result,
        (outcome, cleanup) => panic!("Webhook quota outcome {outcome:?}, cleanup {cleanup:?}"),
    };
    assert_eq!(
        statuses,
        [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS,
        ]
    );
    assert_eq!(
        reservations, 3,
        "the expired reservation should be reclaimed"
    );
}

#[tokio::test]
async fn concurrent_webhooks_share_quota_even_when_audit_inserts_fail() {
    use attune_api::{server::Server, state::AppState};
    use attune_common::{db::Database, repositories::event::EventRepository};
    use std::{net::SocketAddr, sync::Arc, time::Duration};

    const CAP: usize = 3;
    const REQUESTS: usize = 6;
    let ctx = setup_test_context().await;
    let pack_id = create_test_pack(&ctx.pool, "concurrent_quota").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "concurrent_quota",
        "concurrent_quota.trigger",
    )
    .await;
    let info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .unwrap();
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"rate_limit": {"enabled": true, "requests": CAP, "window_seconds": 60}}),
    )
    .await
    .unwrap();

    let replica_db = Database::new(&ctx.state.config.database).await.unwrap();
    let replica_state = Arc::new(AppState::new(
        replica_db.pool().clone(),
        ctx.state.config.as_ref().clone(),
    ));
    let replica = Server::new(replica_state.clone()).router();

    // Let reads proceed but hold every audit insert until all requests have
    // made their quota decision. Fail the inserts once they are released.
    sqlx::query("ALTER TABLE webhook_event_log ADD CHECK (status_code < 0)")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let mut audit_blocker = ctx.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE webhook_event_log IN SHARE MODE")
        .execute(&mut *audit_blocker)
        .await
        .unwrap();

    // Hold the first reservation inside its transaction. All other requests
    // for the scope must queue on the lock held by that same transaction.
    let mut quota_blocker = ctx.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE webhook_admission IN SHARE MODE")
        .execute(&mut *quota_blocker)
        .await
        .unwrap();

    let path = format!("/api/v1/webhooks/{}", info.webhook_key);
    let requests = futures::future::join_all((0..REQUESTS).map(|index| {
        let (app, peer) = if index % 2 == 0 {
            (ctx.app.clone(), "192.0.2.7:1234")
        } else {
            (replica.clone(), "[::ffff:192.0.2.7]:1234")
        };
        app.oneshot(
            Request::post(&path)
                .extension(axum::extract::ConnectInfo(
                    peer.parse::<SocketAddr>().unwrap(),
                ))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload": {"message": "concurrent"}}"#))
                .unwrap(),
        )
    }));

    async fn wait_for_locks(
        pool: &PgPool,
        query: &str,
        expected: i64,
    ) -> sqlx::Result<(bool, i64)> {
        let mut waiters = 0;
        let reached_barrier = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                waiters = sqlx::query_scalar::<_, i64>(query).fetch_one(pool).await?;
                if waiters == expected {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        match reached_barrier {
            Ok(result) => result.map(|()| (true, waiters)),
            Err(_) => Ok((false, waiters)),
        }
    }

    let observe_and_release = async {
        // Observe through the replica pool so the blockers and the primary
        // request handlers can occupy all connections in the primary pool.
        let pool = replica_db.pool();
        let quota = wait_for_locks(
            pool,
            "SELECT count(DISTINCT waiting.pid)
             FROM pg_locks AS reservation
             JOIN pg_locks AS holder ON holder.pid = reservation.pid
               AND holder.locktype = 'advisory' AND holder.granted
             JOIN pg_locks AS waiting ON waiting.database = holder.database
               AND waiting.classid = holder.classid AND waiting.objid = holder.objid
               AND waiting.objsubid = holder.objsubid
             WHERE reservation.database = (SELECT oid FROM pg_database WHERE datname = current_database())
               AND reservation.relation = 'webhook_admission'::regclass
               AND reservation.mode = 'RowExclusiveLock' AND NOT reservation.granted
               AND waiting.locktype = 'advisory' AND NOT waiting.granted",
            REQUESTS as i64 - 1,
        )
        .await;
        let quota_release = quota_blocker.rollback().await;
        let audit = wait_for_locks(
            pool,
            "SELECT count(*) FROM pg_locks
             WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
               AND relation = 'webhook_event_log'::regclass
               AND mode = 'RowExclusiveLock' AND NOT granted",
            REQUESTS as i64,
        )
        .await;
        let audit_release = audit_blocker.rollback().await;
        quota_release?;
        audit_release?;
        Ok::<_, sqlx::Error>((quota?, audit?))
    };

    let (responses, barriers) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), requests),
        observe_and_release
    );
    let events = EventRepository::find_by_trigger(&ctx.pool, trigger_id).await;
    let audits: sqlx::Result<i64> = sqlx::query_scalar("SELECT count(*) FROM webhook_event_log")
        .fetch_one(&ctx.pool)
        .await;

    drop(replica);
    let shutdown = replica_state
        .reclamation_cancellation
        .shutdown(tokio::time::Instant::now() + Duration::from_secs(10))
        .await;
    drop(replica_state);
    replica_db.pool().close().await;
    let cleanup = ctx.cleanup().await;

    let statuses: Vec<_> = responses
        .unwrap_or_else(|error| panic!(
            "Webhook requests timed out ({error}), replica shutdown {shutdown:?}, cleanup {cleanup:?}"
        ))
        .into_iter()
        .map(|response| response.unwrap().status())
        .collect();
    assert!(
        shutdown.is_ok() && cleanup.is_ok(),
        "Webhook responses {statuses:?}, replica shutdown {shutdown:?}, cleanup {cleanup:?}"
    );
    let ((quota_observed, quota_waiters), (audit_observed, audit_waiters)) = barriers.unwrap();
    let events = events.unwrap();
    let audits = audits.unwrap();

    assert!(
        quota_observed,
        "only {quota_waiters}/{} waited on the admission lock. Responses {statuses:?}",
        REQUESTS - 1
    );
    assert!(
        audit_observed,
        "only {audit_waiters}/{REQUESTS} reached the audit barrier. Responses {statuses:?}"
    );
    assert_eq!(
        events.len(),
        CAP,
        "persisted events with responses {statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|&&s| s == StatusCode::OK).count(),
        CAP
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&s| s == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        REQUESTS - CAP
    );
    assert_eq!(audits, 0);
}

#[tokio::test]
async fn test_webhook_rate_limit_disabled() {
    let ctx = setup_test_context().await;

    let pack_id = create_test_pack(&ctx.pool, "no_rate_limit_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "no_rate_limit_test",
        "no_rate_limit_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Ensure rate limiting is disabled (default)
    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Send multiple requests - all should succeed
    for _ in 0..10 {
        let app = ctx.app.clone();
        let response = app
            .oneshot(
                Request::builder()
                    .extension(axum::extract::ConnectInfo(
                        "192.168.1.100:12345"
                            .parse::<std::net::SocketAddr>()
                            .unwrap(),
                    ))
                    .method("POST")
                    .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }
}

// ============================================================================
// IP WHITELISTING TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_ip_whitelist_allowed() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "ip_whitelist_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "ip_whitelist_test",
        "ip_whitelist_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Configure IP whitelist
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"ip_whitelist": {"enabled": true, "ips": ["192.168.1.0/24", "10.0.0.1"]}}),
    )
    .await
    .expect("Failed to configure IP whitelist");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Test with allowed IP in CIDR range
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Test with exact match IP
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "10.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_webhook_ip_whitelist_blocked() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "ip_blocked_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "ip_blocked_test",
        "ip_blocked_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"ip_whitelist": {"enabled": true, "ips": ["192.168.1.0/24"]}}),
    )
    .await
    .expect("Failed to configure IP whitelist");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Test with IP not in whitelist
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "8.8.8.8:12345".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ============================================================================
// PAYLOAD SIZE LIMIT TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_payload_size_limit_enforced() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "size_limit_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "size_limit_test",
        "size_limit_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Set small payload limit: 1 KB
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"payload_size_limit_kb": 1}),
    )
    .await
    .expect("Failed to set payload size limit");

    // Create a large payload (> 1 KB)
    let large_data = "x".repeat(2000);
    let webhook_payload = json!({
        "payload": {
            "large_field": large_data
        }
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_webhook_payload_size_within_limit() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "size_ok_test").await;
    let trigger_id =
        create_test_trigger(&ctx.pool, pack_id, "size_ok_test", "size_ok_test.trigger").await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Set payload limit: 10 KB
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"payload_size_limit_kb": 10}),
    )
    .await
    .expect("Failed to set payload size limit");

    // Create a small payload (< 10 KB)
    let webhook_payload = json!({
        "payload": {
            "message": "This is a small payload"
        }
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

// ============================================================================
// EVENT LOGGING TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_event_logging_success() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "event_log_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "event_log_test",
        "event_log_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .header("user-agent", "TestAgent/1.0")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify event was logged
    let log_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM webhook_event_log WHERE trigger_id = $1")
            .bind(trigger_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("Failed to check event log");

    assert!(log_count.0 > 0, "Event should be logged");

    // Check log details
    let log: (i32, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status_code, source_ip, user_agent FROM webhook_event_log
         WHERE trigger_id = $1 ORDER BY created DESC LIMIT 1",
    )
    .bind(trigger_id)
    .fetch_one(&ctx.pool)
    .await
    .expect("Failed to fetch log details");

    assert_eq!(log.0, 200);
    assert_eq!(log.1.as_deref(), Some("192.168.1.1"));
    assert_eq!(log.2.as_deref(), Some("TestAgent/1.0"));
}

#[tokio::test]
async fn test_webhook_event_logging_failure() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "event_log_fail_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "event_log_fail_test",
        "event_log_fail_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Configure HMAC to force failure
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({"hmac": {"enabled": true, "algorithm": "sha256", "secret": "secret"}}),
    )
    .await
    .expect("Failed to configure HMAC");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Send without signature (should fail)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Verify failure was logged
    let log: (i32, Option<String>, Option<bool>) = sqlx::query_as(
        "SELECT status_code, error_message, hmac_verified FROM webhook_event_log
         WHERE trigger_id = $1 ORDER BY created DESC LIMIT 1",
    )
    .bind(trigger_id)
    .fetch_one(&ctx.pool)
    .await
    .expect("Failed to fetch log details");

    assert_eq!(log.0, 401);
    assert!(log.1.is_some());
    assert_eq!(log.2, Some(false));
}

// ============================================================================
// COMBINED SECURITY FEATURES TESTS
// ============================================================================

#[tokio::test]
async fn test_webhook_all_security_features_pass() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "all_features_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "all_features_test",
        "all_features_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    let hmac_secret = "all-features-secret";

    // Enable all security features
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({
            "hmac": {"enabled": true, "algorithm": "sha256", "secret": hmac_secret},
            "rate_limit": {"enabled": true, "requests": 10, "window_seconds": 60},
            "ip_whitelist": {"enabled": true, "ips": ["192.168.1.0/24"]},
            "payload_size_limit_kb": 10
        }),
    )
    .await
    .expect("Failed to configure all features");

    let webhook_payload = json!({
        "payload": {"message": "test with all features"}
    });
    let payload_bytes = serde_json::to_vec(&webhook_payload).unwrap();
    let signature = generate_hmac_signature(&payload_bytes, hmac_secret, "sha256");

    // Send webhook that passes all checks
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .header("x-webhook-signature", signature)
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.50:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .header("user-agent", "TestClient/1.0")
                .body(Body::from(payload_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify event log shows all checks passed
    let log: (Option<bool>, bool, Option<bool>) = sqlx::query_as(
        "SELECT hmac_verified, rate_limited, ip_allowed FROM webhook_event_log
         WHERE trigger_id = $1 ORDER BY created DESC LIMIT 1",
    )
    .bind(trigger_id)
    .fetch_one(&ctx.pool)
    .await
    .expect("Failed to fetch log details");

    assert_eq!(log.0, Some(true)); // HMAC verified
    assert!(!log.1); // Not rate limited
    assert_eq!(log.2, Some(true)); // IP allowed
}

#[tokio::test]
async fn test_webhook_multiple_security_failures() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "multi_fail_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "multi_fail_test",
        "multi_fail_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Enable multiple security features
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({
            "hmac": {"enabled": true, "algorithm": "sha256", "secret": "secret"},
            "ip_whitelist": {"enabled": true, "ips": ["10.0.0.0/8"]}
        }),
    )
    .await
    .expect("Failed to configure features");

    let webhook_payload = json!({
        "payload": {"message": "test"}
    });

    // Send webhook that fails multiple checks (wrong IP, missing signature)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "8.8.8.8:12345".parse::<std::net::SocketAddr>().unwrap(),
                )) // Wrong IP
                // Missing signature header
                .body(Body::from(serde_json::to_string(&webhook_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should fail on IP check first
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ============================================================================
// EDGE CASES AND ERROR SCENARIOS
// ============================================================================

#[tokio::test]
async fn test_webhook_malformed_json() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "malformed_json_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "malformed_json_test",
        "malformed_json_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Send malformed JSON
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from("{invalid json here"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_webhook_checks_admission_before_parsing_json() {
    let ctx = setup_test_context().await;
    let pack_id = create_test_pack(&ctx.pool, "webhook_admission").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "webhook_admission",
        "webhook_admission.trigger",
    )
    .await;
    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .unwrap();
    let secret = uuid::Uuid::new_v4().to_string();
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        trigger_id,
        json!({
            "hmac": {"enabled": true, "secret": secret, "algorithm": "sha256"},
            "rate_limit": {"enabled": true, "requests": 2, "window_seconds": 60}
        }),
    )
    .await
    .unwrap();

    let malformed = "{";
    let signature = generate_hmac_signature(malformed.as_bytes(), &secret, "sha256");
    let webhook_key = webhook_info.webhook_key.as_str();
    for (key, signature, expected) in [
        ("unknown", None, StatusCode::NOT_FOUND),
        (webhook_key, None, StatusCode::UNAUTHORIZED),
        (
            webhook_key,
            Some(signature.as_str()),
            StatusCode::BAD_REQUEST,
        ),
        (
            webhook_key,
            Some(signature.as_str()),
            StatusCode::TOO_MANY_REQUESTS,
        ),
    ] {
        let mut request = Request::builder()
            .extension(axum::extract::ConnectInfo(
                "192.0.2.100:12345".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .method("POST")
            .uri(format!("/api/v1/webhooks/{key}"))
            .header("content-type", "application/json");
        if let Some(signature) = signature {
            request = request.header("x-webhook-signature", signature);
        }
        let response = ctx
            .app
            .clone()
            .oneshot(request.body(Body::from(malformed)).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    ctx.cleanup().await.unwrap();
}

#[tokio::test]
async fn test_webhook_empty_payload() {
    let ctx = setup_test_context().await;
    let app = ctx.app.clone();

    let pack_id = create_test_pack(&ctx.pool, "empty_payload_test").await;
    let trigger_id = create_test_trigger(
        &ctx.pool,
        pack_id,
        "empty_payload_test",
        "empty_payload_test.trigger",
    )
    .await;

    let webhook_info = TriggerRepository::enable_webhook(&ctx.pool, trigger_id)
        .await
        .expect("Failed to enable webhook");

    // Send empty body
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .extension(axum::extract::ConnectInfo(
                    "192.168.1.100:12345"
                        .parse::<std::net::SocketAddr>()
                        .unwrap(),
                ))
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", webhook_info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn malformed_security_and_spoofed_sources_create_no_events() {
    let ctx = setup_test_context().await;
    let pack = create_test_pack(&ctx.pool, "failclosed").await;
    let id = create_test_trigger(&ctx.pool, pack, "failclosed", "failclosed.trigger").await;
    let info = TriggerRepository::enable_webhook(&ctx.pool, id)
        .await
        .unwrap();
    for config in [
        json!({"hmac": {"enabled": true}}),
        json!({"hmac": {"enabled": true, "secret": "", "algorithm": "sha256"}}),
        json!({"hmac": {"enabled": "true"}}),
        json!({"ip_whitelist": {"enabled": true}}),
        json!({"ip_whitelist": {"enabled": true, "ips": ["broken"]}}),
        json!({"ip_whitelist": {"enabled": true, "ips": ["192.168.0.0/16"]}}),
        json!({"rate_limit": {"enabled": true, "requests": 0, "window_seconds": 60}}),
    ] {
        TriggerRepository::update_webhook_config(&ctx.pool, id, config)
            .await
            .unwrap();
        for forwarded in ["192.168.1.100", "192.168.1.100, 10.1.1.1", "broken"] {
            let response = ctx
                .app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/webhooks/{}", info.webhook_key))
                        .extension(axum::extract::ConnectInfo(
                            "203.0.113.1:1234".parse::<std::net::SocketAddr>().unwrap(),
                        ))
                        .header("x-forwarded-for", forwarded)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"payload": {"message": "probe"}}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    TriggerRepository::update_webhook_config(&ctx.pool, id, json!({}))
        .await
        .unwrap();
    let response = ctx
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/webhooks/{}", info.webhook_key))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload": {}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let events =
        attune_common::repositories::event::EventRepository::find_by_trigger(&ctx.pool, id).await;
    assert!(events.unwrap().is_empty());
    ctx.cleanup().await.unwrap();
}

#[tokio::test]
async fn trusted_proxy_boundary_and_canonical_rate_limit() {
    let ctx = setup_test_context()
        .await
        .with_webhook_trusted_proxies(vec!["10.0.0.0/8".into()])
        .await
        .unwrap();
    let pack = create_test_pack(&ctx.pool, "proxy").await;
    let id = create_test_trigger(&ctx.pool, pack, "proxy", "proxy.trigger").await;
    let info = TriggerRepository::enable_webhook(&ctx.pool, id)
        .await
        .unwrap();
    TriggerRepository::update_webhook_config(
        &ctx.pool,
        id,
        json!({
            "ip_whitelist": {"enabled": true, "ips": ["203.0.113.8"]},
            "rate_limit": {"enabled": true, "requests": 1, "window_seconds": 60},
            "hmac": {"enabled": true, "secret": "test-owned-secret", "algorithm": "sha256"}
        }),
    )
    .await
    .unwrap();
    let body = r#"{"payload": {"message": "ok"}}"#;
    let signature = generate_hmac_signature(body.as_bytes(), "test-owned-secret", "sha256");
    for (forwarded, expected) in [
        ("bad, 203.0.113.8", StatusCode::FORBIDDEN),
        ("203.0.113.8, 198.51.100.2", StatusCode::FORBIDDEN),
        ("198.51.100.1, 203.0.113.8, 10.0.0.2", StatusCode::OK),
        ("198.51.100.9, 203.0.113.8", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let response = ctx
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/webhooks/{}", info.webhook_key))
                    .extension(axum::extract::ConnectInfo(
                        "10.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .header("x-forwarded-for", forwarded)
                    .header("x-webhook-signature", &signature)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{forwarded}");
    }
    let events =
        attune_common::repositories::event::EventRepository::find_by_trigger(&ctx.pool, id)
            .await
            .unwrap();
    let logged: Vec<String> =
        sqlx::query_scalar("SELECT webhook_key FROM webhook_event_log WHERE trigger_id = $1")
            .bind(id)
            .fetch_all(&ctx.pool)
            .await
            .unwrap();
    assert!(!logged.is_empty());
    assert!(logged
        .iter()
        .all(|key| key.len() == 64 && key != &info.webhook_key));
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].config.as_ref().unwrap()["source_ip"],
        "203.0.113.8"
    );
    ctx.cleanup().await.unwrap();
}

#[tokio::test]
async fn dual_stack_whitelists_allow_both_families_in_any_order_and_reject_invalid_networks() {
    use std::net::{IpAddr, SocketAddr};

    let ctx = setup_test_context().await;
    let pack = create_test_pack(&ctx.pool, "dual_stack").await;
    let id = create_test_trigger(&ctx.pool, pack, "dual_stack", "dual_stack.trigger").await;
    let info = TriggerRepository::enable_webhook(&ctx.pool, id)
        .await
        .unwrap();
    let body = r#"{"payload": {"message": "dual-stack"}}"#;
    let secret = "test-owned-dual-stack-secret";
    let signature = generate_hmac_signature(body.as_bytes(), secret, "sha256");
    let mut accepted = 0;

    for networks in [
        json!(["192.0.2.0/24", "2001:db8::/32"]),
        json!(["2001:db8::/32", "192.0.2.0/24"]),
    ] {
        TriggerRepository::update_webhook_config(
            &ctx.pool,
            id,
            json!({
                "ip_whitelist": {"enabled": true, "ips": networks},
                "hmac": {"enabled": true, "secret": secret, "algorithm": "sha256"}
            }),
        )
        .await
        .unwrap();
        for (peer, expected) in [
            ("192.0.2.7", StatusCode::OK),
            ("2001:db8::7", StatusCode::OK),
            ("198.51.100.7", StatusCode::FORBIDDEN),
            ("2001:db9::7", StatusCode::FORBIDDEN),
        ] {
            let peer: IpAddr = peer.parse().unwrap();
            let response = ctx
                .app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/webhooks/{}", info.webhook_key))
                        .extension(axum::extract::ConnectInfo(SocketAddr::new(peer, 1234)))
                        // An untrusted sender cannot replace its real peer with either
                        // whitelisted address, even while HMAC is independently valid.
                        .header("x-forwarded-for", "192.0.2.7, 2001:db8::7")
                        .header("x-webhook-signature", &signature)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "peer {peer}");
            if expected == StatusCode::OK {
                accepted += 1;
            }
            let events =
                attune_common::repositories::event::EventRepository::find_by_trigger(&ctx.pool, id)
                    .await
                    .unwrap();
            assert_eq!(
                events.len(),
                accepted,
                "denied peers must not create events"
            );
            if expected == StatusCode::OK {
                assert!(events
                    .iter()
                    .any(|event| event.config.as_ref().unwrap()["source_ip"] == peer.to_string()));
            }
        }
    }

    // Invalid networks still reject the whole configuration, even after an
    // otherwise matching entry and with a valid signature.
    for (networks, peer) in [
        (json!(["192.0.2.0/24", "2001:db8::/129"]), "192.0.2.7"),
        (json!(["2001:db8::/32", "192.0.2.0/33"]), "2001:db8::7"),
        (json!(["192.0.2.0/24", "not-a-network"]), "192.0.2.7"),
    ] {
        TriggerRepository::update_webhook_config(
            &ctx.pool,
            id,
            json!({
                "ip_whitelist": {"enabled": true, "ips": networks},
                "hmac": {"enabled": true, "secret": secret, "algorithm": "sha256"}
            }),
        )
        .await
        .unwrap();
        let response = ctx
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/webhooks/{}", info.webhook_key))
                    .extension(axum::extract::ConnectInfo(SocketAddr::new(
                        peer.parse().unwrap(),
                        1234,
                    )))
                    .header("x-webhook-signature", &signature)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let events =
            attune_common::repositories::event::EventRepository::find_by_trigger(&ctx.pool, id)
                .await
                .unwrap();
        assert_eq!(events.len(), accepted);
    }
    assert_eq!(accepted, 4);
    ctx.cleanup().await.unwrap();
}
