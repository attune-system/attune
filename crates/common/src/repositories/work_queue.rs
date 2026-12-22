//! Work queue repositories for first-class business queues.

use chrono::{DateTime, Utc};
use sqlx::{Executor, PgConnection, PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::models::{
    work_queue::{
        WorkQueue, WorkQueueBatchCoalescingConfig, WorkQueueConfig, WorkQueueDispatch,
        WorkQueueItem, WORK_QUEUE_DISPATCH_SELECT_COLUMNS, WORK_QUEUE_ITEM_SELECT_COLUMNS,
        WORK_QUEUE_SELECT_COLUMNS,
    },
    ActionReferenceVisibility, Id, JsonDict, WorkQueueBatchMode, WorkQueueDispatchStatus,
    WorkQueueItemStatus, WorkQueueUpdateStrategy,
};
use crate::queue_definition::{
    validate_queue_reference_visibility_config, validate_work_queue_batch_settings,
    validate_work_queue_config, validate_work_queue_config_for_batch_mode,
};
use crate::schema::RefValidator;
use crate::trace_tag::default_queue_item_trace_tag;
use crate::{Error, Result};

use super::recorded_consumer_observations::{RecordedExecutorBoot, RecordedRolloutReadiness};
use super::{Create, Delete, FindById, FindByRef, List, Patch, Repository, Update};

#[cfg(test)]
mod tests {
    use crate::schema::RefValidator;

    #[test]
    fn validate_queue_ref_accepts_refs_matching_db_constraint() {
        for queue_ref in ["queue", "queue_1", "queue-name", "queue.segment_2", "q.1"] {
            assert!(
                RefValidator::validate_work_queue_ref(queue_ref).is_ok(),
                "{queue_ref} should be valid"
            );
        }
    }

    #[test]
    fn validate_queue_ref_rejects_refs_failing_db_constraint() {
        for queue_ref in [
            "",
            "1queue",
            "-queue",
            "_queue",
            ".queue",
            "queue.",
            "queue..part",
        ] {
            assert!(
                RefValidator::validate_work_queue_ref(queue_ref).is_err(),
                "{queue_ref} should be invalid"
            );
        }
    }
}

// ============================================================================
// WorkQueueRepository
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct WorkQueueSearchFilters {
    pub read_visibility: Option<super::iam_ownership::ComponentReadFilter>,
    pub pack: Option<Id>,
    pub pack_ref: Option<String>,
    pub dispatch_action: Option<Id>,
    pub enabled: Option<bool>,
    pub is_adhoc: Option<bool>,
    pub search: Option<String>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug)]
pub struct WorkQueueSearchResult {
    pub rows: Vec<WorkQueue>,
    pub total: u64,
}

pub struct WorkQueueRepository;

#[derive(Clone, Copy)]
pub enum QueueVisibilityTarget {
    Queue(Id),
    Item(Id),
}

#[derive(sqlx::FromRow)]
pub struct WorkQueueVisibility {
    pub id: Id,
    pub reference: String,
    pub pack_ref: Option<String>,
    pub managing_pack_id: Option<Id>,
    pub reference_visibility: ActionReferenceVisibility,
    pub reference_allowed_pack_refs: Vec<String>,
}

impl Repository for WorkQueueRepository {
    type Entity = WorkQueue;

    fn table_name() -> &'static str {
        "work_queue"
    }
}

#[derive(Debug, Clone)]
pub struct CreateWorkQueueInput {
    pub r#ref: String,
    pub pack: Option<Id>,
    pub pack_ref: Option<String>,
    pub is_adhoc: bool,
    pub label: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub accepting_new_items: bool,
    pub dispatch_action: Option<Id>,
    pub dispatch_action_ref: String,
    pub default_priority: i32,
    pub allow_pending_update: bool,
    pub update_strategy: WorkQueueUpdateStrategy,
    pub batch_mode: WorkQueueBatchMode,
    pub item_schema: JsonDict,
    pub action_params: JsonDict,
    pub trace_tag_template: Option<String>,
    pub permission_set_refs: Option<Vec<String>>,
    pub config: JsonDict,
    pub reference_visibility: ActionReferenceVisibility,
    pub reference_allowed_pack_refs: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateWorkQueueInput {
    pub pack: Option<Patch<Id>>,
    pub pack_ref: Option<Patch<String>>,
    pub is_adhoc: Option<bool>,
    pub label: Option<String>,
    pub description: Option<Patch<String>>,
    pub enabled: Option<bool>,
    pub accepting_new_items: Option<bool>,
    pub dispatch_action: Option<Patch<Id>>,
    pub dispatch_action_ref: Option<String>,
    pub default_priority: Option<i32>,
    pub allow_pending_update: Option<bool>,
    pub update_strategy: Option<WorkQueueUpdateStrategy>,
    pub batch_mode: Option<WorkQueueBatchMode>,
    pub item_schema: Option<JsonDict>,
    pub action_params: Option<JsonDict>,
    pub trace_tag_template: Option<Patch<String>>,
    pub permission_set_refs: Option<Patch<Vec<String>>>,
    pub config: Option<JsonDict>,
    pub reference_visibility: Option<ActionReferenceVisibility>,
    pub reference_allowed_pack_refs: Option<Vec<String>>,
}

#[async_trait::async_trait]
impl FindById for WorkQueueRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE id = $1 AND retired_at IS NULL",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl FindByRef for WorkQueueRepository {
    async fn find_by_ref<'e, E>(executor: E, ref_str: &str) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE ref = $1 AND retired_at IS NULL",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .bind(ref_str)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl List for WorkQueueRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE retired_at IS NULL ORDER BY ref ASC LIMIT 1000",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

impl WorkQueueRepository {
    /// Queue details and the optional step come from the same statement snapshot.
    pub async fn find_by_ref_with_manual_dispatch(
        pool: &PgPool,
        reference: &str,
    ) -> Result<Option<(WorkQueue, bool)>> {
        #[derive(sqlx::FromRow)]
        struct QueueDetail {
            #[sqlx(flatten)]
            queue: WorkQueue,
            manual_dispatch_pending: bool,
        }

        let mut connection = pool.acquire().await?;
        let pending = if Self::manual_dispatch_access(&mut connection, &["SELECT"]).await? {
            "NOT effective_enabled AND EXISTS (
                SELECT 1 FROM work_queue_manual_dispatch WHERE queue = work_queue.id
            )"
        } else {
            "FALSE"
        };
        let query = format!(
            "SELECT {WORK_QUEUE_SELECT_COLUMNS}, ({pending}) AS manual_dispatch_pending
             FROM work_queue WHERE ref = $1 AND retired_at IS NULL"
        );
        let detail: Option<QueueDetail> = sqlx::query_as(&query)
            .bind(reference)
            .fetch_optional(&mut *connection)
            .await?;
        Ok(detail.map(|detail| (detail.queue, detail.manual_dispatch_pending)))
    }

    /// Manual stepping is an optional capability for restricted service logins.
    pub async fn manual_dispatch_access(
        connection: &mut PgConnection,
        privileges: &[&str],
    ) -> Result<bool> {
        Self::manual_table_access(connection, "work_queue_manual_dispatch", privileges).await
    }

    async fn manual_table_access(
        connection: &mut PgConnection,
        relation: &str,
        privileges: &[&str],
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(bool_and(has_table_privilege(
                 to_regclass($1), privilege
             )), FALSE)
             FROM unnest($2::TEXT[]) AS required(privilege)",
        )
        .bind(relation)
        .bind(privileges)
        .fetch_one(connection)
        .await?)
    }

    pub async fn can_advertise_manual_dispatch(connection: &mut PgConnection) -> Result<bool> {
        Ok(
            Self::manual_dispatch_access(connection, &["SELECT", "DELETE"]).await?
                && Self::manual_table_access(
                    connection,
                    "work_queue_manual_dispatch_consumer",
                    &["SELECT", "INSERT", "UPDATE", "DELETE"],
                )
                .await?,
        )
    }

    pub async fn advertise_manual_dispatch(
        connection: &mut PgConnection,
        consumer: Uuid,
        recorded: Option<RecordedExecutorBoot>,
    ) -> Result<()> {
        let (rollout, instance, boot) = recorded.map_or((None, None, None), |proof| {
            (Some(proof.rollout), Some(proof.instance), Some(proof.boot))
        });
        sqlx::query(
            "WITH renewed AS (
                INSERT INTO work_queue_manual_dispatch_consumer
                    (consumer, principal, rollout, instance, boot, expires_at, supports_bulk)
                VALUES ($1, current_user::regrole, $2, $3, $4, clock_timestamp() + INTERVAL '30 seconds', TRUE)
                ON CONFLICT (consumer) DO UPDATE
                    SET principal = EXCLUDED.principal, rollout = EXCLUDED.rollout,
                        instance = EXCLUDED.instance, boot = EXCLUDED.boot, expires_at = EXCLUDED.expires_at,
                        supports_bulk = EXCLUDED.supports_bulk
                RETURNING consumer
            )
            DELETE FROM work_queue_manual_dispatch_consumer
            WHERE consumer IN (
                SELECT consumer FROM work_queue_manual_dispatch_consumer
                WHERE consumer <> (SELECT consumer FROM renewed) AND expires_at <= clock_timestamp()
                FOR UPDATE SKIP LOCKED
            )",
        )
        .bind(consumer)
        .bind(rollout)
        .bind(instance)
        .bind(boot)
        .execute(connection)
        .await?;
        Ok(())
    }

    pub async fn manual_dispatch_executor_available(
        connection: &mut PgConnection,
        recorded: Option<&RecordedRolloutReadiness>,
    ) -> Result<bool> {
        Self::manual_dispatch_capability_available(
            connection,
            recorded.map(RecordedRolloutReadiness::executor_membership),
            None,
            false,
        )
        .await
    }

    pub async fn manual_bulk_executor_available(
        connection: &mut PgConnection,
        recorded: Option<&RecordedRolloutReadiness>,
    ) -> Result<bool> {
        Self::manual_dispatch_capability_available(
            connection,
            recorded.map(RecordedRolloutReadiness::executor_membership),
            None,
            true,
        )
        .await
    }

    pub async fn manual_dispatch_consumer_available(
        connection: &mut PgConnection,
        consumer: Uuid,
        recorded: Option<&RecordedExecutorBoot>,
    ) -> Result<bool> {
        Self::manual_dispatch_capability_available(
            connection,
            recorded.map(|proof| {
                (
                    proof.rollout,
                    std::slice::from_ref(&proof.instance),
                    std::slice::from_ref(&proof.boot),
                )
            }),
            Some(consumer),
            false,
        )
        .await
    }

    async fn manual_dispatch_capability_available(
        connection: &mut PgConnection,
        membership: Option<(Uuid, &[Uuid], &[Uuid])>,
        consumer: Option<Uuid>,
        bulk: bool,
    ) -> Result<bool> {
        if !Self::manual_table_access(
            connection,
            "work_queue_manual_dispatch_consumer",
            &["SELECT"],
        )
        .await?
        {
            return Ok(false);
        }
        let (generation, instances, boots) = membership.map_or(
            (None, [].as_slice(), [].as_slice()),
            |(generation, instances, boots)| (Some(generation), instances, boots),
        );
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM work_queue_manual_dispatch_consumer consumer
                JOIN pg_roles role ON role.oid = consumer.principal
                WHERE consumer.expires_at > clock_timestamp()
                  AND ($4::UUID IS NULL OR (consumer.consumer = $4 AND role.oid = current_user::regrole))
                  AND (NOT $5 OR (
                    consumer.supports_bulk
                    AND has_table_privilege(role.oid, to_regclass('work_queue_manual_bulk_dispatch'), 'SELECT')
                    AND has_table_privilege(role.oid, to_regclass('work_queue_manual_bulk_dispatch'), 'DELETE')
                  ))
                  AND has_schema_privilege(role.oid, (
                    SELECT relnamespace FROM pg_class
                    WHERE oid = to_regclass('work_queue_manual_dispatch')
                  ), 'USAGE')
                  AND has_table_privilege(role.oid, to_regclass('work_queue_manual_dispatch'), 'SELECT')
                  AND has_table_privilege(role.oid, to_regclass('work_queue_manual_dispatch'), 'DELETE')
                  AND NOT EXISTS (
                    SELECT 1 FROM unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']) AS required(privilege)
                    WHERE NOT has_table_privilege(role.oid, to_regclass('work_queue_manual_dispatch_consumer'), required.privilege)
                  )
                  AND CASE WHEN $1::UUID IS NULL THEN
                    has_table_privilege(role.oid, to_regclass('work_queue_item_ad_hoc_dispatch'), 'SELECT')
                    AND has_any_column_privilege(role.oid, to_regclass('work_queue_item_ad_hoc_dispatch'), 'UPDATE')
                  ELSE consumer.rollout = $1 AND EXISTS (
                        SELECT 1 FROM unnest($2::UUID[], $3::UUID[]) AS member(instance, boot)
                        WHERE member.instance = consumer.instance AND member.boot = consumer.boot
                  ) END
            )",
        )
        .bind(generation)
        .bind(instances)
        .bind(boots)
        .bind(consumer)
        .bind(bulk)
        .fetch_one(connection)
        .await?)
    }

    /// The caller holds the queue row lock through the request.
    pub async fn request_manual_dispatch(
        connection: &mut PgConnection,
        queue: Id,
        through_item: Id,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO work_queue_manual_dispatch (queue, through_item)
             SELECT q.id, $2 FROM work_queue q WHERE q.id = $1
               AND NOT q.effective_enabled AND NOT q.omission_disabled AND q.retired_at IS NULL
             ON CONFLICT (queue) DO NOTHING",
        )
        .bind(queue)
        .bind(through_item)
        .execute(connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn manual_dispatch_item_limit<'e, E>(executor: E, queue: Id) -> Result<Option<Id>>
    where
        E: Executor<'e, Database = Postgres>,
    {
        Ok(sqlx::query_scalar(
            "SELECT through_item FROM work_queue_manual_dispatch WHERE queue = $1",
        )
        .bind(queue)
        .fetch_optional(executor)
        .await?)
    }

    pub async fn manual_bulk_access(
        connection: &mut PgConnection,
        privileges: &[&str],
    ) -> Result<bool> {
        Self::manual_table_access(connection, "work_queue_manual_bulk_dispatch", privileges).await
    }

    pub async fn manual_bulk_item_limit(
        connection: &mut PgConnection,
        queue: Id,
    ) -> Result<Option<Id>> {
        if !Self::manual_bulk_access(connection, &["SELECT"]).await? {
            return Ok(None);
        }
        Ok(sqlx::query_scalar(
            "SELECT through_item FROM work_queue_manual_bulk_dispatch WHERE queue=$1",
        )
        .bind(queue)
        .fetch_optional(connection)
        .await?)
    }

    /// Both kinds of manual request share the queue row lock.
    pub async fn request_manual_bulk(
        connection: &mut PgConnection,
        queue: Id,
        through_item: Id,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO work_queue_manual_bulk_dispatch (queue, through_item)
             SELECT q.id, $2 FROM work_queue q WHERE q.id=$1
               AND NOT q.effective_enabled AND NOT q.omission_disabled AND q.retired_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM work_queue_manual_dispatch WHERE queue=$1)
             ON CONFLICT (queue) DO NOTHING",
        )
        .bind(queue)
        .bind(through_item)
        .execute(connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn consume_manual_bulk(connection: &mut PgConnection, queue: Id) -> Result<()> {
        sqlx::query("DELETE FROM work_queue_manual_bulk_dispatch WHERE queue=$1")
            .bind(queue)
            .execute(connection)
            .await?;
        Ok(())
    }

    pub async fn pending_manual_dispatches(
        pool: &PgPool,
        after_queue: Id,
        limit: u32,
    ) -> Result<Vec<Id>> {
        let mut connection = pool.acquire().await?;
        if !Self::manual_dispatch_access(&mut connection, &["SELECT", "DELETE"]).await? {
            return Ok(Vec::new());
        }
        let bulk = Self::manual_bulk_access(&mut connection, &["SELECT", "DELETE"]).await?;
        let sql = if bulk {
            "SELECT queue FROM work_queue_manual_dispatch WHERE queue > $1
             UNION SELECT queue FROM work_queue_manual_bulk_dispatch WHERE queue > $1
             ORDER BY queue LIMIT $2"
        } else {
            "SELECT queue FROM work_queue_manual_dispatch WHERE queue > $1 ORDER BY queue LIMIT $2"
        };
        Ok(sqlx::query_scalar(sql)
            .bind(after_queue)
            .bind(i64::from(limit))
            .fetch_all(&mut *connection)
            .await?)
    }

    /// The caller holds the queue row lock through dispatch creation.
    pub async fn consume_manual_dispatch(connection: &mut PgConnection, queue: Id) -> Result<()> {
        sqlx::query("DELETE FROM work_queue_manual_dispatch WHERE queue = $1")
            .bind(queue)
            .execute(connection)
            .await?;
        Ok(())
    }

    pub async fn find_by_id_for_update(
        connection: &mut PgConnection,
        queue_id: Id,
    ) -> Result<Option<WorkQueue>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORK_QUEUE_SELECT_COLUMNS} FROM work_queue WHERE id = $1 FOR UPDATE"
        ))
        .bind(queue_id)
        .fetch_optional(connection)
        .await?)
    }
    async fn validate_schema(
        connection: &mut sqlx::PgConnection,
        pack: Option<i64>,
        reference: &str,
        schema: &serde_json::Value,
        candidate: Option<&crate::value_schema::RegistryView>,
    ) -> Result<()> {
        if let Some(pack) = pack {
            super::schema_consumer::validate_fields(
                connection,
                pack,
                reference,
                &[("item_schema", Some(schema))],
                candidate,
            )
            .await
        } else {
            super::schema_contract::SchemaContractRepository::materialize_unowned(
                connection,
                crate::value_schema::SourceIdentity::Authoring {
                    component_ref: reference.into(),
                },
                crate::value_schema::SchemaContext::FlatDocument,
                schema,
            )
            .await?;
            Ok(())
        }
    }

    pub fn create<'a, 'c, A>(
        executor: A,
        input: CreateWorkQueueInput,
    ) -> impl std::future::Future<Output = Result<WorkQueue>> + Send + 'a
    where
        A: sqlx::Acquire<'c, Database = Postgres> + Send + 'a,
    {
        async move {
            let mut connection = executor.acquire().await?;
            let mut transaction = sqlx::Connection::begin(&mut *connection).await?;
            let queue = Self::create_with_registry(&mut transaction, input, None).await?;
            transaction.commit().await?;
            Ok(queue)
        }
    }

    pub(crate) async fn create_with_registry(
        connection: &mut sqlx::PgConnection,
        input: CreateWorkQueueInput,
        candidate: Option<&crate::value_schema::RegistryView>,
    ) -> Result<WorkQueue> {
        Self::validate_schema(
            connection,
            input.pack,
            &input.r#ref,
            &input.item_schema,
            candidate,
        )
        .await?;
        let queue = Self::create_row(&mut *connection, input).await?;
        super::schema_type::SchemaTypeRepository::replace_consumer_references(
            connection,
            queue.pack,
            "queue",
            &queue.r#ref,
            &[("item_schema", Some(&queue.item_schema))],
        )
        .await?;
        Ok(queue)
    }

    async fn create_row<'e, E>(executor: E, input: CreateWorkQueueInput) -> Result<WorkQueue>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        RefValidator::validate_work_queue_ref(&input.r#ref)?;
        RefValidator::validate_component_ref(&input.dispatch_action_ref)?;
        crate::queue_definition::validate_work_queue_action_params(&input.action_params)?;
        let config = validate_work_queue_config_for_batch_mode(input.batch_mode, &input.config)?;
        crate::queue_definition::validate_distinct_dispatch_actions(
            &config,
            &input.dispatch_action_ref,
        )?;
        validate_queue_reference_visibility_config(
            input.reference_visibility,
            &input.reference_allowed_pack_refs,
        )?;

        let query = format!(
            "INSERT INTO work_queue \
             (ref, pack, pack_ref, is_adhoc, label, description, enabled, accepting_new_items, \
                 dispatch_action, dispatch_action_ref, default_priority, allow_pending_update, update_strategy, \
                 batch_mode, item_schema, action_params, trace_tag_template, permission_set_refs, config, \
                 reference_visibility, reference_allowed_pack_refs) \
              VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21) \
             RETURNING {}",
            WORK_QUEUE_SELECT_COLUMNS
        );

        sqlx::query_as::<_, WorkQueue>(&query)
            .bind(&input.r#ref)
            .bind(input.pack)
            .bind(&input.pack_ref)
            .bind(input.is_adhoc)
            .bind(&input.label)
            .bind(&input.description)
            .bind(input.enabled)
            .bind(input.accepting_new_items)
            .bind(input.dispatch_action)
            .bind(&input.dispatch_action_ref)
            .bind(input.default_priority)
            .bind(input.allow_pending_update)
            .bind(input.update_strategy)
            .bind(input.batch_mode)
            .bind(&input.item_schema)
            .bind(&input.action_params)
            .bind(&input.trace_tag_template)
            .bind(&input.permission_set_refs)
            .bind(&input.config)
            .bind(input.reference_visibility)
            .bind(&input.reference_allowed_pack_refs)
            .fetch_one(executor)
            .await
            .map_err(|e| {
                if let sqlx::Error::Database(ref db_err) = e {
                    if db_err.is_unique_violation() {
                        return Error::already_exists("WorkQueue", "ref", &input.r#ref);
                    }
                }
                e.into()
            })
    }
}

impl WorkQueueRepository {
    pub fn update<'a, 'c, A>(
        executor: A,
        id: i64,
        input: UpdateWorkQueueInput,
    ) -> impl std::future::Future<Output = Result<WorkQueue>> + Send + 'a
    where
        A: sqlx::Acquire<'c, Database = Postgres> + Send + 'a,
    {
        async move {
            let mut connection = executor.acquire().await?;
            let mut transaction = sqlx::Connection::begin(&mut *connection).await?;
            let queue = Self::update_with_registry(&mut transaction, id, input, None).await?;
            transaction.commit().await?;
            Ok(queue)
        }
    }

    pub(crate) async fn update_with_registry(
        connection: &mut sqlx::PgConnection,
        id: i64,
        input: UpdateWorkQueueInput,
        candidate: Option<&crate::value_schema::RegistryView>,
    ) -> Result<WorkQueue> {
        super::schema_type::SchemaTypeRepository::lock_selection(&mut *connection).await?;
        sqlx::query("SELECT id FROM work_queue WHERE id = $1 FOR UPDATE")
            .bind(id)
            .execute(&mut *connection)
            .await?;
        let existing = Self::get_by_id(&mut *connection, id).await?;
        let pack = match &input.pack {
            Some(Patch::Set(pack)) => Some(*pack),
            Some(Patch::Clear) => None,
            None => existing.pack,
        };
        Self::validate_schema(
            connection,
            pack,
            &existing.r#ref,
            input.item_schema.as_ref().unwrap_or(&existing.item_schema),
            candidate,
        )
        .await?;
        let queue = Self::update_row(&mut *connection, id, input).await?;
        if existing.pack != queue.pack {
            super::schema_type::SchemaTypeRepository::replace_consumer_references(
                connection,
                existing.pack,
                "queue",
                &queue.r#ref,
                &[("item_schema", None)],
            )
            .await?;
        }
        super::schema_type::SchemaTypeRepository::replace_consumer_references(
            connection,
            queue.pack,
            "queue",
            &queue.r#ref,
            &[("item_schema", Some(&queue.item_schema))],
        )
        .await?;
        Ok(queue)
    }

    async fn update_row<'e, E>(
        executor: E,
        id: i64,
        input: UpdateWorkQueueInput,
    ) -> Result<WorkQueue>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if let Some(dispatch_action_ref) = &input.dispatch_action_ref {
            RefValidator::validate_component_ref(dispatch_action_ref)?;
        }
        if let Some(action_params) = &input.action_params {
            crate::queue_definition::validate_work_queue_action_params(action_params)?;
        }
        if let Some(config) = &input.config {
            validate_work_queue_config(config)?;
        }
        if let Some(visibility) = input.reference_visibility {
            if visibility != ActionReferenceVisibility::Restricted {
                if let Some(allowed_pack_refs) = &input.reference_allowed_pack_refs {
                    if !allowed_pack_refs.is_empty() {
                        return Err(Error::validation(
                            "reference_allowed_pack_refs may only be set when reference_visibility is restricted",
                        ));
                    }
                }
            }
        }
        if let Some(allowed_pack_refs) = &input.reference_allowed_pack_refs {
            for pack_ref in allowed_pack_refs {
                RefValidator::validate_pack_ref(pack_ref)?;
            }
        }
        if let (Some(batch_mode), Some(config)) = (input.batch_mode, input.config.as_ref()) {
            let parsed_config = validate_work_queue_config(config)?;
            validate_work_queue_batch_settings(batch_mode, &parsed_config)?;
        }

        let mut query = QueryBuilder::new("UPDATE work_queue SET ");
        let mut has_updates = false;

        if let Some(pack) = &input.pack {
            query.push("pack = ");
            match pack {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<Id>::None),
            };
            has_updates = true;
        }

        if let Some(pack_ref) = &input.pack_ref {
            if has_updates {
                query.push(", ");
            }
            query.push("pack_ref = ");
            match pack_ref {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }

        if let Some(is_adhoc) = input.is_adhoc {
            if has_updates {
                query.push(", ");
            }
            query.push("is_adhoc = ").push_bind(is_adhoc);
            has_updates = true;
        }

        if let Some(label) = &input.label {
            if has_updates {
                query.push(", ");
            }
            query.push("label = ").push_bind(label);
            has_updates = true;
        }

        if let Some(description) = &input.description {
            if has_updates {
                query.push(", ");
            }
            query.push("description = ");
            match description {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }

        if let Some(enabled) = input.enabled {
            if has_updates {
                query.push(", ");
            }
            query.push("enabled_override = ").push_bind(enabled);
            has_updates = true;
        }

        if let Some(accepting_new_items) = input.accepting_new_items {
            if has_updates {
                query.push(", ");
            }
            query
                .push("accepting_new_items = ")
                .push_bind(accepting_new_items);
            has_updates = true;
        }

        if let Some(dispatch_action) = &input.dispatch_action {
            if has_updates {
                query.push(", ");
            }
            query.push("dispatch_action = ");
            match dispatch_action {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<Id>::None),
            };
            has_updates = true;
        }

        if let Some(dispatch_action_ref) = &input.dispatch_action_ref {
            if has_updates {
                query.push(", ");
            }
            query
                .push("dispatch_action_ref = ")
                .push_bind(dispatch_action_ref);
            has_updates = true;
        }

        if let Some(default_priority) = input.default_priority {
            if has_updates {
                query.push(", ");
            }
            query
                .push("default_priority = ")
                .push_bind(default_priority);
            has_updates = true;
        }

        if let Some(allow_pending_update) = input.allow_pending_update {
            if has_updates {
                query.push(", ");
            }
            query
                .push("allow_pending_update = ")
                .push_bind(allow_pending_update);
            has_updates = true;
        }

        if let Some(update_strategy) = input.update_strategy {
            if has_updates {
                query.push(", ");
            }
            query.push("update_strategy = ").push_bind(update_strategy);
            has_updates = true;
        }

        if let Some(batch_mode) = input.batch_mode {
            if has_updates {
                query.push(", ");
            }
            query.push("batch_mode = ").push_bind(batch_mode);
            has_updates = true;
        }

        if let Some(item_schema) = &input.item_schema {
            if has_updates {
                query.push(", ");
            }
            query.push("item_schema = ").push_bind(item_schema);
            has_updates = true;
        }

        if let Some(action_params) = &input.action_params {
            if has_updates {
                query.push(", ");
            }
            query.push("action_params = ").push_bind(action_params);
            has_updates = true;
        }

        if let Some(trace_tag_template) = &input.trace_tag_template {
            if has_updates {
                query.push(", ");
            }
            query.push("trace_tag_template = ");
            match trace_tag_template {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }

        if let Some(permission_set_refs) = &input.permission_set_refs {
            if has_updates {
                query.push(", ");
            }
            query.push("permission_set_refs = ");
            match permission_set_refs {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<Vec<String>>::None),
            };
            has_updates = true;
        }

        if let Some(config) = &input.config {
            if has_updates {
                query.push(", ");
            }
            query.push("config = ").push_bind(config);
            has_updates = true;
        }

        if let Some(reference_visibility) = input.reference_visibility {
            if has_updates {
                query.push(", ");
            }
            query
                .push("reference_visibility = ")
                .push_bind(reference_visibility);
            has_updates = true;
        }

        if let Some(reference_allowed_pack_refs) = &input.reference_allowed_pack_refs {
            if has_updates {
                query.push(", ");
            }
            query
                .push("reference_allowed_pack_refs = ")
                .push_bind(reference_allowed_pack_refs);
            has_updates = true;
        }

        if !has_updates {
            return Self::get_by_id(executor, id).await;
        }

        query.push(", updated = NOW() WHERE id = ").push_bind(id);
        query.push(" RETURNING ").push(WORK_QUEUE_SELECT_COLUMNS);

        query
            .build_query_as::<WorkQueue>()
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Delete for WorkQueueRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let (exists, blocked, deleted): (bool, bool, bool) = sqlx::query_as(
            "WITH target AS ( \
                 SELECT EXISTS (SELECT 1 FROM work_queue WHERE id = $1) AS exists, \
                        EXISTS ( \
                            SELECT 1 FROM work_queue_item item \
                            JOIN workflow_task_wait wait ON wait.work_queue_item = item.id \
                            WHERE item.queue = $1 AND wait.state = 'waiting' \
                        ) AS blocked \
             ), deleted AS ( \
                 DELETE FROM work_queue \
                 WHERE id = $1 AND NOT (SELECT blocked FROM target) \
                 RETURNING pack, ref \
             ), removed_edges AS ( \
                 DELETE FROM schema_type_reference edge USING deleted \
                 WHERE edge.source_pack IS NOT DISTINCT FROM deleted.pack AND edge.source_ref = deleted.ref \
                   AND edge.source_kind = 'queue' \
             ) \
             SELECT target.exists, target.blocked, EXISTS (SELECT 1 FROM deleted) AS deleted \
             FROM target",
        )
        .bind(id)
        .fetch_one(executor)
        .await
        .map_err(|error| map_active_wait_delete_error(error, "work queue", id))?;
        if blocked {
            return Err(Error::invalid_state(format!(
                "work queue {id} contains an item targeted by an active workflow wait"
            )));
        }
        Ok(exists && deleted)
    }
}

impl WorkQueueRepository {
    fn visibility_columns() -> String {
        let managing_pack = super::iam_ownership::component_pack("q");
        format!(
            "q.id, q.ref AS reference, q.pack_ref, {managing_pack} AS managing_pack_id, \
             q.reference_visibility, q.reference_allowed_pack_refs"
        )
    }

    pub async fn list_visibility_targets<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<Vec<WorkQueueVisibility>>
    where
        E: Executor<'e, Database = Postgres>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let query = format!(
            "SELECT {} FROM work_queue q WHERE q.id = ANY($1) AND q.retired_at IS NULL",
            Self::visibility_columns()
        );
        sqlx::query_as(&query)
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_visibility_target(
        connection: &mut PgConnection,
        target: QueueVisibilityTarget,
    ) -> Result<Option<WorkQueueVisibility>> {
        Self::load_visibility_target(connection, target, false).await
    }

    /// In a transaction with shared graph admission, preserve the item,
    /// queue, then managing pack lock order of runtime target resolution.
    /// This method retains the item and queue rows for the caller.
    pub async fn lock_visibility_target(
        connection: &mut PgConnection,
        target: QueueVisibilityTarget,
    ) -> Result<Option<WorkQueueVisibility>> {
        Self::load_visibility_target(connection, target, true).await
    }

    async fn load_visibility_target(
        connection: &mut PgConnection,
        target: QueueVisibilityTarget,
        lock_rows: bool,
    ) -> Result<Option<WorkQueueVisibility>> {
        let lock = if lock_rows { " FOR SHARE" } else { "" };
        let id = match target {
            QueueVisibilityTarget::Queue(id) => id,
            QueueVisibilityTarget::Item(id) => {
                if lock_rows {
                    crate::runtime_authority::positive_id(id)?;
                }
                // Item grants use the stored parent relation. The item's
                // copied queue_ref is historical metadata.
                let query = format!("SELECT queue FROM work_queue_item WHERE id = $1{lock}");
                let Some(queue) = sqlx::query_scalar(&query)
                    .bind(id)
                    .fetch_optional(&mut *connection)
                    .await?
                else {
                    return Ok(None);
                };
                queue
            }
        };
        if lock_rows {
            crate::runtime_authority::positive_id(id)?;
        }
        let query = format!(
            "SELECT {} FROM work_queue q WHERE q.id = $1 AND q.retired_at IS NULL{lock}",
            Self::visibility_columns()
        );
        Ok(sqlx::query_as(&query)
            .bind(id)
            .fetch_optional(connection)
            .await?)
    }

    pub async fn find_by_id_for_share(
        connection: &mut PgConnection,
        queue_id: Id,
    ) -> Result<Option<WorkQueue>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORK_QUEUE_SELECT_COLUMNS} FROM work_queue WHERE id = $1 FOR SHARE"
        ))
        .bind(queue_id)
        .fetch_optional(connection)
        .await?)
    }
    pub async fn item_schema_source(
        connection: &mut PgConnection,
        queue_id: Id,
    ) -> Result<crate::value_schema::SourceIdentity> {
        let (queue_ref, is_adhoc, release, digest): (String, bool, Option<Id>, Option<String>) = sqlx::query_as(
            "SELECT q.ref, q.is_adhoc, q.managed_release, r.digest FROM work_queue q LEFT JOIN pack_release r ON r.id = q.managed_release WHERE q.id = $1 FOR SHARE OF q"
        ).bind(queue_id).fetch_one(connection).await?;
        if is_adhoc {
            Ok(crate::value_schema::SourceIdentity::Assigned {
                component_ref: queue_ref,
                assignment_id: Uuid::new_v4(),
            })
        } else {
            Ok(crate::value_schema::SourceIdentity::Released {
                component_ref: queue_ref,
                release_id: release.ok_or_else(|| {
                    crate::Error::validation("Queue schema has no immutable source release")
                })?,
                release_digest: digest.ok_or_else(|| {
                    crate::Error::validation("Queue schema source release is unavailable")
                })?,
            })
        }
    }
    pub async fn find_by_ref_including_retired<'e, E>(
        executor: E,
        ref_str: &str,
    ) -> Result<Option<WorkQueue>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as::<_, WorkQueue>(&format!(
            "SELECT {WORK_QUEUE_SELECT_COLUMNS} FROM work_queue WHERE ref = $1"
        ))
        .bind(ref_str)
        .fetch_optional(executor)
        .await
        .map_err(Into::into)
    }

    pub async fn find_by_pack<'e, E>(executor: E, pack_id: Id) -> Result<Vec<WorkQueue>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE pack = $1 AND retired_at IS NULL ORDER BY ref ASC",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .bind(pack_id)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn list_enabled<'e, E>(executor: E) -> Result<Vec<WorkQueue>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE effective_enabled AND retired_at IS NULL ORDER BY ref ASC",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn list_by_pack_ref<'e, E>(executor: E, pack_ref: &str) -> Result<Vec<WorkQueue>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue WHERE pack_ref = $1 AND retired_at IS NULL ORDER BY ref ASC",
            WORK_QUEUE_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueue>(&query)
            .bind(pack_ref)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn search<'e, E>(
        db: E,
        filters: &WorkQueueSearchFilters,
    ) -> Result<WorkQueueSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
            "SELECT {} FROM work_queue WHERE retired_at IS NULL",
            WORK_QUEUE_SELECT_COLUMNS
        ));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT COUNT(*) FROM work_queue WHERE retired_at IS NULL");
        let mut has_where = true;

        macro_rules! push_condition {
            ($sql:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($sql).push_bind($value.clone());
                count_qb.push($sql).push_bind($value);
            }};
        }

        if let Some(pack) = filters.pack {
            push_condition!("pack = ", pack);
        }
        if let Some(ref pack_ref) = filters.pack_ref {
            push_condition!("pack_ref = ", pack_ref.clone());
        }
        if let Some(dispatch_action) = filters.dispatch_action {
            push_condition!("dispatch_action = ", dispatch_action);
        }
        if let Some(enabled) = filters.enabled {
            push_condition!("effective_enabled = ", enabled);
        }
        if let Some(is_adhoc) = filters.is_adhoc {
            push_condition!("is_adhoc = ", is_adhoc);
        }
        if let Some(ref search) = filters.search {
            let search = format!("%{}%", search.trim());
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            qb.push("(ref ILIKE ")
                .push_bind(search.clone())
                .push(" OR label ILIKE ")
                .push_bind(search.clone())
                .push(" OR COALESCE(description, '') ILIKE ")
                .push_bind(search.clone())
                .push(")");
            count_qb
                .push("(ref ILIKE ")
                .push_bind(search.clone())
                .push(" OR label ILIKE ")
                .push_bind(search.clone())
                .push(" OR COALESCE(description, '') ILIKE ")
                .push_bind(search)
                .push(")");
        }

        let _ = has_where;

        if let Some(visibility) = &filters.read_visibility {
            for query in [&mut qb, &mut count_qb] {
                query.push(" AND ");
                super::iam_ownership::push_component_read(
                    query,
                    visibility,
                    "work_queue",
                    crate::rbac::Resource::Queues,
                );
            }
        }

        let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;

        qb.push(" ORDER BY ref ASC LIMIT ")
            .push_bind(filters.limit as i64)
            .push(" OFFSET ")
            .push_bind(filters.offset as i64);

        let rows = qb.build_query_as::<WorkQueue>().fetch_all(db).await?;

        Ok(WorkQueueSearchResult {
            rows,
            total: total.max(0) as u64,
        })
    }

    pub fn parse_config(queue: &WorkQueue) -> Result<WorkQueueConfig> {
        serde_json::from_value(queue.config.clone()).map_err(Into::into)
    }

    pub async fn delete_non_adhoc_by_pack_excluding<'e, E>(
        executor: E,
        pack_id: Id,
        keep_refs: &[String],
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let (blocked, deleted): (bool, i64) = sqlx::query_as(
            "WITH candidates AS MATERIALIZED ( \
                 SELECT id FROM work_queue \
                 WHERE pack = $1 AND is_adhoc = false AND ref != ALL($2) \
             ), blocked AS ( \
                 SELECT EXISTS ( \
                     SELECT 1 FROM work_queue_item item \
                     JOIN workflow_task_wait wait ON wait.work_queue_item = item.id \
                     WHERE item.queue IN (SELECT id FROM candidates) AND wait.state = 'waiting' \
                 ) AS value \
             ), deleted AS ( \
                 DELETE FROM work_queue \
                 WHERE id IN (SELECT id FROM candidates) \
                   AND NOT (SELECT value FROM blocked) \
                 RETURNING 1 \
             ) \
             SELECT blocked.value, (SELECT COUNT(*)::BIGINT FROM deleted) \
             FROM blocked",
        )
        .bind(pack_id)
        .bind(keep_refs)
        .fetch_one(executor)
        .await
        .map_err(|error| map_active_wait_delete_error(error, "work queue pack", pack_id))?;
        if blocked {
            return Err(Error::invalid_state(format!(
                "pack {pack_id} contains a work queue item targeted by an active workflow wait"
            )));
        }
        Ok(deleted.max(0) as u64)
    }
}

// ============================================================================
// WorkQueueItemRepository
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct WorkQueueItemSearchFilters {
    pub queue: Option<Id>,
    pub queue_ref: Option<String>,
    pub item_key: Option<String>,
    pub statuses: Option<Vec<WorkQueueItemStatus>>,
    pub enqueue_source: Option<String>,
    pub requested_by_identity: Option<Id>,
    pub requested_by_execution: Option<Id>,
    pub requested_by_enforcement: Option<Id>,
    pub leased_execution: Option<Id>,
    pub lease_token: Option<Uuid>,
    pub only_expired_leases: bool,
    pub now: Option<DateTime<Utc>>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug)]
pub struct WorkQueueItemSearchResult {
    pub rows: Vec<WorkQueueItem>,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct WorkQueueItemJsonPathSelector {
    pub path: String,
    pub vars: JsonDict,
}

#[derive(Debug, Clone)]
pub struct CreateWorkQueueItemInput {
    pub queue: Id,
    pub queue_ref: String,
    pub item_key: Option<String>,
    pub priority: i32,
    pub status: WorkQueueItemStatus,
    pub payload: JsonDict,
    pub metadata: JsonDict,
    pub trace_tag: Option<String>,
    pub enqueue_source: String,
    pub requested_by_identity: Option<Id>,
    pub requested_by_execution: Option<Id>,
    pub requested_by_enforcement: Option<Id>,
    pub leased_execution: Option<Id>,
    pub lease_token: Option<Uuid>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub attempt_count: i32,
    pub last_error: Option<JsonDict>,
    pub ack_summary: Option<JsonDict>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateWorkQueueItemInput {
    pub item_key: Option<Patch<String>>,
    pub priority: Option<i32>,
    pub status: Option<WorkQueueItemStatus>,
    pub payload: Option<JsonDict>,
    pub metadata: Option<JsonDict>,
    pub trace_tag: Option<Patch<String>>,
    pub enqueue_source: Option<String>,
    pub requested_by_identity: Option<Patch<Id>>,
    pub requested_by_execution: Option<Patch<Id>>,
    pub requested_by_enforcement: Option<Patch<Id>>,
    pub leased_execution: Option<Patch<Id>>,
    pub lease_token: Option<Patch<Uuid>>,
    pub lease_expires_at: Option<Patch<DateTime<Utc>>>,
    pub attempt_count: Option<i32>,
    pub last_error: Option<Patch<JsonDict>>,
    pub ack_summary: Option<Patch<JsonDict>>,
}

#[derive(Debug, Clone)]
pub struct LeaseWorkQueueItemsInput {
    pub separate_requesters: bool,
    pub queue: Id,
    pub ready_statuses: Vec<WorkQueueItemStatus>,
    pub limit: i64,
    pub batch_coalescing: Option<WorkQueueBatchCoalescingConfig>,
    pub leased_execution: Option<Id>,
    pub lease_token: Uuid,
    pub lease_expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ReleaseWorkQueueLeaseInput {
    pub lease_token: Uuid,
    pub new_status: WorkQueueItemStatus,
    pub leased_execution: Option<Id>,
    pub last_error: Option<JsonDict>,
    pub ack_summary: Option<JsonDict>,
}

pub struct WorkQueueItemRepository;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkQueueBulkReadiness {
    Ready,
    Paused,
    BelowThreshold,
    ExceedsLimit,
    IncompatibleItems,
}

#[derive(sqlx::FromRow)]
struct BulkCandidates {
    pending: i64,
    compatible: Vec<Id>,
}

impl BulkCandidates {
    fn readiness(
        &self,
        bulk: &crate::models::WorkQueueBulkDispatchConfig,
        bypass_threshold: bool,
    ) -> WorkQueueBulkReadiness {
        use WorkQueueBulkReadiness::*;
        let minimum = if bypass_threshold {
            1
        } else {
            i64::from(bulk.threshold)
        };
        let compatible = self.compatible.len() as i64;
        if self.pending < minimum {
            BelowThreshold
        } else if bulk.max_items_per_run.is_none()
            && self.pending > i64::from(crate::models::MAX_WHOLE_BULK_BACKLOG_ITEMS)
        {
            ExceedsLimit
        } else if compatible == 0
            || (bulk.max_items_per_run.is_none() && compatible != self.pending)
        {
            IncompatibleItems
        } else {
            Ready
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WorkQueueBacklogSummaryRow {
    pub queue_ref: String,
    pub queued: i64,
    pub retry: i64,
    pub leased: i64,
    pub total_backlog: i64,
}

impl Repository for WorkQueueItemRepository {
    type Entity = WorkQueueItem;

    fn table_name() -> &'static str {
        "work_queue_item"
    }
}

#[async_trait::async_trait]
impl FindById for WorkQueueItemRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item WHERE id = $1",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl List for WorkQueueItemRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item ORDER BY created DESC LIMIT 1000",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Create for WorkQueueItemRepository {
    type CreateInput = CreateWorkQueueItemInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot(executor, input, None).await
    }
}

impl WorkQueueItemRepository {
    /// The caller holds the queue lock, excluding new item IDs until commit.
    pub async fn latest_ready_item_id(
        connection: &mut PgConnection,
        queue: Id,
    ) -> Result<Option<Id>> {
        Ok(sqlx::query_scalar(
            "SELECT MAX(id) FROM work_queue_item WHERE queue = $1 AND status IN ('queued', 'retry')",
        )
        .bind(queue)
        .fetch_one(connection)
        .await?)
    }

    pub async fn has_ready_items(
        connection: &mut PgConnection,
        queue: Id,
        through_item: Id,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM work_queue_item
                WHERE queue = $1 AND status IN ('queued', 'retry')
                  AND id <= $2
            )",
        )
        .bind(queue)
        .bind(through_item)
        .fetch_one(connection)
        .await?)
    }

    /// Advisory readiness snapshot for a bounded queue poll. This takes no item
    /// locks and grants no dispatch authority. Leasing must recheck eligibility;
    /// concurrent enqueues/retries can be picked up by the next poll.
    pub async fn queues_with_ready_items(pool: &PgPool, queue_ids: &[Id]) -> Result<Vec<Id>> {
        if queue_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(
            "SELECT candidate.queue FROM unnest($1::bigint[]) AS candidate(queue)
             WHERE EXISTS (
                 SELECT 1 FROM work_queue_item item
                 WHERE item.queue = candidate.queue
                   AND item.status = ANY($2::work_queue_item_status_enum[])
             )",
        )
        .bind(queue_ids)
        .bind([WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry].as_slice())
        .fetch_all(pool)
        .await?)
    }

    pub async fn create_bound_pinned<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
        binding: &crate::value_schema::ValueSchemaBinding,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        binding
            .validate(crate::value_schema::SchemaContext::FlatDocument)
            .map_err(|error| {
                crate::Error::validation(format!("Invalid queue item admission contract: {error}"))
            })?;
        if binding.contract.source.component_ref() != input.queue_ref {
            return Err(crate::Error::validation(
                "Queue payload contract does not match its owner",
            ));
        }
        Self::create_with_snapshot_and_binding(executor, input, Some(snapshot), Some(binding)).await
    }
    pub async fn create_pinned<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot(executor, input, Some(snapshot)).await
    }

    async fn create_with_snapshot<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
        snapshot: Option<&crate::models::ExecutionExecutableSnapshot>,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot_and_binding(executor, input, snapshot, None).await
    }

    async fn create_with_snapshot_and_binding<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
        snapshot: Option<&crate::models::ExecutionExecutableSnapshot>,
        binding: Option<&crate::value_schema::ValueSchemaBinding>,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut input = input;
        if input.trace_tag.is_none() {
            input.trace_tag = Some(default_queue_item_trace_tag(
                &input.queue_ref,
                Utc::now().timestamp_millis(),
            )?);
        }
        // Acquire the queue lock before the INSERT allocates an item ID. A
        // manual step holds the conflicting lock when it captures its cutoff.
        let query = format!(
            "WITH owner AS MATERIALIZED (SELECT id FROM work_queue WHERE id = $1 FOR KEY SHARE) \
             INSERT INTO work_queue_item \
              (queue, queue_ref, pack_release, pack_release_digest, executable_snapshot, item_key, priority, status, payload, metadata, trace_tag, enqueue_source, \
              requested_by_identity, requested_by_execution, requested_by_enforcement, \
              leased_execution, lease_token, lease_expires_at, attempt_count, last_error, \
               ack_summary, schema_binding) \
               SELECT owner.id, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22 FROM owner \
             RETURNING {}",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );

        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(input.queue)
            .bind(&input.queue_ref)
            .bind(snapshot.map(|value| value.release.id))
            .bind(snapshot.map(|value| value.release.digest.as_str()))
            .bind(snapshot.map(sqlx::types::Json))
            .bind(&input.item_key)
            .bind(input.priority)
            .bind(input.status)
            .bind(&input.payload)
            .bind(&input.metadata)
            .bind(&input.trace_tag)
            .bind(&input.enqueue_source)
            .bind(input.requested_by_identity)
            .bind(input.requested_by_execution)
            .bind(input.requested_by_enforcement)
            .bind(input.leased_execution)
            .bind(input.lease_token)
            .bind(input.lease_expires_at)
            .bind(input.attempt_count)
            .bind(&input.last_error)
            .bind(&input.ack_summary)
            .bind(binding.map(sqlx::types::Json))
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Update for WorkQueueItemRepository {
    type UpdateInput = UpdateWorkQueueItemInput;

    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::update_if_statuses(executor, id, &[], input)
            .await?
            .ok_or_else(|| Error::not_found("WorkQueueItem", "id", id.to_string()))
    }
}

#[async_trait::async_trait]
impl Delete for WorkQueueItemRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let (exists, blocked, deleted): (bool, bool, bool) = sqlx::query_as(
            "WITH target AS ( \
                 SELECT EXISTS (SELECT 1 FROM work_queue_item WHERE id = $1) AS exists, \
                        EXISTS ( \
                            SELECT 1 FROM workflow_task_wait \
                            WHERE work_queue_item = $1 AND state = 'waiting' \
                        ) AS blocked \
             ), deleted AS ( \
                 DELETE FROM work_queue_item \
                 WHERE id = $1 AND NOT (SELECT blocked FROM target) \
                 RETURNING 1 \
             ) \
             SELECT target.exists, target.blocked, EXISTS (SELECT 1 FROM deleted) AS deleted \
             FROM target",
        )
        .bind(id)
        .fetch_one(executor)
        .await
        .map_err(|error| map_active_wait_delete_error(error, "work queue item", id))?;
        if blocked {
            return Err(Error::invalid_state(format!(
                "work queue item {id} is targeted by an active workflow wait"
            )));
        }
        Ok(exists && deleted)
    }
}

impl WorkQueueItemRepository {
    pub const MUTABLE_PENDING_STATUSES: [WorkQueueItemStatus; 2] =
        [WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry];

    pub fn mutable_pending_statuses() -> &'static [WorkQueueItemStatus] {
        &Self::MUTABLE_PENDING_STATUSES
    }

    pub fn is_mutable_pending_status(status: WorkQueueItemStatus) -> bool {
        Self::MUTABLE_PENDING_STATUSES.contains(&status)
    }

    pub async fn find_by_id_for_update(
        conn: &mut PgConnection,
        id: Id,
    ) -> Result<Option<WorkQueueItem>> {
        let query = format!(
            "SELECT {WORK_QUEUE_ITEM_SELECT_COLUMNS} FROM work_queue_item WHERE id = $1 FOR UPDATE"
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(id)
            .fetch_optional(conn)
            .await
            .map_err(Into::into)
    }

    /// Return per-queue backlog snapshot rows for queued/retry/leased item statuses.
    pub async fn backlog_summary<'e, E>(
        executor: E,
        queue_refs: Option<&[String]>,
    ) -> Result<Vec<WorkQueueBacklogSummaryRow>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let rows = if let Some(queue_refs) = queue_refs {
            if queue_refs.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query_as::<_, WorkQueueBacklogSummaryRow>(
                r#"
                SELECT
                    queue_ref,
                    COUNT(*) FILTER (WHERE status = 'queued')::bigint AS queued,
                    COUNT(*) FILTER (WHERE status = 'retry')::bigint AS retry,
                    COUNT(*) FILTER (WHERE status = 'leased')::bigint AS leased,
                    COUNT(*) FILTER (WHERE status IN ('queued', 'retry', 'leased'))::bigint AS total_backlog
                FROM work_queue_item
                WHERE status IN ('queued', 'retry', 'leased')
                  AND queue_ref = ANY($1::text[])
                GROUP BY queue_ref
                ORDER BY queue_ref ASC
                "#,
            )
            .bind(queue_refs)
            .fetch_all(executor)
            .await?
        } else {
            sqlx::query_as::<_, WorkQueueBacklogSummaryRow>(
                r#"
                SELECT
                    queue_ref,
                    COUNT(*) FILTER (WHERE status = 'queued')::bigint AS queued,
                    COUNT(*) FILTER (WHERE status = 'retry')::bigint AS retry,
                    COUNT(*) FILTER (WHERE status = 'leased')::bigint AS leased,
                    COUNT(*) FILTER (WHERE status IN ('queued', 'retry', 'leased'))::bigint AS total_backlog
                FROM work_queue_item
                WHERE status IN ('queued', 'retry', 'leased')
                GROUP BY queue_ref
                ORDER BY queue_ref ASC
                "#,
            )
            .fetch_all(executor)
            .await?
        };

        Ok(rows)
    }

    pub async fn list_by_related_executions<'e, E>(
        executor: E,
        execution_ids: &[Id],
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if execution_ids.is_empty() {
            return Ok(Vec::new());
        }

        let query = format!(
            "SELECT {} FROM work_queue_item \
             WHERE requested_by_execution = ANY($1) OR leased_execution = ANY($1) \
             ORDER BY created ASC, id ASC",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(execution_ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub(crate) fn selected_item_document_sql() -> &'static str {
        "jsonb_strip_nulls(jsonb_build_object(\
            'payload', payload, \
            'metadata', metadata, \
            'item_key', item_key, \
            'priority', priority, \
            'status', status, \
            'enqueue_source', enqueue_source, \
            'attempt_count', attempt_count\
        ))"
    }

    pub async fn count_selected_mutable<'e, E>(
        executor: E,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT COUNT(*) FROM work_queue_item \
             WHERE queue = $1 \
               AND status = ANY($2::work_queue_item_status_enum[]) \
               AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb)",
            Self::selected_item_document_sql()
        );
        let total: i64 = sqlx::query_scalar(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .fetch_one(executor)
            .await?;

        Ok(total.max(0) as u64)
    }

    pub async fn preview_selected_mutable<'e, E>(
        db: E,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
        limit: u32,
    ) -> Result<WorkQueueItemSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let total = Self::count_selected_mutable(db, queue, selector).await?;
        let query = format!(
            "SELECT {} FROM work_queue_item \
             WHERE queue = $1 \
               AND status = ANY($2::work_queue_item_status_enum[]) \
               AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb) \
             ORDER BY priority DESC, created ASC, id ASC \
             LIMIT $5",
            WORK_QUEUE_ITEM_SELECT_COLUMNS,
            Self::selected_item_document_sql()
        );
        let rows = sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .bind(limit as i64)
            .fetch_all(db)
            .await?;

        Ok(WorkQueueItemSearchResult { rows, total })
    }

    pub async fn preview_selected_mutable_with_conn(
        connection: &mut PgConnection,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
        limit: u32,
    ) -> Result<WorkQueueItemSearchResult> {
        let total = Self::count_selected_mutable(&mut *connection, queue, selector).await?;
        let query = format!(
            "SELECT {} FROM work_queue_item WHERE queue = $1 \
             AND status = ANY($2::work_queue_item_status_enum[]) \
             AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb) \
             ORDER BY priority DESC, created ASC, id ASC LIMIT $5",
            WORK_QUEUE_ITEM_SELECT_COLUMNS,
            Self::selected_item_document_sql()
        );
        let rows = sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .bind(limit as i64)
            .fetch_all(&mut *connection)
            .await?;
        Ok(WorkQueueItemSearchResult { rows, total })
    }

    pub async fn list_selected_mutable<'e, E>(
        executor: E,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item \
             WHERE queue = $1 \
               AND status = ANY($2::work_queue_item_status_enum[]) \
               AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb) \
             ORDER BY priority DESC, created ASC, id ASC",
            WORK_QUEUE_ITEM_SELECT_COLUMNS,
            Self::selected_item_document_sql()
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn cancel_selected_mutable<'e, E>(
        executor: E,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "UPDATE work_queue_item \
             SET status = 'cancelled'::work_queue_item_status_enum, updated = NOW() \
             WHERE queue = $1 \
               AND status = ANY($2::work_queue_item_status_enum[]) \
               AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb)",
            Self::selected_item_document_sql()
        );
        let result = sqlx::query(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    pub async fn reprioritize_selected_mutable<'e, E>(
        executor: E,
        queue: Id,
        selector: &WorkQueueItemJsonPathSelector,
        priority: i32,
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "UPDATE work_queue_item \
             SET priority = $5, updated = NOW() \
             WHERE queue = $1 \
               AND status = ANY($2::work_queue_item_status_enum[]) \
               AND jsonb_path_exists({}, $3::jsonpath, $4::jsonb)",
            Self::selected_item_document_sql()
        );
        let result = sqlx::query(&query)
            .bind(queue)
            .bind(Self::mutable_pending_statuses())
            .bind(&selector.path)
            .bind(&selector.vars)
            .bind(priority)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    async fn update_internal<'e, E>(
        executor: E,
        id: i64,
        allowed_statuses: Option<&[WorkQueueItemStatus]>,
        input: UpdateWorkQueueItemInput,
    ) -> Result<Option<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut query = QueryBuilder::new("UPDATE work_queue_item SET ");
        let mut has_updates = false;

        if let Some(item_key) = &input.item_key {
            query.push("item_key = ");
            match item_key {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }

        macro_rules! push_simple_field {
            ($field:expr, $column:expr) => {
                if let Some(value) = $field {
                    if has_updates {
                        query.push(", ");
                    }
                    query.push($column).push(" = ").push_bind(value);
                    has_updates = true;
                }
            };
        }

        push_simple_field!(input.priority, "priority");
        push_simple_field!(input.status, "status");
        if let Some(payload) = &input.payload {
            if has_updates {
                query.push(", ");
            }
            query.push("payload = ").push_bind(payload);
            has_updates = true;
        }
        if let Some(metadata) = &input.metadata {
            if has_updates {
                query.push(", ");
            }
            query.push("metadata = ").push_bind(metadata);
            has_updates = true;
        }
        if let Some(trace_tag) = &input.trace_tag {
            if has_updates {
                query.push(", ");
            }
            query.push("trace_tag = ");
            match trace_tag {
                Patch::Set(value) => query.push_bind(value),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }
        if let Some(enqueue_source) = &input.enqueue_source {
            if has_updates {
                query.push(", ");
            }
            query.push("enqueue_source = ").push_bind(enqueue_source);
            has_updates = true;
        }

        macro_rules! push_patch_field {
            ($field:expr, $column:expr, $clear_ty:ty) => {
                if let Some(value) = &$field {
                    if has_updates {
                        query.push(", ");
                    }
                    query.push($column).push(" = ");
                    match value {
                        Patch::Set(inner) => query.push_bind(inner),
                        Patch::Clear => query.push_bind(Option::<$clear_ty>::None),
                    };
                    has_updates = true;
                }
            };
        }

        push_patch_field!(input.requested_by_identity, "requested_by_identity", Id);
        push_patch_field!(input.requested_by_execution, "requested_by_execution", Id);
        push_patch_field!(
            input.requested_by_enforcement,
            "requested_by_enforcement",
            Id
        );
        push_patch_field!(input.leased_execution, "leased_execution", Id);
        push_patch_field!(input.lease_token, "lease_token", Uuid);
        push_patch_field!(input.lease_expires_at, "lease_expires_at", DateTime<Utc>);
        push_simple_field!(input.attempt_count, "attempt_count");
        push_patch_field!(input.last_error, "last_error", JsonDict);
        push_patch_field!(input.ack_summary, "ack_summary", JsonDict);

        if !has_updates {
            let existing = Self::find_by_id(executor, id).await?;
            return Ok(existing.filter(|item| {
                allowed_statuses.is_none_or(|statuses| statuses.contains(&item.status))
            }));
        }

        query.push(", updated = NOW() WHERE id = ").push_bind(id);
        if let Some(statuses) = allowed_statuses {
            if !statuses.is_empty() {
                query
                    .push(" AND status = ANY(")
                    .push_bind(statuses.to_vec())
                    .push("::work_queue_item_status_enum[])");
            }
        }
        query
            .push(" RETURNING ")
            .push(WORK_QUEUE_ITEM_SELECT_COLUMNS);

        query
            .build_query_as::<WorkQueueItem>()
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn enqueue<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create(executor, input).await
    }

    pub async fn enqueue_pinned<'e, E>(
        executor: E,
        input: CreateWorkQueueItemInput,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
    ) -> Result<WorkQueueItem>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot(executor, input, Some(snapshot)).await
    }

    pub async fn search<'e, E>(
        db: E,
        filters: &WorkQueueItemSearchFilters,
    ) -> Result<WorkQueueItemSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let (mut qb, mut count_qb) = Self::search_queries(filters);
        let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;
        let rows = qb.build_query_as::<WorkQueueItem>().fetch_all(db).await?;
        Ok(WorkQueueItemSearchResult {
            rows,
            total: total.max(0) as u64,
        })
    }

    pub async fn search_with_conn(
        connection: &mut PgConnection,
        filters: &WorkQueueItemSearchFilters,
    ) -> Result<WorkQueueItemSearchResult> {
        let (mut qb, mut count_qb) = Self::search_queries(filters);
        let total: i64 = count_qb
            .build_query_scalar()
            .fetch_one(&mut *connection)
            .await?;
        let rows = qb
            .build_query_as::<WorkQueueItem>()
            .fetch_all(&mut *connection)
            .await?;
        Ok(WorkQueueItemSearchResult {
            rows,
            total: total.max(0) as u64,
        })
    }

    fn search_queries(
        filters: &WorkQueueItemSearchFilters,
    ) -> (QueryBuilder<'_, Postgres>, QueryBuilder<'_, Postgres>) {
        let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
            "SELECT {} FROM work_queue_item",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        ));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT COUNT(*) FROM work_queue_item");
        let mut has_where = false;

        macro_rules! push_condition {
            ($sql:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($sql).push_bind($value.clone());
                count_qb.push($sql).push_bind($value);
            }};
        }

        if let Some(queue) = filters.queue {
            push_condition!("queue = ", queue);
        }
        if let Some(ref queue_ref) = filters.queue_ref {
            push_condition!("queue_ref = ", queue_ref.clone());
        }
        if let Some(ref item_key) = filters.item_key {
            push_condition!("item_key = ", item_key.clone());
        }
        if let Some(ref statuses) = filters.statuses {
            if !statuses.is_empty() {
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push("status = ANY(")
                    .push_bind(statuses.clone())
                    .push(")");
                count_qb
                    .push("status = ANY(")
                    .push_bind(statuses.clone())
                    .push(")");
            }
        }
        if let Some(ref enqueue_source) = filters.enqueue_source {
            push_condition!("enqueue_source = ", enqueue_source.clone());
        }
        if let Some(requested_by_identity) = filters.requested_by_identity {
            push_condition!("requested_by_identity = ", requested_by_identity);
        }
        if let Some(requested_by_execution) = filters.requested_by_execution {
            push_condition!("requested_by_execution = ", requested_by_execution);
        }
        if let Some(requested_by_enforcement) = filters.requested_by_enforcement {
            push_condition!("requested_by_enforcement = ", requested_by_enforcement);
        }
        if let Some(leased_execution) = filters.leased_execution {
            push_condition!("leased_execution = ", leased_execution);
        }
        if let Some(lease_token) = filters.lease_token {
            push_condition!("lease_token = ", lease_token);
        }
        if filters.only_expired_leases {
            let now = filters.now.unwrap_or_else(Utc::now);
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            qb.push("status = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ")
                .push_bind(now);
            count_qb
                .push("status = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ")
                .push_bind(now);
        }

        let _ = has_where;

        qb.push(" ORDER BY priority DESC, created ASC, id ASC LIMIT ")
            .push_bind(filters.limit as i64)
            .push(" OFFSET ")
            .push_bind(filters.offset as i64);

        (qb, count_qb)
    }

    pub async fn list_for_queue<'e, E>(executor: E, queue: Id) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item WHERE queue = $1 ORDER BY priority DESC, created ASC, id ASC",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_queue_and_id<'e, E>(
        executor: E,
        queue: Id,
        id: Id,
    ) -> Result<Option<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item WHERE queue = $1 AND id = $2",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_pending_by_item_key<'e, E>(
        executor: E,
        queue: Id,
        item_key: &str,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item \
             WHERE queue = $1 AND item_key = $2 AND status = ANY($3::work_queue_item_status_enum[]) \
             ORDER BY created ASC, id ASC",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        let pending = vec![WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry];
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(queue)
            .bind(item_key)
            .bind(pending)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn list_by_lease_token<'e, E>(
        executor: E,
        lease_token: Uuid,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_item WHERE lease_token = $1 ORDER BY created ASC, id ASC",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(lease_token)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_if_statuses<'e, E>(
        executor: E,
        id: Id,
        statuses: &[WorkQueueItemStatus],
    ) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let (blocked, deleted): (bool, bool) = sqlx::query_as(
            "WITH target AS ( \
                 SELECT EXISTS ( \
                     SELECT 1 FROM workflow_task_wait \
                     WHERE work_queue_item = $1 AND state = 'waiting' \
                 ) AS blocked \
             ), deleted AS ( \
                 DELETE FROM work_queue_item \
                 WHERE id = $1 \
                   AND status = ANY($2::work_queue_item_status_enum[]) \
                   AND NOT (SELECT blocked FROM target) \
                 RETURNING 1 \
             ) \
             SELECT target.blocked, EXISTS (SELECT 1 FROM deleted) AS deleted FROM target",
        )
        .bind(id)
        .bind(statuses)
        .fetch_one(executor)
        .await
        .map_err(|error| map_active_wait_delete_error(error, "work queue item", id))?;
        if blocked {
            return Err(Error::invalid_state(format!(
                "work queue item {id} is targeted by an active workflow wait"
            )));
        }
        Ok(deleted)
    }

    pub async fn update_if_statuses<'e, E>(
        executor: E,
        id: Id,
        statuses: &[WorkQueueItemStatus],
        input: UpdateWorkQueueItemInput,
    ) -> Result<Option<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let allowed_statuses = if statuses.is_empty() {
            None
        } else {
            Some(statuses)
        };
        Self::update_internal(executor, id, allowed_statuses, input).await
    }

    pub async fn pin_bulk_executable(
        connection: &mut PgConnection,
        item: &WorkQueueItem,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
        action_params: &JsonDict,
        api_delivery: bool,
    ) -> Result<WorkQueueItem> {
        let body = serde_json::to_value(snapshot)?;
        sqlx::query(
            "INSERT INTO work_queue_item_bulk_executable
                (item, pack_release, executable_snapshot, action_params, api_delivery)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(item.id)
        .bind(snapshot.release.id)
        .bind(&body)
        .bind(action_params)
        .bind(api_delivery)
        .execute(connection)
        .await?;
        let mut item = item.clone();
        item.pack_release = Some(snapshot.release.id);
        item.pack_release_digest = Some(snapshot.release.digest.clone());
        item.executable_snapshot = Some(body);
        Ok(item)
    }

    /// A read-only account of the same candidate selection used to lease.
    pub async fn bulk_backlog_readiness(
        connection: &mut PgConnection,
        queue: &WorkQueue,
    ) -> Result<Option<WorkQueueBulkReadiness>> {
        Self::bulk_readiness(connection, queue, None).await
    }

    pub async fn manual_bulk_readiness(
        connection: &mut PgConnection,
        queue: &WorkQueue,
        through: Id,
    ) -> Result<Option<WorkQueueBulkReadiness>> {
        Self::bulk_readiness(connection, queue, Some(through)).await
    }

    async fn bulk_readiness(
        connection: &mut PgConnection,
        queue: &WorkQueue,
        manual_through: Option<Id>,
    ) -> Result<Option<WorkQueueBulkReadiness>> {
        let config: WorkQueueConfig = serde_json::from_value(queue.config.clone())?;
        let Some(dispatch) = config.dispatch else {
            return Ok(None);
        };
        let Some(bulk) = dispatch.bulk else {
            return Ok(None);
        };
        if !queue.enabled && manual_through.is_none() {
            return Ok(Some(WorkQueueBulkReadiness::Paused));
        }
        let through = if bulk.max_items_per_run.is_some() && manual_through.is_none() {
            Self::bulk_drain_limit(connection, queue.id).await?
        } else {
            None
        };
        let bypass_threshold = manual_through.or(through).is_some();
        let candidates = Self::bulk_candidates(
            connection,
            queue.id,
            queue.is_adhoc,
            dispatch.separate_requesters,
            &bulk,
            manual_through.or(through),
            bypass_threshold,
        )
        .await?;
        Ok(Some(candidates.readiness(&bulk, bypass_threshold)))
    }

    async fn bulk_drain_limit(connection: &mut PgConnection, queue: Id) -> Result<Option<Id>> {
        Ok(
            sqlx::query_scalar("SELECT through_item FROM work_queue_bulk_drain WHERE queue=$1")
                .bind(queue)
                .fetch_optional(connection)
                .await?,
        )
    }

    async fn bulk_candidates(
        connection: &mut PgConnection,
        queue: Id,
        is_adhoc: bool,
        separate_requesters: bool,
        bulk: &crate::models::WorkQueueBulkDispatchConfig,
        through: Option<Id>,
        bypass_threshold: bool,
    ) -> Result<BulkCandidates> {
        // Referencing a table requires SELECT even when a condition excludes
        // every row. Managed dispatch uses only the fixed-input binding.
        let (joins, cohort, same_cohort) = if is_adhoc {
            (
                "LEFT JOIN work_queue_item_ad_hoc_dispatch admitted ON admitted.item=item.id AND admitted.bulk",
                "admitted.template_digest AS cohort",
                "admitted.template_digest IS NOT DISTINCT FROM anchor.cohort",
            )
        } else {
            (
                "LEFT JOIN work_queue_item_configuration_input admitted ON admitted.item=item.id AND admitted.bulk",
                "jsonb_build_array(admitted.policy_revision, admitted.configuration_revision,
                    admitted.binding->'template_digest', admitted.binding->'item_schema_digest',
                    admitted.binding->'key_versions') AS cohort",
                "jsonb_build_array(admitted.policy_revision, admitted.configuration_revision,
                    admitted.binding->'template_digest', admitted.binding->'item_schema_digest',
                    admitted.binding->'key_versions') IS NOT DISTINCT FROM anchor.cohort",
            )
        };
        let sql = format!(
            "WITH pending AS MATERIALIZED (
                SELECT id FROM work_queue_item
                WHERE NOT $8 AND queue=$1 AND status IN ('queued','retry') AND ($7::BIGINT IS NULL OR id <= $7)
                ORDER BY priority DESC, created, id LIMIT ($2::BIGINT + 1)
             ), backlog AS MATERIALIZED (
                SELECT CASE WHEN $8 THEN (
                    SELECT count(*) FROM (
                        SELECT 1 FROM work_queue_item
                        WHERE queue=$1 AND status IN ('queued','retry')
                          AND ($7::BIGINT IS NULL OR id <= $7)
                        LIMIT $9
                    ) ready
                ) ELSE (SELECT count(*) FROM pending) END AS pending
             ), anchor AS MATERIALIZED (
                SELECT binding.executable_snapshot, binding.pack_release, item.historical_requester_identity,
                       {cohort}
                FROM work_queue_item item
                JOIN work_queue_item_bulk_executable binding ON binding.item=item.id
                {joins}
                WHERE item.queue=$1 AND item.status IN ('queued','retry')
                  AND (SELECT pending FROM backlog) >= $9
                  AND ($7::BIGINT IS NULL OR item.id <= $7)
                  AND ($8 OR item.id IN (SELECT id FROM pending))
                  AND binding.executable_snapshot #>> '{{executable,action,ref}}' = $3
                  AND binding.action_params=$5 AND binding.api_delivery=$6
                ORDER BY item.priority DESC, item.created, item.id LIMIT 1
             ), compatible AS MATERIALIZED (
                SELECT item.id, item.priority, item.created
                FROM work_queue_item item
                JOIN work_queue_item_bulk_executable binding ON binding.item=item.id
                {joins}
                CROSS JOIN anchor
                WHERE item.queue=$1 AND item.status IN ('queued','retry')
                  AND ($7::BIGINT IS NULL OR item.id <= $7)
                  AND ($8 OR item.id IN (SELECT id FROM pending))
                  AND (NOT $4 OR anchor.historical_requester_identity IS NOT DISTINCT FROM item.historical_requester_identity)
                  AND binding.pack_release=anchor.pack_release
                  AND binding.executable_snapshot=anchor.executable_snapshot
                  AND ({same_cohort})
                  AND binding.action_params=$5 AND binding.api_delivery=$6
                ORDER BY item.priority DESC, item.created, item.id LIMIT $2
             )
             SELECT (SELECT pending FROM backlog) AS pending,
                    ARRAY(SELECT id FROM compatible ORDER BY priority DESC, created, id) AS compatible",
        );
        Ok(sqlx::query_as(&sql)
            .bind(queue)
            .bind(i64::from(
                bulk.max_items_per_run
                    .unwrap_or(crate::models::MAX_WHOLE_BULK_BACKLOG_ITEMS),
            ))
            .bind(&bulk.action_ref)
            .bind(separate_requesters)
            .bind(sqlx::types::Json(&bulk.action_params))
            .bind(bulk.delivery == crate::models::WorkQueueBulkDelivery::Api)
            .bind(through)
            .bind(bulk.max_items_per_run.is_some())
            .bind(if bypass_threshold {
                1_i64
            } else {
                i64::from(bulk.threshold)
            })
            .fetch_one(connection)
            .await?)
    }

    /// The queue lock serializes leasing and the bounded drain's cutoff. A
    /// drain continues below the threshold for items already in its backlog.
    pub async fn lease_bulk_backlog(
        connection: &mut PgConnection,
        input: LeaseWorkQueueItemsInput,
        is_adhoc: bool,
        bulk: &crate::models::WorkQueueBulkDispatchConfig,
    ) -> Result<Vec<WorkQueueItem>> {
        Self::lease_bulk_dispatch(connection, input, is_adhoc, bulk, None).await
    }

    pub async fn lease_bulk_dispatch(
        connection: &mut PgConnection,
        input: LeaseWorkQueueItemsInput,
        is_adhoc: bool,
        bulk: &crate::models::WorkQueueBulkDispatchConfig,
        manual_through: Option<Id>,
    ) -> Result<Vec<WorkQueueItem>> {
        let bounded = bulk.max_items_per_run.is_some();
        let drain = if bounded && manual_through.is_none() {
            Self::bulk_drain_limit(connection, input.queue).await?
        } else {
            None
        };
        let start_cutoff = if bounded && manual_through.is_none() && drain.is_none() {
            Self::latest_ready_item_id(connection, input.queue).await?
        } else {
            None
        };
        let bypass_threshold = manual_through.is_some() || drain.is_some();
        let candidates = Self::bulk_candidates(
            connection,
            input.queue,
            is_adhoc,
            input.separate_requesters,
            bulk,
            manual_through.or(drain).or(start_cutoff),
            bypass_threshold,
        )
        .await?;
        if candidates.readiness(bulk, bypass_threshold) != WorkQueueBulkReadiness::Ready {
            if let Some(cutoff) = drain {
                // A member leased in another run may still return to retry.
                // Recheck ready states too, in case completion raced selection.
                sqlx::query(
                    "DELETE FROM work_queue_bulk_drain WHERE queue=$1 AND NOT EXISTS (
                        SELECT 1 FROM work_queue_item item
                        JOIN work_queue_item_bulk_executable binding ON binding.item=item.id
                        WHERE item.queue=$1 AND item.id <= $2
                          AND item.status IN ('queued','retry','leased')
                          AND binding.executable_snapshot #>> '{executable,action,ref}'=$3
                          AND binding.action_params=$4 AND binding.api_delivery=$5
                    )",
                )
                .bind(input.queue)
                .bind(cutoff)
                .bind(&bulk.action_ref)
                .bind(sqlx::types::Json(&bulk.action_params))
                .bind(bulk.delivery == crate::models::WorkQueueBulkDelivery::Api)
                .execute(connection)
                .await?;
            }
            return Ok(Vec::new());
        }
        let ids = &candidates.compatible;
        let returning_columns = WORK_QUEUE_ITEM_SELECT_COLUMNS
            .split(',')
            .map(str::trim)
            .map(|column| match column {
                "pack_release" => "bulk.pack_release AS pack_release".to_owned(),
                "pack_release_digest" => {
                    "bulk.executable_snapshot #>> '{release,digest}' AS pack_release_digest"
                        .to_owned()
                }
                "executable_snapshot" => {
                    "bulk.executable_snapshot AS executable_snapshot".to_owned()
                }
                _ => format!("item.{column}"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "WITH eligible AS MATERIALIZED (
                SELECT id FROM work_queue_item
                WHERE queue=$1 AND id=ANY($2::BIGINT[]) AND status IN ('queued','retry')
                ORDER BY id FOR UPDATE SKIP LOCKED
             ), leased AS (
                UPDATE work_queue_item item
                SET status='leased', leased_execution=NULL, lease_token=$3, lease_expires_at=$4,
                    attempt_count=item.attempt_count+1, updated=NOW()
                FROM eligible, work_queue_item_bulk_executable bulk
                WHERE item.id=eligible.id AND bulk.item=item.id
                  AND (SELECT count(*) FROM eligible)=cardinality($2::BIGINT[])
                RETURNING {returning_columns}
             )
             SELECT {WORK_QUEUE_ITEM_SELECT_COLUMNS} FROM leased ORDER BY priority DESC, created, id"
        );
        let items: Vec<WorkQueueItem> = sqlx::query_as(&sql)
            .bind(input.queue)
            .bind(ids)
            .bind(input.lease_token)
            .bind(input.lease_expires_at)
            .fetch_all(&mut *connection)
            .await?;
        if let Some(cutoff) = start_cutoff.filter(|_| !items.is_empty()) {
            sqlx::query("INSERT INTO work_queue_bulk_drain (queue,through_item) VALUES ($1,$2)")
                .bind(input.queue)
                .bind(cutoff)
                .execute(connection)
                .await?;
        }
        Ok(items)
    }

    pub async fn lease_next_batch<'e, E>(
        executor: E,
        input: LeaseWorkQueueItemsInput,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::lease_batch(executor, input, None, None).await
    }

    pub async fn lease_next_manual_batch(
        connection: &mut PgConnection,
        input: LeaseWorkQueueItemsInput,
        through_item: Id,
    ) -> Result<Vec<WorkQueueItem>> {
        Self::lease_batch(connection, input, None, Some(through_item)).await
    }

    /// Select a managed queue's next item before resolving its admitted
    /// dispatch settings. The caller holds this lock through the lease.
    pub async fn lock_next_dispatch_item(
        connection: &mut sqlx::PgConnection,
        queue: Id,
        through_item: Option<Id>,
    ) -> Result<Option<WorkQueueItem>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORK_QUEUE_ITEM_SELECT_COLUMNS} FROM work_queue_item \
             WHERE queue = $1 AND status IN ('queued', 'retry') \
               AND ($2::BIGINT IS NULL OR id <= $2) \
             ORDER BY priority DESC, created ASC, id ASC LIMIT 1 FOR UPDATE SKIP LOCKED"
        ))
        .bind(queue)
        .bind(through_item)
        .fetch_optional(connection)
        .await?)
    }

    /// Lease a managed cohort whose members fit in one recorded admission.
    pub async fn lease_batch_from_dispatch_item(
        connection: &mut sqlx::PgConnection,
        mut input: LeaseWorkQueueItemsInput,
        anchor: Id,
        through_item: Option<Id>,
    ) -> Result<Vec<WorkQueueItem>> {
        input.limit = input
            .limit
            .min(super::accepted_batch_dependency::MAX_ACCEPTED_BATCH_ITEMS as i64);
        Self::lease_batch(connection, input, Some(anchor), through_item).await
    }

    async fn lease_batch<'e, E>(
        executor: E,
        input: LeaseWorkQueueItemsInput,
        anchor: Option<Id>,
        through_item: Option<Id>,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.limit <= 0 {
            return Ok(Vec::new());
        }

        let coalescing = input
            .batch_coalescing
            .as_ref()
            .filter(|config| config.enabled);
        let coalescing_path_segments = coalescing
            .and_then(|config| config.group_by_path.as_deref())
            .map(|path| {
                path.split('.')
                    .filter(|segment| !segment.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|segments| !segments.is_empty())
            .unwrap_or_else(|| vec!["__disabled__".to_string()]);
        let coalescing_enabled = coalescing.is_some();
        let across_priorities = coalescing.is_some_and(|config| config.across_priorities);

        let returning_columns = format!(
            "item.{}",
            WORK_QUEUE_ITEM_SELECT_COLUMNS.replace(", ", ", item.")
        );
        // Managed leases already bind an anchor and its fixed inputs. The
        // ad hoc template table is only part of the ad hoc lease contract.
        let (ad_hoc_anchor, ad_hoc_match) = if anchor.is_none() {
            (
                "(SELECT template_digest FROM work_queue_item_ad_hoc_dispatch
                  WHERE item = work_queue_item.id AND NOT bulk) AS ad_hoc_template,",
                "AND (SELECT template_digest FROM work_queue_item_ad_hoc_dispatch
                      WHERE work_queue_item_ad_hoc_dispatch.item = item.id AND NOT work_queue_item_ad_hoc_dispatch.bulk)
                          IS NOT DISTINCT FROM anchor.ad_hoc_template",
            )
        } else {
            ("", "")
        };
        let query = format!(
            r#"
            WITH anchor AS (
                SELECT id,
                       priority,
                       historical_requester_identity,
                       pack_release,
                       pack_release_digest,
                       executable_snapshot,
                       {ad_hoc_anchor}
                       (SELECT jsonb_build_object('policy',fixed.policy_revision,'config',fixed.configuration_revision,
                           'template',fixed.binding->'template_digest','schema',fixed.binding->'item_schema_digest',
                           'keys',fixed.binding->'key_versions') FROM work_queue_item_configuration_input fixed WHERE fixed.item=work_queue_item.id AND NOT fixed.bulk) AS fixed_configuration,
                       payload #> $7::text[] AS group_value
                FROM work_queue_item
                WHERE queue = $1
                  AND status = ANY($2::work_queue_item_status_enum[])
                  AND ($11::BIGINT IS NULL OR id = $11)
                  AND ($12::BIGINT IS NULL OR id <= $12)
                ORDER BY priority DESC, created ASC, id ASC
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            ),
            extra_candidates_locked AS (
                SELECT item.id,
                       item.priority,
                       item.created
                FROM work_queue_item AS item
                CROSS JOIN anchor
                WHERE item.queue = $1
                  AND item.status = ANY($2::work_queue_item_status_enum[])
                  AND item.id <> anchor.id
                  AND ($12::BIGINT IS NULL OR item.id <= $12)
                  AND (NOT $10 OR item.historical_requester_identity IS NOT DISTINCT FROM anchor.historical_requester_identity)
                  AND item.pack_release IS NOT DISTINCT FROM anchor.pack_release
                  AND item.pack_release_digest IS NOT DISTINCT FROM anchor.pack_release_digest
                  AND item.executable_snapshot IS NOT DISTINCT FROM anchor.executable_snapshot
                  {ad_hoc_match}
                  AND (SELECT jsonb_build_object('policy',fixed.policy_revision,'config',fixed.configuration_revision,
                           'template',fixed.binding->'template_digest','schema',fixed.binding->'item_schema_digest',
                           'keys',fixed.binding->'key_versions') FROM work_queue_item_configuration_input fixed WHERE fixed.item=item.id AND NOT fixed.bulk)
                      IS NOT DISTINCT FROM anchor.fixed_configuration
                  AND (
                        $8 = false
                        OR anchor.group_value IS NULL
                        OR anchor.group_value = 'null'::jsonb
                        OR (
                            item.payload #> $7::text[] = anchor.group_value
                            AND ($9 OR item.priority = anchor.priority)
                        )
                  )
                ORDER BY item.priority DESC, item.created ASC, item.id ASC
                LIMIT GREATEST($3 - 1, 0)
                FOR UPDATE SKIP LOCKED
            ),
            extra_candidates AS (
                SELECT id,
                       ROW_NUMBER() OVER (ORDER BY priority DESC, created ASC, id ASC) AS sort_order
                FROM extra_candidates_locked
            ),
            candidate AS (
                SELECT id, 0 AS sort_order
                FROM anchor
                UNION ALL
                SELECT id, sort_order
                FROM extra_candidates
            ),
            updated AS (
                UPDATE work_queue_item AS item
                SET status = 'leased'::work_queue_item_status_enum,
                    leased_execution = $4,
                    lease_token = $5,
                    lease_expires_at = $6,
                    attempt_count = item.attempt_count + 1,
                    updated = NOW()
                FROM candidate
                WHERE item.id = candidate.id
                RETURNING candidate.sort_order, {}
            )
            SELECT {}
            FROM updated AS item
            ORDER BY item.sort_order ASC
            "#,
            returning_columns, WORK_QUEUE_ITEM_SELECT_COLUMNS
        );

        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(input.queue)
            .bind(input.ready_statuses)
            .bind(input.limit)
            .bind(input.leased_execution)
            .bind(input.lease_token)
            .bind(input.lease_expires_at)
            .bind(coalescing_path_segments)
            .bind(coalescing_enabled)
            .bind(across_priorities)
            .bind(input.separate_requesters)
            .bind(anchor)
            .bind(through_item)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn attach_execution_to_lease<'e, E>(
        executor: E,
        lease_token: Uuid,
        execution_id: Id,
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query(
            "UPDATE work_queue_item SET leased_execution = $2, updated = NOW() WHERE lease_token = $1 AND status = 'leased'",
        )
        .bind(lease_token)
        .bind(execution_id)
        .execute(executor)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn release_lease<'e, E>(
        executor: E,
        input: ReleaseWorkQueueLeaseInput,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "UPDATE work_queue_item \
             SET status = $2, leased_execution = $3, lease_token = NULL, lease_expires_at = NULL, \
                 last_error = $4, ack_summary = $5, updated = NOW() \
             WHERE lease_token = $1 AND status = 'leased' \
             RETURNING {}",
            WORK_QUEUE_ITEM_SELECT_COLUMNS
        );

        sqlx::query_as::<_, WorkQueueItem>(&query)
            .bind(input.lease_token)
            .bind(input.new_status)
            .bind(input.leased_execution)
            .bind(&input.last_error)
            .bind(&input.ack_summary)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn reclaim_expired_leases<'e, E>(
        executor: E,
        now: DateTime<Utc>,
        queue: Option<Id>,
        reset_status: WorkQueueItemStatus,
    ) -> Result<Vec<WorkQueueItem>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("UPDATE work_queue_item SET status = ");
        qb.push_bind(reset_status)
            .push(", leased_execution = NULL, lease_token = NULL, lease_expires_at = NULL, updated = NOW() WHERE status = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ")
            .push_bind(now);
        if let Some(queue) = queue {
            qb.push(" AND queue = ").push_bind(queue);
        }
        qb.push(" RETURNING ").push(WORK_QUEUE_ITEM_SELECT_COLUMNS);

        qb.build_query_as::<WorkQueueItem>()
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

fn map_active_wait_delete_error(error: sqlx::Error, entity: &str, id: Id) -> Error {
    if error
        .as_database_error()
        .and_then(|database_error| database_error.constraint())
        == Some("workflow_task_wait_active_work_queue_item_fkey")
    {
        return Error::invalid_state(format!(
            "{entity} {id} is targeted by an active workflow wait"
        ));
    }
    error.into()
}

// ============================================================================
// WorkQueueDispatchRepository
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct WorkQueueDispatchSearchFilters {
    pub queue: Option<Id>,
    pub queue_ref: Option<String>,
    pub execution: Option<Id>,
    pub statuses: Option<Vec<WorkQueueDispatchStatus>>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug)]
pub struct WorkQueueDispatchSearchResult {
    pub rows: Vec<WorkQueueDispatch>,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct CreateWorkQueueDispatchInput {
    pub id: Option<Id>,
    pub queue: Id,
    pub queue_ref: String,
    pub execution: Id,
    pub status: WorkQueueDispatchStatus,
    pub leased_item_count: i32,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateWorkQueueDispatchInput {
    pub status: Option<WorkQueueDispatchStatus>,
    pub leased_item_count: Option<i32>,
}

pub struct WorkQueueDispatchRepository;

impl Repository for WorkQueueDispatchRepository {
    type Entity = WorkQueueDispatch;

    fn table_name() -> &'static str {
        "work_queue_dispatch"
    }
}

#[async_trait::async_trait]
impl FindById for WorkQueueDispatchRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_dispatch WHERE id = $1",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl List for WorkQueueDispatchRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_dispatch ORDER BY created DESC LIMIT 1000",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Create for WorkQueueDispatchRepository {
    type CreateInput = CreateWorkQueueDispatchInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = if input.id.is_some() {
            format!(
                "INSERT INTO work_queue_dispatch (id, queue, queue_ref, execution, status, leased_item_count) \
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING {}",
                WORK_QUEUE_DISPATCH_SELECT_COLUMNS
            )
        } else {
            format!(
                "INSERT INTO work_queue_dispatch (queue, queue_ref, execution, status, leased_item_count) \
                 VALUES ($1, $2, $3, $4, $5) RETURNING {}",
                WORK_QUEUE_DISPATCH_SELECT_COLUMNS
            )
        };

        let mut query = sqlx::query_as::<_, WorkQueueDispatch>(&query);
        if let Some(id) = input.id {
            query = query.bind(id);
        }
        query
            .bind(input.queue)
            .bind(&input.queue_ref)
            .bind(input.execution)
            .bind(input.status)
            .bind(input.leased_item_count)
            .fetch_one(executor)
            .await
            .map_err(|e| {
                if let sqlx::Error::Database(ref db_err) = e {
                    if db_err.is_unique_violation() {
                        return Error::already_exists(
                            "WorkQueueDispatch",
                            "execution",
                            input.execution.to_string(),
                        );
                    }
                }
                e.into()
            })
    }
}

#[async_trait::async_trait]
impl Update for WorkQueueDispatchRepository {
    type UpdateInput = UpdateWorkQueueDispatchInput;

    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut query = QueryBuilder::new("UPDATE work_queue_dispatch SET ");
        let mut has_updates = false;

        if let Some(status) = input.status {
            query.push("status = ").push_bind(status);
            has_updates = true;
        }
        if let Some(leased_item_count) = input.leased_item_count {
            if has_updates {
                query.push(", ");
            }
            query
                .push("leased_item_count = ")
                .push_bind(leased_item_count);
            has_updates = true;
        }

        if !has_updates {
            return Self::get_by_id(executor, id).await;
        }

        query.push(", updated = NOW() WHERE id = ").push_bind(id);
        query
            .push(" RETURNING ")
            .push(WORK_QUEUE_DISPATCH_SELECT_COLUMNS);

        query
            .build_query_as::<WorkQueueDispatch>()
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Delete for WorkQueueDispatchRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query("DELETE FROM work_queue_dispatch WHERE id = $1")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

impl WorkQueueDispatchRepository {
    /// A completion or transfer has locked its queue items before this read.
    pub async fn find_by_execution_for_update(
        connection: &mut sqlx::PgConnection,
        execution: Id,
    ) -> Result<Option<WorkQueueDispatch>> {
        let query = format!("SELECT {WORK_QUEUE_DISPATCH_SELECT_COLUMNS} FROM work_queue_dispatch WHERE execution=$1 FOR UPDATE");
        Ok(sqlx::query_as(&query)
            .bind(execution)
            .fetch_optional(connection)
            .await?)
    }

    /// Broker acknowledgement and lease recovery can race a fast completion.
    /// Only the caller that advances the lease owns the dispatched transition.
    pub async fn mark_dispatched_if_leased<'e, E>(executor: E, id: Id) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let result = sqlx::query(
            "UPDATE work_queue_dispatch SET status='dispatched', updated=NOW() \
             WHERE id=$1 AND status='leased'",
        )
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Observe active dispatches without fetching rows that the poller discards.
    /// This is an unlocked count; the dispatcher's admission and lease recovery
    /// protocol remains the caller's responsibility.
    pub async fn count_active_for_queue<'e, E>(executor: E, queue: Id) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let active = vec![
            WorkQueueDispatchStatus::Leased,
            WorkQueueDispatchStatus::Dispatched,
        ];
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM work_queue_dispatch \
             WHERE queue = $1 AND status = ANY($2::work_queue_dispatch_status_enum[])",
        )
        .bind(queue)
        .bind(active)
        .fetch_one(executor)
        .await?;
        Ok(count.max(0) as u64)
    }

    pub async fn list_by_executions<'e, E>(
        executor: E,
        execution_ids: &[Id],
    ) -> Result<Vec<WorkQueueDispatch>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if execution_ids.is_empty() {
            return Ok(Vec::new());
        }

        let query = format!(
            "SELECT {} FROM work_queue_dispatch \
             WHERE execution = ANY($1) \
             ORDER BY created ASC, id ASC",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .bind(execution_ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_execution<'e, E>(
        executor: E,
        execution: Id,
    ) -> Result<Option<WorkQueueDispatch>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM work_queue_dispatch WHERE execution = $1",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .bind(execution)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn list_active<'e, E>(executor: E) -> Result<Vec<WorkQueueDispatch>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let active = vec![
            WorkQueueDispatchStatus::Leased,
            WorkQueueDispatchStatus::Dispatched,
        ];
        let query = format!(
            "SELECT {} FROM work_queue_dispatch WHERE status = ANY($1::work_queue_dispatch_status_enum[]) ORDER BY created ASC",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .bind(active)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn latest_terminal_for_queue<'e, E>(
        executor: E,
        queue: Id,
    ) -> Result<Option<WorkQueueDispatch>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let terminal = vec![
            WorkQueueDispatchStatus::Completed,
            WorkQueueDispatchStatus::Failed,
            WorkQueueDispatchStatus::Released,
            WorkQueueDispatchStatus::Cancelled,
        ];
        let query = format!(
            "SELECT {} FROM work_queue_dispatch \
             WHERE queue = $1 AND status = ANY($2::work_queue_dispatch_status_enum[]) \
             ORDER BY updated DESC LIMIT 1",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        );
        sqlx::query_as::<_, WorkQueueDispatch>(&query)
            .bind(queue)
            .bind(terminal)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn search<'e, E>(
        db: E,
        filters: &WorkQueueDispatchSearchFilters,
    ) -> Result<WorkQueueDispatchSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
            "SELECT {} FROM work_queue_dispatch",
            WORK_QUEUE_DISPATCH_SELECT_COLUMNS
        ));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT COUNT(*) FROM work_queue_dispatch");
        let mut has_where = false;

        macro_rules! push_condition {
            ($sql:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($sql).push_bind($value.clone());
                count_qb.push($sql).push_bind($value);
            }};
        }

        if let Some(queue) = filters.queue {
            push_condition!("queue = ", queue);
        }
        if let Some(ref queue_ref) = filters.queue_ref {
            push_condition!("queue_ref = ", queue_ref.clone());
        }
        if let Some(execution) = filters.execution {
            push_condition!("execution = ", execution);
        }
        if let Some(ref statuses) = filters.statuses {
            if !statuses.is_empty() {
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push("status = ANY(")
                    .push_bind(statuses.clone())
                    .push(")");
                count_qb
                    .push("status = ANY(")
                    .push_bind(statuses.clone())
                    .push(")");
            }
        }

        let _ = has_where;

        let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;

        qb.push(" ORDER BY created DESC LIMIT ")
            .push_bind(filters.limit as i64)
            .push(" OFFSET ")
            .push_bind(filters.offset as i64);

        let rows = qb
            .build_query_as::<WorkQueueDispatch>()
            .fetch_all(db)
            .await?;

        Ok(WorkQueueDispatchSearchResult {
            rows,
            total: total.max(0) as u64,
        })
    }
}
