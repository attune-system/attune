//! Password hashing and verification using Argon2

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use std::sync::Arc;
use thiserror::Error;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task,
};

/// Shared admission for the API's memory- and CPU-intensive password work.
#[derive(Clone)]
pub(crate) struct PasswordWork(Arc<Semaphore>);

impl Default for PasswordWork {
    fn default() -> Self {
        // Argon2id uses 19 MiB per job with the default parameters. Keep the
        // budget small even on large hosts and leave CPU capacity where possible.
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        Self(Arc::new(Semaphore::new(cpus.saturating_sub(1).clamp(1, 2))))
    }
}

impl PasswordWork {
    pub(crate) fn try_acquire(&self) -> Result<PasswordWorkPermit, PasswordError> {
        self.0
            .clone()
            .try_acquire_owned()
            .map(PasswordWorkPermit)
            .map_err(|_| PasswordError::Busy)
    }

    pub(crate) async fn hash(&self, password: String) -> Result<String, PasswordError> {
        self.try_acquire()?
            .run(move || hash_password(&password))
            .await
    }
}

pub(crate) struct PasswordWorkPermit(OwnedSemaphorePermit);

impl PasswordWorkPermit {
    pub(crate) async fn run<T: Send + 'static>(
        self,
        work: impl FnOnce() -> Result<T, PasswordError> + Send + 'static,
    ) -> Result<T, PasswordError> {
        task::spawn_blocking(move || {
            // A disconnected request drops its join handle. The queued or
            // running job must retain admission until the work actually ends.
            let _permit = self.0;
            work()
        })
        .await
        .map_err(PasswordError::Worker)?
    }
}

#[derive(Debug, Error)]
pub enum PasswordError {
    #[error("Password processing is busy")]
    Busy,
    #[error("Password worker failed")]
    Worker(#[source] task::JoinError),
    #[error("Failed to hash password: {0}")]
    HashError(String),
    #[error("Failed to verify password: {0}")]
    VerifyError(String),
    #[error("Invalid password hash format")]
    InvalidHash,
}

/// Hash a password using Argon2id
///
/// This is synchronous. API handlers submit it through shared password-work admission.
///
/// # Arguments
/// * `password` - The plaintext password to hash
///
/// # Returns
/// * `Result<String, PasswordError>` - The hashed password string (PHC format)
///
/// # Example
/// ```
/// use attune_api::auth::password::hash_password;
///
/// let hash = hash_password("my_secure_password").expect("Failed to hash password");
/// assert!(!hash.is_empty());
/// ```
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();

    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| PasswordError::HashError(e.to_string()))
}

/// Verify a password against a hash using Argon2id
///
/// This is synchronous. API handlers submit it through shared password-work admission.
///
/// # Arguments
/// * `password` - The plaintext password to verify
/// * `hash` - The password hash string (PHC format)
///
/// # Returns
/// * `Result<bool, PasswordError>` - True if password matches, false otherwise
///
/// # Example
/// ```
/// use attune_api::auth::password::{hash_password, verify_password};
///
/// let hash = hash_password("my_secure_password").expect("Failed to hash");
/// let is_valid = verify_password("my_secure_password", &hash).expect("Failed to verify");
/// assert!(is_valid);
/// ```
pub fn verify_password(password: &str, hash: &str) -> Result<bool, PasswordError> {
    let parsed_hash = PasswordHash::new(hash).map_err(|_| PasswordError::InvalidHash)?;

    let argon2 = Argon2::default();

    match argon2.verify_password(password.as_bytes(), &parsed_hash) {
        Ok(_) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(e) => Err(PasswordError::VerifyError(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{sync::oneshot, time::timeout};

    #[tokio::test]
    async fn cancelled_request_keeps_admission_until_worker_finishes() {
        let admission = PasswordWork(Arc::new(Semaphore::new(1)));
        let permit = admission.try_acquire().unwrap();
        let (started, worker_started) = oneshot::channel();
        let (release, worker_release) = std::sync::mpsc::channel();
        let request_thread = std::thread::current().id();
        let request = tokio::spawn(permit.run(move || {
            assert_ne!(std::thread::current().id(), request_thread);
            started.send(()).unwrap();
            worker_release
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            Ok(())
        }));

        timeout(Duration::from_secs(5), worker_started)
            .await
            .expect("worker did not start")
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(matches!(admission.try_acquire(), Err(PasswordError::Busy)));

        release.send(()).unwrap();
        let _permit = timeout(Duration::from_secs(5), admission.0.acquire())
            .await
            .expect("worker did not return admission")
            .unwrap();
    }

    #[test]
    fn unrelated_requests_remain_responsive_during_password_login_saturation() {
        // Keep the blocking worker occupied so admitted login work cannot
        // finish before the concurrent requests have exercised the router.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                use attune_common::{
                    audit::{writer::spawn_writer, AuditEventFilters, AuditRepository},
                    config::{BlobStorageConfig, Config},
                    repositories::platform_catalog::PlatformCatalogRepository,
                    test_database::TestDatabase,
                };
                use axum::{
                    body::Body,
                    http::{header, Request, StatusCode},
                };
                use serde_json::json;
                use tower::ServiceExt;

                attune_common::auth::install_crypto_provider();
                let mut config = Config::load_from_file(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../config.test.yaml"
                ))
                .unwrap();
                // Open the pool before pausing Tokio's blocking worker. New
                // PostgreSQL connections can need that worker for DNS.
                config.database.min_connections = config.database.max_connections;
                let directory = tempfile::tempdir().unwrap();
                config.artifacts_dir = directory.path().join("artifacts").display().to_string();
                config.storage = BlobStorageConfig::Filesystem {
                    root: directory.path().join("blobs"),
                };
                let database = TestDatabase::create(&config.database)
                    .await
                    .unwrap()
                    .with_cleanup_on_drop();
                PlatformCatalogRepository::reconcile(database.pool())
                    .await
                    .unwrap();
                let writer = spawn_writer(database.pool().clone());
                let state = Arc::new(crate::state::AppState::new_with_audit(
                    database.pool().clone(),
                    config,
                    writer.emitter.clone(),
                ));
                let app = crate::server::Server::new(state.clone()).router();
                let post = |path, login, password| {
                    app.clone().oneshot(
                        Request::post(path)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(
                                json!({ "login": login, "password": password }).to_string(),
                            ))
                            .unwrap(),
                    )
                };
                assert_eq!(
                    post("/auth/register", "password-test-user", "TestPassword123!")
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::OK
                );

                let (started, blocker_started) = oneshot::channel();
                let (release, blocker_release) = oneshot::channel();
                let blocker = task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = blocker_release.blocking_recv();
                });
                blocker_started.await.unwrap();

                let capacity = state.password_work.0.available_permits();
                let mut logins = task::JoinSet::new();
                for _ in 0..capacity {
                    logins.spawn(post("/auth/login", "password-test-user", "wrong-password"));
                }
                let rejected = timeout(Duration::from_secs(5), async {
                    while state.password_work.0.available_permits() != 0 {
                        task::yield_now().await;
                    }
                    let health = app
                        .clone()
                        .oneshot(
                            Request::get("/health/detailed")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let known = post("/auth/login", "password-test-user", "wrong-password")
                        .await
                        .unwrap();
                    let unknown = post("/auth/login", "missing-user", "wrong-password")
                        .await
                        .unwrap();
                    let registration = post("/auth/register", "another-user", "TestPassword123!")
                        .await
                        .unwrap();
                    (health, known, unknown, registration)
                })
                .await;

                release.send(()).unwrap();
                blocker.await.unwrap();
                let mut login_statuses = Vec::new();
                while let Some(login) = logins.join_next().await {
                    login_statuses.push(login.unwrap().unwrap().status());
                }
                let recovered = post("/auth/login", "password-test-user", "TestPassword123!")
                    .await
                    .unwrap();
                let flushed = writer.emitter.flush().await;
                let audit = AuditRepository::search(
                    database.pool(),
                    &AuditEventFilters {
                        event_type: Some("auth.login.failure".into()),
                        ..Default::default()
                    },
                )
                .await;
                drop(app);
                writer.shutdown().await;
                state
                    .reclamation_cancellation
                    .shutdown(tokio::time::Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap();
                drop(state);
                database.cleanup().await.unwrap();

                let (health, known, unknown, registration) =
                    rejected.expect("unrelated requests must complete with password work pending");
                assert_eq!(health.status(), StatusCode::OK);
                for response in [known, unknown, registration] {
                    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
                }
                assert_eq!(login_statuses, vec![StatusCode::UNAUTHORIZED; capacity]);
                assert_eq!(recovered.status(), StatusCode::OK);
                assert!(flushed);
                let audit = audit.unwrap();
                let reasons: Vec<_> = audit
                    .iter()
                    .map(|event| event.details.as_ref().unwrap()["reason"].as_str().unwrap())
                    .collect();
                assert_eq!(reasons.len(), capacity + 2);
                assert_eq!(
                    reasons
                        .iter()
                        .filter(|&&reason| reason == "password_work_saturated")
                        .count(),
                    2
                );
                assert_eq!(
                    reasons
                        .iter()
                        .filter(|&&reason| reason == "invalid_password")
                        .count(),
                    capacity
                );
            });
    }

    #[test]
    fn test_hash_and_verify_password() {
        let password = "my_secure_password_123";
        let hash = hash_password(password).expect("Failed to hash password");

        // Verify correct password
        assert!(verify_password(password, &hash).expect("Failed to verify"));

        // Verify incorrect password
        assert!(!verify_password("wrong_password", &hash).expect("Failed to verify"));
    }

    #[test]
    fn test_hash_produces_different_salts() {
        let password = "same_password";
        let hash1 = hash_password(password).expect("Failed to hash");
        let hash2 = hash_password(password).expect("Failed to hash");

        // Hashes should be different due to different salts
        assert_ne!(hash1, hash2);

        // But both should verify correctly
        assert!(verify_password(password, &hash1).expect("Failed to verify"));
        assert!(verify_password(password, &hash2).expect("Failed to verify"));
    }

    #[test]
    fn test_invalid_hash_format() {
        let result = verify_password("password", "not_a_valid_hash");
        assert!(matches!(result, Err(PasswordError::InvalidHash)));
    }
}
