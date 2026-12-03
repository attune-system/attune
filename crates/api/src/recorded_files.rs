//! Transaction-scoped file publication checks. External uploads are not effects
//! until a second, freshly authorized transaction publishes their metadata.
use attune_common::repositories::{
    runtime_authority::ValidatedRuntimeAuthority,
    worker_delivery::{DeliveryContext, DeliveryEffectFence, DeliveryPermit},
};
use attune_common::{
    rbac::Action,
    repositories::{artifact::ArtifactRepository, runtime_target::RuntimeTarget},
};
use sqlx::PgConnection;
use std::time::Instant;

pub(crate) struct FileMutationProof {
    pub log_delivery: Option<attune_common::repositories::log_delivery::LogDeliveryFence>,
    pub workflow_log: Option<attune_common::repositories::workflow_log_outbox::WorkflowLogEffect>,
    pub credential_deadline: i64,
    pub sensor_deadline: Option<Instant>,
    pub process: Option<ValidatedRuntimeAuthority>,
    pub process_delivery: Option<DeliveryEffectFence>,
    pub worker: Option<(DeliveryContext, DeliveryPermit, DeliveryEffectFence)>,
    pub file_origin_budget: Option<crate::recorded_disclosure::OriginBudget>,
}
impl FileMutationProof {
    pub(crate) fn require_log_append(
        &self,
        sequence: i64,
        size: i64,
        digest: &str,
    ) -> attune_common::Result<()> {
        if let Some(fence) = &self.log_delivery {
            fence.append(sequence, size, digest)?;
        }
        if let Some(fence) = &self.workflow_log {
            fence.require_append(sequence, size, digest)?;
        }
        Ok(())
    }

    pub(crate) async fn commit(
        &self,
        transaction: sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> ApiResult<()> {
        self.ensure_fresh()?;
        transaction.commit().await?;
        Ok(())
    }
    pub(crate) fn ensure_fresh(&self) -> ApiResult<()> {
        if let Some(fence) = &self.log_delivery {
            fence.ensure_fresh()?;
        }
        if let Some(effect) = &self.workflow_log {
            effect.fence.ensure_fresh()?;
        }
        if let Some(authority) = &self.process {
            authority.ensure_fresh()?;
        }
        if let Some(effect) = &self.process_delivery {
            effect.ensure_fresh()?;
        }
        if let Some((_, _, effect)) = &self.worker {
            effect.ensure_fresh()?;
        }
        if let Some(budget) = &self.file_origin_budget {
            budget.ensure_receipts_fresh()?;
        }
        if self
            .sensor_deadline
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            return Err(ApiError::Forbidden(
                "Sensor workload expired before file delivery".into(),
            ));
        }
        require_credential_fresh(self.credential_deadline)
    }
    pub async fn ensure_fresh_on(&self, conn: &mut PgConnection) -> ApiResult<()> {
        if let Some(fence) = &self.log_delivery {
            fence.ensure_fresh_on(conn).await?;
        }
        if let Some(effect) = &self.workflow_log {
            effect.fence.ensure_fresh_on(conn).await?;
        }
        if let Some(authority) = &self.process {
            authority.ensure_fresh_on(conn).await?;
        }
        if let Some(effect) = &self.process_delivery {
            effect.ensure_fresh_on(conn).await?;
        }
        if let Some((_, _, effect)) = &self.worker {
            effect.ensure_fresh_on(conn).await?;
        }
        if let Some(budget) = &self.file_origin_budget {
            budget.ensure_receipts_fresh_on(conn).await?;
        }
        self.ensure_fresh()
    }
}

pub(crate) struct FileSourceProof {
    credential_deadline: i64,
    authority: ValidatedRuntimeAuthority,
    origins: crate::file_origins::PreparedFileOrigins,
}
impl std::ops::Deref for FileSourceProof {
    type Target = ValidatedRuntimeAuthority;
    fn deref(&self) -> &Self::Target {
        &self.authority
    }
}
impl FileSourceProof {
    pub(crate) fn ensure_fresh(&self) -> ApiResult<()> {
        self.authority.ensure_fresh()?;
        self.origins.ensure_fresh()?;
        require_credential_fresh(self.credential_deadline)
    }
    pub(crate) async fn ensure_fresh_on(&self, conn: &mut PgConnection) -> ApiResult<()> {
        self.authority.ensure_fresh_on(conn).await?;
        self.origins.ensure_fresh_on(conn).await?;
        self.ensure_fresh()
    }
}
pub(crate) async fn prepare_file_source(
    conn: &mut PgConnection,
    user: &AuthenticatedUser,
    key: Option<&str>,
) -> ApiResult<Option<FileSourceProof>> {
    if !crate::recorded_consumers::is_recorded(user)? {
        return Ok(None);
    }
    let authority = user
        .validate_recorded_runtime_authority(conn)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Recorded file source unavailable".into()))?;
    let origins = crate::file_origins::prepare_reservation(conn, &authority, key).await?;
    Ok(Some(FileSourceProof {
        credential_deadline: user.claims.exp,
        authority,
        origins,
    }))
}

fn require_credential_fresh(deadline: i64) -> ApiResult<()> {
    if deadline <= chrono::Utc::now().timestamp() {
        return Err(ApiError::Forbidden(
            "File credential expired before effect or delivery".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod freshness_tests {
    #[test]
    fn final_file_handoff_does_not_add_credential_expiry_grace() {
        assert!(super::require_credential_fresh(0).is_err());
        assert!(super::require_credential_fresh(chrono::Utc::now().timestamp() - 1).is_err());
        assert!(super::require_credential_fresh(i64::MAX).is_ok());
    }

    #[tokio::test]
    async fn expired_sensor_delivery_rolls_back_before_commit() {
        use attune_common::{config::Config, test_database::TestDatabase};
        use sqlx::Connection;

        let config_path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.test.yaml");
        let config = Config::load_from_file(config_path).expect("test config");
        let database = TestDatabase::create(&config.database)
            .await
            .expect("test database")
            .with_cleanup_on_drop();
        use futures::FutureExt;
        let probe = std::panic::AssertUnwindSafe(async {
            let mut conn = database.pool().acquire().await.unwrap();
            let mut transaction = conn.begin().await.unwrap();
            sqlx::query("CREATE TEMP TABLE sensor_delivery_commit_probe (id BIGINT)")
                .execute(&mut *transaction)
                .await
                .unwrap();
            let proof = super::FileMutationProof {
                log_delivery: None,
                workflow_log: None,
                credential_deadline: i64::MAX,
                sensor_deadline: Some(std::time::Instant::now()),
                process: None,
                process_delivery: None,
                worker: None,
                file_origin_budget: None,
            };
            assert!(matches!(
                proof.commit(transaction).await,
                Err(crate::middleware::ApiError::Forbidden(_))
            ));
            let committed: bool = sqlx::query_scalar(
                "SELECT to_regclass('pg_temp.sensor_delivery_commit_probe') IS NOT NULL",
            )
            .fetch_one(&mut *conn)
            .await
            .unwrap();
            assert!(!committed);
            drop(conn);
        })
        .catch_unwind()
        .await;
        let cleanup = database.cleanup().await;
        if let Err(error) = &cleanup {
            eprintln!("Sensor delivery rollback fixture cleanup failed: {error}");
        }
        if let Err(panic) = probe {
            std::panic::resume_unwind(panic);
        }
        cleanup.unwrap();
    }
}
pub(crate) async fn authorize_body_mutation(
    conn: &mut PgConnection,
    user: &AuthenticatedUser,
    artifact: i64,
    key: Option<&str>,
) -> ApiResult<Option<FileSourceProof>> {
    let source = prepare_file_source(conn, user, key).await?;
    if let Some(source) = &source {
        authorize_target(conn, source, artifact, Action::Update).await?;
    }
    Ok(source)
}

use crate::{
    auth::middleware::AuthenticatedUser,
    middleware::{ApiError, ApiResult},
};

/// Trusted marker on append/seal/complete endpoints only, never reads/deletes.
#[derive(Clone, Copy)]
pub(crate) struct WorkerDeliveryConsumer;

/// Internal artifact body upload and completion.
#[derive(Clone, Copy)]
pub(crate) struct SensorFileDeliveryConsumer;

/// Exact object-log append and seal only; excludes generic file APIs.
#[derive(Clone, Copy)]
pub(crate) struct LogDeliveryConsumer;

/// These handlers verify an existing runtime log's exact sensor generation.
#[derive(Clone, Copy)]
pub(crate) struct SensorBoundLogMutation;

/// Arbitrary version metadata is a second unstructured payload channel. Until
/// it has a distinct encrypted/provenance-bound projection, admitted file APIs
/// accept body bytes only, not caller-supplied JSON or creator labels to echo.
pub(crate) fn validate_file_descriptors(
    user: &AuthenticatedUser,
    meta: &Option<serde_json::Value>,
    created_by: &Option<String>,
) -> ApiResult<()> {
    if crate::recorded_consumers::is_recorded(user)? && (meta.is_some() || created_by.is_some()) {
        return Err(ApiError::BadRequest("Recorded file payloads must use the encrypted body; arbitrary version meta/created_by are not a protected file channel".into()));
    }
    Ok(())
}

pub(crate) fn execution_attribution(
    user: &AuthenticatedUser,
    requested: Option<i64>,
) -> ApiResult<Option<i64>> {
    use attune_common::auth::jwt::TokenType;
    match user.claims.token_type {
        TokenType::Execution => {
            let own = user
                .execution_id()
                .ok_or_else(|| ApiError::Forbidden("Execution attribution unavailable".into()))?;
            if requested.is_some_and(|id| id != own) {
                return Err(ApiError::Forbidden(
                    "Artifact versions must use the credential's execution".into(),
                ));
            }
            Ok(Some(own))
        }
        TokenType::Sensor if requested.is_none() => Ok(None),
        TokenType::Access => Ok(requested),
        _ => Err(ApiError::Forbidden(
            "Artifact version attribution is outside the credential scope".into(),
        )),
    }
}

/// Source fence first, then artifact-version advisory lock and structural owner.
/// Keep this connection's transaction through the reserve/publication commit.
pub(crate) async fn authorize_mutation(
    conn: &mut PgConnection,
    user: &AuthenticatedUser,
    artifact: i64,
) -> ApiResult<Option<ValidatedRuntimeAuthority>> {
    authorize_operation(conn, user, artifact, Action::Update).await
}

/// File metadata is not a new body. Keep the target mutation proof without
/// loading source origins or requiring that their read context is still open.
pub(crate) async fn metadata_mutation(
    pool: &sqlx::PgPool,
    user: &AuthenticatedUser,
    artifact: i64,
) -> ApiResult<Option<crate::recorded_effect::EffectTransaction<'static>>> {
    if !crate::recorded_consumers::is_recorded(user)? {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let authority = authorize_mutation(&mut tx, user, artifact)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Recorded file authority unavailable".into()))?;
    let selected = ArtifactRepository::find_by_id_for_update(&mut tx, artifact)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Artifact unavailable".into()))?;
    if attune_common::repositories::artifact::is_file_backed_type(selected.r#type) {
        Ok(Some(
            crate::recorded_effect::EffectTransaction::from_authority(tx, Some(authority)),
        ))
    } else {
        tx.rollback().await?;
        crate::recorded_consumers::artifact_mutation(pool, user, artifact, Action::Update).await
    }
}

async fn authorize_operation(
    conn: &mut PgConnection,
    user: &AuthenticatedUser,
    artifact: i64,
    action: Action,
) -> ApiResult<Option<ValidatedRuntimeAuthority>> {
    if !crate::recorded_consumers::is_recorded(user)? {
        return Ok(None);
    }
    let authority = user
        .recorded_runtime_authority(conn)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Recorded authority unavailable".into()))?;
    authorize_target(conn, &authority, artifact, action).await?;
    Ok(Some(authority))
}

pub(crate) async fn authorize_target(
    conn: &mut PgConnection,
    authority: &ValidatedRuntimeAuthority,
    artifact: i64,
    action: Action,
) -> ApiResult<()> {
    ArtifactRepository::find_by_id_for_update(conn, artifact)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Artifact unavailable".into()))?;
    let target = attune_common::repositories::runtime_target::RuntimeTargetRepository::resolve(
        conn,
        RuntimeTarget::Artifact(artifact),
        authority.credential_binding().sponsor_identity_id,
    )
    .await?
    .ok_or_else(|| ApiError::Forbidden("Artifact owner unavailable".into()))?;
    if !authority.allows_new_effect(&target, action) {
        return Err(ApiError::Forbidden(
            "Recorded authority does not permit file publication".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn authorize_publication(
    conn: &mut PgConnection,
    authority: Option<&ValidatedRuntimeAuthority>,
    version: i64,
    artifact: i64,
) -> ApiResult<()> {
    let Some(authority) = authority else {
        return Ok(());
    };
    use attune_common::repositories::worker_delivery::WorkerDeliveryRepository;
    let permit = WorkerDeliveryRepository::for_version(conn, version)
        .await?
        .ok_or_else(|| ApiError::Forbidden("File publication binding unavailable".into()))?;
    let context =
        WorkerDeliveryRepository::for_execution(conn, authority.credential_binding().execution_id)
            .await?
            .ok_or_else(|| ApiError::Forbidden("File delivery context unavailable".into()))?;
    if permit.context != context.id
        || context.admission != authority.credential_binding().admission_id
        || context.attempt != authority.credential_binding().attempt
    {
        return Err(ApiError::Forbidden(
            "File publication binding mismatch".into(),
        ));
    }
    let action = match permit.publication_action.as_str() {
        "create" => Action::Create,
        "update" => Action::Update,
        _ => {
            return Err(ApiError::Forbidden(
                "Unknown file publication operation".into(),
            ))
        }
    };
    authorize_target(conn, authority, artifact, action).await?;
    WorkerDeliveryRepository::require_owner_binding(conn, permit.id, version).await?;
    Ok(())
}

/// A running action may allocate a file only under its prelaunch context. The
/// worker later receives this exact version's permit, not an execution-wide one.
pub(crate) async fn bind_completion(
    conn: &mut PgConnection,
    user: &AuthenticatedUser,
    version: i64,
    max_bytes: u64,
    action: Action,
    authority: Option<&FileSourceProof>,
) -> ApiResult<()> {
    let Some(binding) = user
        .claims
        .admitted_execution_credential()
        .map_err(|_| ApiError::Forbidden("Invalid recorded credential".into()))?
    else {
        return Ok(());
    };
    use attune_common::repositories::worker_delivery::WorkerDeliveryRepository;
    let context = WorkerDeliveryRepository::for_execution(conn, binding.execution_id)
        .await?
        .ok_or_else(|| {
            ApiError::Forbidden("Prelaunch worker delivery context unavailable".into())
        })?;
    if context.admission != binding.admission_id || context.attempt != binding.attempt {
        return Err(ApiError::Forbidden(
            "Worker delivery context does not match current attempt".into(),
        ));
    }
    let authority = authority.ok_or_else(|| {
        ApiError::Forbidden("File allocation must retain its source authority".into())
    })?;
    let effect = WorkerDeliveryRepository::process_effect(authority, &context)?;
    WorkerDeliveryRepository::bind(
        conn,
        &context,
        version,
        None,
        i64::try_from(max_bytes)
            .map_err(|_| ApiError::BadRequest("File delivery byte cap overflow".into()))?,
        0,
        action,
        &effect,
    )
    .await?;
    crate::file_origins::reserve(conn, authority, version, &authority.origins).await?;
    effect.ensure_fresh_on(conn).await?;
    authority.ensure_fresh_on(conn).await?;
    Ok(())
}
