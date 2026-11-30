//! A notifier authorization session is disposable until cleanup is acknowledged.
use sqlx::{pool::PoolConnection, PgConnection, PgPool, Postgres};
use std::time::Duration;

pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Own the socket before BEGIN. Cancelled queries must not leave pool cleanup
/// waiting for the server to finish an abandoned statement.
pub(crate) struct AuthorizationConnection(Option<PoolConnection<Postgres>>);

impl AuthorizationConnection {
    pub(crate) async fn acquire(pool: &PgPool) -> sqlx::Result<Self> {
        Ok(Self(Some(pool.acquire().await?)))
    }

    pub(crate) fn connection(&mut self) -> &mut PgConnection {
        self.0
            .as_mut()
            .expect("authorization session already released")
    }

    /// Return only after this caller has acknowledged COMMIT or ROLLBACK.
    pub(crate) fn release_clean(mut self) {
        drop(self.0.take());
    }

    /// Recorded validation also waits for the pool's cleanup to finish.
    pub(crate) async fn release_confirmed(mut self) -> bool {
        let mut connection = self
            .0
            .take()
            .expect("authorization session already released");
        // This takes custody synchronously and closes the raw socket if dropped.
        let returning = connection.return_to_pool();
        tokio::time::timeout(CLEANUP_TIMEOUT, returning)
            .await
            .is_ok()
    }
}

impl Drop for AuthorizationConnection {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            drop(connection.detach());
        }
    }
}
