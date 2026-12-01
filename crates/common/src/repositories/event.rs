//! Event and Enforcement repository for database operations
//!
//! This module provides CRUD operations and queries for Event and Enforcement entities.
//! Note: Events are immutable time-series data — there is no Update impl for EventRepository.

use chrono::{DateTime, Utc};
use std::collections::HashMap;

use crate::models::{
    enums::{ActionReferenceVisibility, EnforcementCondition, EnforcementStatus},
    event::*,
    Id, JsonDict,
};
use crate::trace_tag::default_event_trace_tag;
use crate::{Error, Result};
use sqlx::{Executor, PgConnection, Postgres, QueryBuilder, Row};

use super::{ref_filter_like_pattern, Create, Delete, FindById, List, Repository, Update};

// ============================================================================
// Event Search
// ============================================================================

/// Filters for [`EventRepository::search`].
///
/// All fields are optional. When set, the corresponding WHERE clause is added.
/// Pagination is always applied.
#[derive(Debug, Clone)]
pub struct EventSearchFilters {
    pub id: Option<Id>,
    pub trigger: Option<Id>,
    pub trigger_ref: Option<String>,
    pub source: Option<Id>,
    pub rule_ref: Option<String>,
    pub trace_tag: Option<String>,
    pub visibility: Option<EventVisibilityFilter>,
    pub include_total: bool,
    pub limit: u32,
    pub offset: u32,
}

impl Default for EventSearchFilters {
    fn default() -> Self {
        Self {
            id: None,
            trigger: None,
            trigger_ref: None,
            source: None,
            rule_ref: None,
            trace_tag: None,
            visibility: None,
            include_total: true,
            limit: 0,
            offset: 0,
        }
    }
}

/// Result of [`EventRepository::search`].
#[derive(Debug)]
pub struct EventSearchResult {
    pub rows: Vec<Event>,
    pub total: Option<u64>,
    pub has_next: bool,
}

// ============================================================================
// Enforcement Search
// ============================================================================

/// Filters for [`EnforcementRepository::search`].
///
/// All fields are optional and combinable. Pagination is always applied.
#[derive(Debug, Clone)]
pub struct EnforcementSearchFilters {
    pub id: Option<Id>,
    pub rule: Option<Id>,
    pub event: Option<Id>,
    pub status: Option<EnforcementStatus>,
    pub trigger_ref: Option<String>,
    pub rule_ref: Option<String>,
    pub trace_tag: Option<String>,
    pub visibility: Option<EnforcementVisibilityFilter>,
    pub include_total: bool,
    pub limit: u32,
    pub offset: u32,
}

impl Default for EnforcementSearchFilters {
    fn default() -> Self {
        Self {
            id: None,
            rule: None,
            event: None,
            status: None,
            trigger_ref: None,
            rule_ref: None,
            trace_tag: None,
            visibility: None,
            include_total: true,
            limit: 0,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VisibilityGrantFilter {
    pub managing_pack_id: Option<Id>,
    pub ids: Vec<Id>,
    pub refs: Vec<String>,
    pub pack_refs: Vec<String>,
}

#[cfg(test)]
mod structural_visibility_tests {
    use super::*;

    #[test]
    fn structural_visibility_sql_conjoins_ownership_and_each_selector() {
        let scope = VisibilityReadScope {
            grants: vec![VisibilityGrantFilter {
                managing_pack_id: Some(17),
                ids: vec![8],
                refs: vec!["local.one".into()],
                pack_refs: vec!["local".into()],
            }],
            ..Default::default()
        };
        let mut query = QueryBuilder::new("");
        push_visibility_scope_predicate(
            &mut query,
            &scope,
            "r.id",
            "r.ref",
            "r.pack_ref",
            &super::super::iam_ownership::component_pack("r"),
            None,
        );
        let sql = query.sql();
        assert!(sql.contains("r.management_origin = 'pack'"));
        assert!(
            sql.contains("= $1 AND r.id = ANY($2) AND r.ref = ANY($3) AND r.pack_ref = ANY($4)")
        );
        assert!(!sql.contains(" OR "));
    }
}

#[derive(Debug, Clone, Default)]
pub struct VisibilityReadScope {
    pub unconstrained: bool,
    pub include_public: bool,
    pub grants: Vec<VisibilityGrantFilter>,
}

#[derive(Debug, Clone, Default)]
pub struct EventVisibilityFilter {
    /// When present, direct event selectors must also match the derived-visible row.
    pub event_scope: Option<VisibilityReadScope>,
    pub rule_scope: VisibilityReadScope,
    pub trigger_scope: VisibilityReadScope,
}

#[derive(Debug, Clone, Default)]
pub struct EnforcementVisibilityFilter {
    /// When present, direct enforcement selectors must also match the rule-visible row.
    pub enforcement_scope: Option<VisibilityReadScope>,
    pub rule_scope: VisibilityReadScope,
}

/// Result of [`EnforcementRepository::search`].
#[derive(Debug)]
pub struct EnforcementSearchResult {
    pub rows: Vec<Enforcement>,
    pub total: Option<u64>,
    pub has_next: bool,
}

#[derive(Debug, Clone)]
pub struct EnforcementCreateOrGetResult {
    pub enforcement: Enforcement,
    pub created: bool,
}

pub(crate) fn push_visibility_scope_predicate(
    qb: &mut QueryBuilder<'_, Postgres>,
    scope: &VisibilityReadScope,
    id_expr: &str,
    ref_expr: &str,
    pack_expr: &str,
    managing_pack_expr: &str,
    visibility_expr: Option<&str>,
) {
    if scope.unconstrained {
        qb.push("TRUE");
        return;
    }
    if scope.grants.is_empty() && !(scope.include_public && visibility_expr.is_some()) {
        qb.push("FALSE");
        return;
    }

    qb.push("(");
    let mut wrote_any = false;
    if scope.include_public {
        if let Some(visibility_expr) = visibility_expr {
            qb.push(visibility_expr)
                .push(" = ")
                .push_bind(ActionReferenceVisibility::Public);
            wrote_any = true;
        }
    }
    for (idx, grant) in scope.grants.iter().enumerate() {
        if idx > 0 || wrote_any {
            qb.push(" OR ");
        }
        qb.push("(");
        let mut has_clause = false;

        if let Some(pack) = grant.managing_pack_id {
            qb.push(managing_pack_expr).push(" = ").push_bind(pack);
            has_clause = true;
        }

        if !grant.ids.is_empty() {
            if has_clause {
                qb.push(" AND ");
            }
            qb.push(id_expr)
                .push(" = ANY(")
                .push_bind(grant.ids.clone())
                .push(")");
            has_clause = true;
        }
        if !grant.refs.is_empty() {
            if has_clause {
                qb.push(" AND ");
            }
            qb.push(ref_expr)
                .push(" = ANY(")
                .push_bind(grant.refs.clone())
                .push(")");
            has_clause = true;
        }
        if !grant.pack_refs.is_empty() {
            if has_clause {
                qb.push(" AND ");
            }
            qb.push(pack_expr)
                .push(" = ANY(")
                .push_bind(grant.pack_refs.clone())
                .push(")");
            has_clause = true;
        }

        if !has_clause {
            qb.push("FALSE");
        }

        qb.push(")");
    }
    qb.push(")");
}

fn push_event_visibility_predicate(
    qb: &mut QueryBuilder<'_, Postgres>,
    visibility: &EventVisibilityFilter,
) {
    if let Some(scope) = &visibility.event_scope {
        push_visibility_scope_predicate(
            qb,
            scope,
            "event.id",
            "event.trigger_ref",
            "(SELECT t.pack_ref FROM trigger t WHERE t.id = event.trigger AND t.ref = event.trigger_ref)",
            &format!(
                "(SELECT {} FROM trigger t WHERE t.id = event.trigger AND t.ref = event.trigger_ref)",
                super::iam_ownership::component_pack("t")
            ),
            None,
        );
        qb.push(" AND ");
    }
    // Legacy ID-only links are ambiguous if more than one partition row
    // survives. Qualified links always refer to the exact event timestamp.
    qb.push("NOT (EXISTS(SELECT 1 FROM enforcement ea WHERE ea.event=event.id AND ea.event_created IS NULL) \
        AND (SELECT count(*) FROM (SELECT 1 FROM event twin WHERE twin.id=event.id LIMIT 2) twins)>1) AND ");
    let enforcement_link =
        "ea.event = event.id AND (ea.event_created IS NULL OR ea.event_created = event.created)";
    qb.push("(")
        .push("EXISTS (")
        .push("SELECT 1 FROM enforcement ea ")
        .push("JOIN rule r ON r.id = ea.rule ")
        .push("WHERE ")
        .push(enforcement_link)
        .push(" AND ");
    push_visibility_scope_predicate(
        qb,
        &visibility.rule_scope,
        "r.id",
        "r.ref",
        "r.pack_ref",
        &super::iam_ownership::component_pack("r"),
        None,
    );
    qb.push(")")
        .push(" OR (")
        .push("NOT EXISTS (SELECT 1 FROM enforcement ea WHERE ")
        .push(enforcement_link)
        .push(") ")
        .push("AND EXISTS (")
        .push("SELECT 1 FROM trigger t ")
        .push("WHERE t.id = event.trigger AND ");
    push_visibility_scope_predicate(
        qb,
        &visibility.trigger_scope,
        "t.id",
        "t.ref",
        "t.pack_ref",
        &super::iam_ownership::component_pack("t"),
        Some("t.reference_visibility"),
    );
    qb.push(")").push(")").push(")");
}

fn push_enforcement_visibility_predicate(
    qb: &mut QueryBuilder<'_, Postgres>,
    visibility: &EnforcementVisibilityFilter,
) {
    if let Some(scope) = &visibility.enforcement_scope {
        push_visibility_scope_predicate(
            qb,
            scope,
            "enforcement.id",
            "enforcement.rule_ref",
            "(SELECT r.pack_ref FROM rule r WHERE r.id = enforcement.rule AND r.ref = enforcement.rule_ref)",
            &format!(
                "(SELECT {} FROM rule r WHERE r.id = enforcement.rule AND r.ref = enforcement.rule_ref)",
                super::iam_ownership::component_pack("r")
            ),
            None,
        );
        qb.push(" AND ");
    }
    qb.push("EXISTS (")
        .push("SELECT 1 FROM rule r ")
        .push("WHERE r.id = enforcement.rule AND ");
    push_visibility_scope_predicate(
        qb,
        &visibility.rule_scope,
        "r.id",
        "r.ref",
        "r.pack_ref",
        &super::iam_ownership::component_pack("r"),
        None,
    );
    qb.push(")");
}

/// Repository for Event operations
pub struct EventRepository;

impl Repository for EventRepository {
    type Entity = Event;

    fn table_name() -> &'static str {
        "event"
    }
}

/// Input for creating a new event
#[derive(Debug, Clone)]
pub struct CreateEventInput {
    pub trigger: Option<Id>,
    pub trigger_ref: String,
    pub config: Option<JsonDict>,
    pub payload: Option<JsonDict>,
    pub trace_tag: Option<String>,
    pub source: Option<Id>,
    pub source_ref: Option<String>,
    pub rule: Option<Id>,
    pub rule_ref: Option<String>,
}

#[async_trait::async_trait]
impl FindById for EventRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut events = sqlx::query_as::<_, Event>(
            r#"
            SELECT id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref,
                   rule, rule_ref, created
            FROM event
            WHERE id = $1
            LIMIT 2
            "#,
        )
        .bind(id)
        .fetch_all(executor)
        .await?;
        if events.len() > 1 {
            return Err(crate::Error::PermissionDenied(
                "Event ID requires its created identity".into(),
            ));
        }
        Ok(events.pop())
    }
}

#[async_trait::async_trait]
impl List for EventRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let events = sqlx::query_as::<_, Event>(
            r#"
            SELECT id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref,
                   rule, rule_ref, created
            FROM event
            ORDER BY created DESC
            LIMIT 1000
            "#,
        )
        .fetch_all(executor)
        .await?;

        Ok(events)
    }
}

#[async_trait::async_trait]
impl Create for EventRepository {
    type CreateInput = CreateEventInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut input = input;
        if input.trace_tag.is_none() {
            input.trace_tag = Some(default_event_trace_tag(
                &input.trigger_ref,
                Utc::now().timestamp_millis(),
            )?);
        }
        let event = sqlx::query_as::<_, Event>(
            r#"
            INSERT INTO event (trigger, trigger_ref, config, payload, trace_tag, source, source_ref, rule, rule_ref)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            RETURNING id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref,
                      rule, rule_ref, created
            "#,
        )
        .bind(input.trigger)
        .bind(&input.trigger_ref)
        .bind(&input.config)
        .bind(&input.payload)
        .bind(&input.trace_tag)
        .bind(input.source)
        .bind(&input.source_ref)
        .bind(input.rule)
        .bind(&input.rule_ref)
        .fetch_one(executor)
        .await?;

        Ok(event)
    }
}

#[async_trait::async_trait]
impl Delete for EventRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let deleted = sqlx::query_scalar::<_, i64>(
            "WITH removed AS (DELETE FROM event WHERE id = $1 RETURNING id), \
              bindings AS (DELETE FROM event_schema_binding USING removed WHERE event = removed.id), \
              snapshots AS (DELETE FROM event_origin_snapshot s USING removed WHERE s.event = removed.id), \
             secrets AS (DELETE FROM execution_secret_value USING removed \
                 WHERE entity_type IN ('event_payload', 'event_config') AND entity_id = removed.id) \
             SELECT COUNT(*) FROM removed"
        )
            .bind(id)
            .fetch_one(executor)
            .await?;

        Ok(deleted > 0)
    }
}

/// ID-only provenance identity. Keep every matching physical event so callers
/// can reject ambiguous IDs across native daily and DEFAULT partitions.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EventDisclosureRow {
    pub id: Id,
    pub created: chrono::DateTime<chrono::Utc>,
    pub trigger: Option<Id>,
    pub trigger_ref: String,
}

const DISCLOSURE_SELECT: &str =
    "SELECT id, created, trigger, trigger_ref FROM event WHERE id = ANY($1) ORDER BY id, created";

impl EventRepository {
    /// Complete native partition identity. New provenance consumers must never
    /// infer created by looking up a numeric ID.
    pub async fn find_by_identity<'e, E>(
        executor: E,
        id: Id,
        created: DateTime<Utc>,
    ) -> Result<Option<Event>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as("SELECT id,trigger,trigger_ref,config,payload,trace_tag,source,source_ref,rule,rule_ref,created FROM event WHERE id = $1 AND created = $2 FOR SHARE")
            .bind(id).bind(created).fetch_optional(executor).await.map_err(Into::into)
    }
    pub async fn find_disclosure_rows<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<Vec<EventDisclosureRow>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as(DISCLOSURE_SELECT)
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Retain exact event identities when applying ordinary endpoint visibility.
    /// A visible partition twin must not authorize a different physical event.
    pub async fn visible_identities<'e, E>(
        executor: E,
        identities: &[(Id, DateTime<Utc>)],
        visibility: &EventVisibilityFilter,
    ) -> Result<Vec<(Id, DateTime<Utc>)>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if identities.len() > 256 {
            return Err(Error::validation(
                "Event visibility batch exceeds its bound",
            ));
        }
        let mut query =
            QueryBuilder::<Postgres>::new("SELECT event.id,event.created FROM event JOIN unnest(");
        query.push_bind(identities.iter().map(|(id, _)| *id).collect::<Vec<_>>())
            .push("::BIGINT[],")
            .push_bind(identities.iter().map(|(_, created)| *created).collect::<Vec<_>>())
            .push("::TIMESTAMPTZ[]) q(id,created) ON event.id=q.id AND event.created=q.created WHERE ");
        push_event_visibility_predicate(&mut query, visibility);
        query
            .build_query_as()
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn explain_disclosure_rows<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<serde_json::Value>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_scalar(&format!(
            "EXPLAIN (ANALYZE, BUFFERS, VERBOSE, FORMAT JSON) {DISCLOSURE_SELECT}"
        ))
        .bind(ids)
        .fetch_one(executor)
        .await
        .map_err(Into::into)
    }

    /// Explain the real SQLx-prepared SELECT on the same owned connection after
    /// repeated execution. Only numeric fixture IDs are interpolated for EXECUTE.
    pub async fn explain_prepared_disclosure_rows(
        connection: &mut PgConnection,
        ids: &[Id],
    ) -> Result<serde_json::Value> {
        if ids.is_empty() || ids.len() > 256 {
            return Err(crate::Error::validation(
                "Prepared event diagnostics require 1-256 fixture IDs",
            ));
        }
        let (name, generic, custom): (String, i64, i64) = sqlx::query_as(
            "SELECT name, generic_plans, custom_plans FROM pg_prepared_statements WHERE statement = $1 ORDER BY name LIMIT 1")
            .bind(DISCLOSURE_SELECT).fetch_one(&mut *connection).await?;
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(crate::Error::validation(
                "Invalid prepared event diagnostic identifier",
            ));
        }
        let ids = ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("EXPLAIN (ANALYZE, BUFFERS, VERBOSE, FORMAT JSON) EXECUTE \"{name}\"(ARRAY[{ids}]::bigint[])");
        let plan: serde_json::Value = sqlx::query_scalar(&sql)
            .persistent(false)
            .fetch_one(connection)
            .await?;
        Ok(
            serde_json::json!({"generic_plans_before_explain":generic,"custom_plans_before_explain":custom,"plan":plan}),
        )
    }
    /// Find events by trigger ID
    pub async fn find_by_trigger<'e, E>(executor: E, trigger_id: Id) -> Result<Vec<Event>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let events = sqlx::query_as::<_, Event>(
            r#"
            SELECT id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref,
                   rule, rule_ref, created
            FROM event
            WHERE trigger = $1
            ORDER BY created DESC
            LIMIT 1000
            "#,
        )
        .bind(trigger_id)
        .fetch_all(executor)
        .await?;

        Ok(events)
    }

    /// Find events by trigger ref
    pub async fn find_by_trigger_ref<'e, E>(executor: E, trigger_ref: &str) -> Result<Vec<Event>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let events = sqlx::query_as::<_, Event>(
            r#"
            SELECT id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref,
                   rule, rule_ref, created
            FROM event
            WHERE trigger_ref = $1
            ORDER BY created DESC
            LIMIT 1000
            "#,
        )
        .bind(trigger_ref)
        .fetch_all(executor)
        .await?;

        Ok(events)
    }

    /// Search events with all filters pushed into SQL.
    ///
    /// Builds a dynamic query so that every filter, pagination, and the total
    /// count are handled in the database — no in-memory filtering or slicing.
    pub async fn search<'e, E>(db: E, filters: &EventSearchFilters) -> Result<EventSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let select_cols =
            "id, trigger, trigger_ref, config, payload, trace_tag, source, source_ref, rule, rule_ref, created";

        let mut qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new(format!("SELECT {select_cols} FROM event"));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT COUNT(*) FROM event");

        let mut has_where = false;

        macro_rules! push_condition {
            ($cond_prefix:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($cond_prefix);
                qb.push_bind($value.clone());
                count_qb.push($cond_prefix);
                count_qb.push_bind($value);
            }};
        }

        macro_rules! push_like_condition {
            ($cond_prefix:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($cond_prefix);
                qb.push_bind($value.clone());
                qb.push(r" ESCAPE '\'");
                count_qb.push($cond_prefix);
                count_qb.push_bind($value);
                count_qb.push(r" ESCAPE '\'");
            }};
        }

        if let Some(event_id) = filters.id {
            push_condition!("id = ", event_id);
        }
        if let Some(trigger_id) = filters.trigger {
            push_condition!("trigger = ", trigger_id);
        }
        if let Some(ref trigger_ref) = filters.trigger_ref {
            if let Some(pattern) = ref_filter_like_pattern(trigger_ref) {
                push_like_condition!("trigger_ref LIKE ", pattern);
            } else {
                push_condition!("trigger_ref = ", trigger_ref.clone());
            }
        }
        if let Some(source_id) = filters.source {
            push_condition!("source = ", source_id);
        }
        if let Some(ref rule_ref) = filters.rule_ref {
            if let Some(pattern) = ref_filter_like_pattern(rule_ref) {
                push_like_condition!("rule_ref LIKE ", pattern);
            } else {
                push_condition!("rule_ref = ", rule_ref.clone());
            }
        }
        if let Some(trace_tag) = &filters.trace_tag {
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            let trace_exists = "(event.trace_tag = ";
            qb.push(trace_exists)
                .push_bind(trace_tag.clone())
                .push(
                    " OR EXISTS (\
                SELECT 1 FROM enforcement enf \
                JOIN execution e ON e.enforcement = enf.id \
                WHERE enf.event = event.id AND e.trace_tag = ",
                )
                .push_bind(trace_tag.clone())
                .push("))");
            count_qb
                .push(trace_exists)
                .push_bind(trace_tag.clone())
                .push(
                    " OR EXISTS (\
                SELECT 1 FROM enforcement enf \
                JOIN execution e ON e.enforcement = enf.id \
                WHERE enf.event = event.id AND e.trace_tag = ",
                )
                .push_bind(trace_tag.clone())
                .push("))");
        }
        if let Some(visibility) = &filters.visibility {
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            push_event_visibility_predicate(&mut qb, visibility);
            push_event_visibility_predicate(&mut count_qb, visibility);
        }

        // Suppress unused-assignment warning from the macro's last expansion.
        let _ = has_where;

        let total = if filters.include_total {
            let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;
            Some(total.max(0) as u64)
        } else {
            None
        };

        // Data query
        qb.push(" ORDER BY created DESC");
        qb.push(" LIMIT ");
        let query_limit = if filters.include_total {
            filters.limit
        } else {
            filters.limit.saturating_add(1)
        };
        qb.push_bind(query_limit as i64);
        qb.push(" OFFSET ");
        qb.push_bind(filters.offset as i64);

        let mut rows: Vec<Event> = qb.build_query_as().fetch_all(db).await?;
        let has_next = if let Some(total) = total {
            filters.offset as u64 + (rows.len() as u64) < total
        } else if rows.len() > filters.limit as usize {
            rows.truncate(filters.limit as usize);
            true
        } else {
            false
        };

        Ok(EventSearchResult {
            rows,
            total,
            has_next,
        })
    }

    /// Resolve one representative trace tag per event from linked executions.
    pub async fn trace_tags_by_event_ids<'e, E>(
        db: E,
        event_ids: &[Id],
    ) -> Result<HashMap<Id, String>>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = sqlx::query_as::<_, (i64, String)>(
            r#"
            SELECT picked.event_id, picked.trace_tag
            FROM (
                SELECT DISTINCT ON (enf.event)
                    enf.event AS event_id,
                    e.trace_tag
                FROM enforcement enf
                JOIN execution e ON e.enforcement = enf.id
                WHERE enf.event = ANY($1)
                  AND e.trace_tag IS NOT NULL
                ORDER BY enf.event, e.created ASC, e.id ASC
            ) picked
            "#,
        )
        .bind(event_ids)
        .fetch_all(db)
        .await?;

        Ok(rows.into_iter().collect())
    }
}

// ============================================================================
// Enforcement Repository
// ============================================================================

/// Repository for Enforcement operations
pub struct EnforcementRepository;

const ENFORCEMENT_SELECT_COLUMNS: &str = "id, rule, rule_ref, trigger_ref, pack_release, \
    pack_release_digest, executable_snapshot, config, event, status, payload, condition, \
    conditions, created, resolved_at";

impl Repository for EnforcementRepository {
    type Entity = Enforcement;

    fn table_name() -> &'static str {
        "enforcement"
    }
}

/// Input for creating a new enforcement
#[derive(Debug, Clone)]
pub struct CreateEnforcementInput {
    pub rule: Option<Id>,
    pub rule_ref: String,
    pub trigger_ref: String,
    pub config: Option<JsonDict>,
    pub event: Option<Id>,
    pub status: EnforcementStatus,
    pub payload: JsonDict,
    pub condition: EnforcementCondition,
    pub conditions: serde_json::Value,
}

/// Input for updating an enforcement
#[derive(Debug, Clone, Default)]
pub struct UpdateEnforcementInput {
    pub status: Option<EnforcementStatus>,
    pub payload: Option<JsonDict>,
    pub resolved_at: Option<DateTime<Utc>>,
}

#[async_trait::async_trait]
impl FindById for EnforcementRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcement = sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(executor)
        .await?;

        Ok(enforcement)
    }
}

#[async_trait::async_trait]
impl List for EnforcementRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcements = sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement ORDER BY created DESC LIMIT 1000"
        ))
        .fetch_all(executor)
        .await?;

        Ok(enforcements)
    }
}

#[async_trait::async_trait]
impl Create for EnforcementRepository {
    type CreateInput = CreateEnforcementInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcement = sqlx::query_as::<_, Enforcement>(
            r#"
            INSERT INTO enforcement (rule, rule_ref, trigger_ref, config, event, status,
                                     payload, condition, conditions)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            RETURNING id, rule, rule_ref, trigger_ref, pack_release, pack_release_digest,
                      executable_snapshot, config, event, status, payload, condition,
                      conditions, created, resolved_at
            "#,
        )
        .bind(input.rule)
        .bind(&input.rule_ref)
        .bind(&input.trigger_ref)
        .bind(&input.config)
        .bind(input.event)
        .bind(input.status)
        .bind(&input.payload)
        .bind(input.condition)
        .bind(&input.conditions)
        .fetch_one(executor)
        .await?;

        Ok(enforcement)
    }
}

#[async_trait::async_trait]
impl Update for EnforcementRepository {
    type UpdateInput = UpdateEnforcementInput;

    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none() && input.payload.is_none() && input.resolved_at.is_none() {
            return Self::get_by_id(executor, id).await;
        }

        Self::update_with_locator(executor, input, |query| {
            query.push(" WHERE id = ");
            query.push_bind(id);
        })
        .await
    }
}

#[async_trait::async_trait]
impl Delete for EnforcementRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query(
            r#"
            WITH deleted_enforcement AS (
                DELETE FROM enforcement
                WHERE id = $1
                RETURNING id
            ),
            deleted_enforcement_secrets AS (
                DELETE FROM execution_secret_value
                WHERE entity_type = 'enforcement_config'
                  AND entity_id IN (SELECT id FROM deleted_enforcement)
            )
            SELECT COUNT(*) AS deleted_count FROM deleted_enforcement
            "#,
        )
        .bind(id)
        .fetch_one(executor)
        .await?;
        let deleted_count: i64 = result.get("deleted_count");
        Ok(deleted_count > 0)
    }
}

impl EnforcementRepository {
    async fn update_with_locator<'e, E, F>(
        executor: E,
        input: UpdateEnforcementInput,
        where_clause: F,
    ) -> Result<Enforcement>
    where
        E: Executor<'e, Database = Postgres> + 'e,
        F: FnOnce(&mut QueryBuilder<'_, Postgres>),
    {
        let mut query = QueryBuilder::new("UPDATE enforcement SET ");
        let mut has_updates = false;

        if let Some(status) = input.status {
            query.push("status = ");
            query.push_bind(status);
            has_updates = true;
        }

        if let Some(payload) = &input.payload {
            if has_updates {
                query.push(", ");
            }
            query.push("payload = ");
            query.push_bind(payload);
            has_updates = true;
        }

        if let Some(resolved_at) = input.resolved_at {
            if has_updates {
                query.push(", ");
            }
            query.push("resolved_at = ");
            query.push_bind(resolved_at);
        }

        where_clause(&mut query);
        query.push(format!(" RETURNING {ENFORCEMENT_SELECT_COLUMNS}"));

        let enforcement = query
            .build_query_as::<Enforcement>()
            .fetch_one(executor)
            .await?;

        Ok(enforcement)
    }

    /// Update an enforcement using the loaded row's primary key.
    pub async fn update_loaded<'e, E>(
        executor: E,
        enforcement: &Enforcement,
        input: UpdateEnforcementInput,
    ) -> Result<Enforcement>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none() && input.payload.is_none() && input.resolved_at.is_none() {
            return Ok(enforcement.clone());
        }

        Self::update_with_locator(executor, input, |query| {
            query.push(" WHERE id = ");
            query.push_bind(enforcement.id);
        })
        .await
    }

    pub async fn update_loaded_if_status<'e, E>(
        executor: E,
        enforcement: &Enforcement,
        expected_status: EnforcementStatus,
        input: UpdateEnforcementInput,
    ) -> Result<Option<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none() && input.payload.is_none() && input.resolved_at.is_none() {
            return Ok(Some(enforcement.clone()));
        }

        let mut query = QueryBuilder::new("UPDATE enforcement SET ");
        let mut has_updates = false;

        if let Some(status) = input.status {
            query.push("status = ");
            query.push_bind(status);
            has_updates = true;
        }

        if let Some(payload) = &input.payload {
            if has_updates {
                query.push(", ");
            }
            query.push("payload = ");
            query.push_bind(payload);
            has_updates = true;
        }

        if let Some(resolved_at) = input.resolved_at {
            if has_updates {
                query.push(", ");
            }
            query.push("resolved_at = ");
            query.push_bind(resolved_at);
            has_updates = true;
        }

        if !has_updates {
            return Ok(Some(enforcement.clone()));
        }

        query.push(" WHERE id = ");
        query.push_bind(enforcement.id);
        query.push(" AND status = ");
        query.push_bind(expected_status);
        query.push(format!(" RETURNING {ENFORCEMENT_SELECT_COLUMNS}"));

        query
            .build_query_as::<Enforcement>()
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Find enforcements by rule ID
    pub async fn find_by_rule<'e, E>(executor: E, rule_id: Id) -> Result<Vec<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcements = sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE rule = $1 ORDER BY created DESC"
        ))
        .bind(rule_id)
        .fetch_all(executor)
        .await?;

        Ok(enforcements)
    }

    /// Find enforcements by status
    pub async fn find_by_status<'e, E>(
        executor: E,
        status: EnforcementStatus,
    ) -> Result<Vec<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcements = sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE status = $1 ORDER BY created DESC"
        ))
        .bind(status)
        .fetch_all(executor)
        .await?;

        Ok(enforcements)
    }

    /// Find enforcements by event ID
    pub async fn find_by_event<'e, E>(executor: E, event_id: Id) -> Result<Vec<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let enforcements = sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE event = $1 ORDER BY created DESC"
        ))
        .bind(event_id)
        .fetch_all(executor)
        .await?;

        Ok(enforcements)
    }

    pub async fn find_by_rule_and_event<'e, E>(
        executor: E,
        rule_id: Id,
        event_id: Id,
    ) -> Result<Option<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as::<_, Enforcement>(&format!(
            "SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE rule = $1 AND event = $2 AND event_created IS NULL LIMIT 1"
        ))
        .bind(rule_id)
        .bind(event_id)
        .fetch_optional(executor)
        .await
        .map_err(Into::into)
    }

    pub async fn create_or_get_by_rule_event(
        conn: &mut sqlx::PgConnection,
        input: CreateEnforcementInput,
    ) -> Result<EnforcementCreateOrGetResult> {
        Self::create_or_get_by_rule_event_with_snapshot(conn, input, None, None).await
    }

    pub async fn create_or_get_by_rule_event_pinned(
        conn: &mut sqlx::PgConnection,
        input: CreateEnforcementInput,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
    ) -> Result<EnforcementCreateOrGetResult> {
        Self::create_or_get_by_rule_event_with_snapshot(conn, input, Some(snapshot), None).await
    }

    pub async fn find_by_rule_and_event_identity<'e, E>(
        executor: E,
        rule: Id,
        event: Id,
        created: DateTime<Utc>,
    ) -> Result<Option<Enforcement>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Ok(sqlx::query_as(&format!("SELECT {ENFORCEMENT_SELECT_COLUMNS} FROM enforcement WHERE rule = $1 AND event = $2 AND event_created = $3"))
            .bind(rule).bind(event).bind(created).fetch_optional(executor).await?)
    }

    /// The producer supplies the actual Event row, never a timestamp guessed
    /// from an ID lookup. Dedupe keeps timestamp twins independent.
    pub async fn create_or_get_by_qualified_event_pinned(
        conn: &mut sqlx::PgConnection,
        input: CreateEnforcementInput,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
        event: &Event,
    ) -> Result<EnforcementCreateOrGetResult> {
        if input.rule.is_none()
            || input.event != Some(event.id)
            || input.trigger_ref != event.trigger_ref
        {
            return Err(crate::Error::validation(
                "Enforcement event identity mismatch",
            ));
        }
        // Keep the producer's immutable event-source snapshot as the origin
        // reference. The exact event may later be retained away independently.
        let source = super::event_origin::EventOriginRepository::source_id(
            &mut *conn,
            event.id,
            event.created,
        )
        .await?;
        if !super::event_origin::EventOriginRepository::find(&mut *conn, source)
            .await?
            .matches(event)
        {
            return Err(crate::Error::validation(
                "Enforcement event source snapshot mismatch",
            ));
        }
        Self::create_or_get_by_rule_event_with_snapshot(
            conn,
            input,
            Some(snapshot),
            Some(event.created),
        )
        .await
    }

    /// Qualified accepted sources never fall back to another row with the same
    /// ID. Only historical NULL timestamp links use the ambiguity-denying reader.
    pub async fn source_event<'e, E>(
        executor: E,
        enforcement: &Enforcement,
    ) -> Result<Option<Event>>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let Some(id) = enforcement.event else {
            return Ok(None);
        };
        let created: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT event_created FROM enforcement WHERE id = $1")
                .bind(enforcement.id)
                .fetch_one(executor)
                .await?;
        match created {
            Some(created) => EventRepository::find_by_identity(executor, id, created).await,
            None => EventRepository::find_by_id(executor, id).await,
        }
    }

    async fn create_or_get_by_rule_event_with_snapshot(
        conn: &mut sqlx::PgConnection,
        input: CreateEnforcementInput,
        snapshot: Option<&crate::models::ExecutionExecutableSnapshot>,
        event_created: Option<DateTime<Utc>>,
    ) -> Result<EnforcementCreateOrGetResult> {
        let (Some(rule_id), Some(event_id)) = (input.rule, input.event) else {
            let enforcement = if let Some(snapshot) = snapshot {
                sqlx::query_as::<_, Enforcement>(&format!(
                    "INSERT INTO enforcement (rule, rule_ref, trigger_ref, pack_release, pack_release_digest, executable_snapshot, config, event, status, payload, condition, conditions) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING {ENFORCEMENT_SELECT_COLUMNS}"
                ))
                .bind(input.rule)
                .bind(&input.rule_ref)
                .bind(&input.trigger_ref)
                .bind(snapshot.release.id)
                .bind(&snapshot.release.digest)
                .bind(sqlx::types::Json(snapshot))
                .bind(&input.config)
                .bind(input.event)
                .bind(input.status)
                .bind(&input.payload)
                .bind(input.condition)
                .bind(&input.conditions)
                .fetch_one(&mut *conn)
                .await?
            } else {
                Self::create(&mut *conn, input).await?
            };
            return Ok(EnforcementCreateOrGetResult {
                enforcement,
                created: true,
            });
        };

        let inserted = sqlx::query_as::<_, Enforcement>(
            r#"
            INSERT INTO enforcement (rule, rule_ref, trigger_ref, pack_release, pack_release_digest,
                                     executable_snapshot, config, event, status, payload, condition, conditions, event_created)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
            ON CONFLICT (rule, event, event_created) WHERE rule IS NOT NULL AND event IS NOT NULL DO NOTHING
            RETURNING id, rule, rule_ref, trigger_ref, pack_release, pack_release_digest,
                      executable_snapshot, config, event, status, payload, condition,
                      conditions, created, resolved_at
            "#,
        )
        .bind(input.rule)
        .bind(&input.rule_ref)
        .bind(&input.trigger_ref)
        .bind(snapshot.map(|value| value.release.id))
        .bind(snapshot.map(|value| value.release.digest.as_str()))
        .bind(snapshot.map(sqlx::types::Json))
        .bind(&input.config)
        .bind(input.event)
        .bind(input.status)
        .bind(&input.payload)
        .bind(input.condition)
        .bind(&input.conditions)
        .bind(event_created)
        .fetch_optional(&mut *conn)
        .await?;

        if let Some(enforcement) = inserted {
            return Ok(EnforcementCreateOrGetResult {
                enforcement,
                created: true,
            });
        }

        let enforcement = match event_created {
            Some(created) => {
                Self::find_by_rule_and_event_identity(&mut *conn, rule_id, event_id, created)
                    .await?
            }
            None => Self::find_by_rule_and_event(&mut *conn, rule_id, event_id).await?,
        }
        .ok_or_else(|| {
            anyhow::anyhow!(
                "enforcement for rule {} and event {} disappeared after dedupe conflict",
                rule_id,
                event_id
            )
        })?;

        Ok(EnforcementCreateOrGetResult {
            enforcement,
            created: false,
        })
    }

    pub async fn is_visible<'e, E>(
        executor: E,
        id: Id,
        visibility: &EnforcementVisibilityFilter,
    ) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut query = QueryBuilder::new("SELECT EXISTS (SELECT 1 FROM enforcement WHERE id = ");
        query.push_bind(id).push(" AND ");
        push_enforcement_visibility_predicate(&mut query, visibility);
        query.push(")");
        Ok(query.build_query_scalar().fetch_one(executor).await?)
    }

    /// Search enforcements with all filters pushed into SQL.
    ///
    /// All filter fields are combinable (AND). Pagination is server-side.
    pub async fn search<'e, E>(
        db: E,
        filters: &EnforcementSearchFilters,
    ) -> Result<EnforcementSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let select_cols = ENFORCEMENT_SELECT_COLUMNS;

        let mut qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new(format!("SELECT {select_cols} FROM enforcement"));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new("SELECT COUNT(*) FROM enforcement");

        let mut has_where = false;

        macro_rules! push_condition {
            ($cond_prefix:expr, $value:expr) => {{
                if !has_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                    has_where = true;
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($cond_prefix);
                qb.push_bind($value.clone());
                count_qb.push($cond_prefix);
                count_qb.push_bind($value);
            }};
        }

        if let Some(enforcement_id) = filters.id {
            push_condition!("id = ", enforcement_id);
        }
        if let Some(status) = &filters.status {
            push_condition!("status = ", *status);
        }
        if let Some(rule_id) = filters.rule {
            push_condition!("rule = ", rule_id);
        }
        if let Some(event_id) = filters.event {
            push_condition!("event = ", event_id);
        }
        if let Some(ref trigger_ref) = filters.trigger_ref {
            push_condition!("trigger_ref = ", trigger_ref.clone());
        }
        if let Some(ref rule_ref) = filters.rule_ref {
            push_condition!("rule_ref = ", rule_ref.clone());
        }
        if let Some(trace_tag) = &filters.trace_tag {
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            let trace_exists = "EXISTS (SELECT 1 FROM execution e WHERE e.enforcement = enforcement.id AND e.trace_tag = ";
            qb.push(trace_exists).push_bind(trace_tag.clone()).push(")");
            count_qb
                .push(trace_exists)
                .push_bind(trace_tag.clone())
                .push(")");
        }
        if let Some(visibility) = &filters.visibility {
            if !has_where {
                qb.push(" WHERE ");
                count_qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
                count_qb.push(" AND ");
            }
            push_enforcement_visibility_predicate(&mut qb, visibility);
            push_enforcement_visibility_predicate(&mut count_qb, visibility);
        }

        // Suppress unused-assignment warning from the macro's last expansion.
        let _ = has_where;

        let total = if filters.include_total {
            let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;
            Some(total.max(0) as u64)
        } else {
            None
        };

        // Data query
        qb.push(" ORDER BY created DESC");
        qb.push(" LIMIT ");
        let query_limit = if filters.include_total {
            filters.limit
        } else {
            filters.limit.saturating_add(1)
        };
        qb.push_bind(query_limit as i64);
        qb.push(" OFFSET ");
        qb.push_bind(filters.offset as i64);

        let mut rows: Vec<Enforcement> = qb.build_query_as().fetch_all(db).await?;
        let has_next = if let Some(total) = total {
            filters.offset as u64 + (rows.len() as u64) < total
        } else if rows.len() > filters.limit as usize {
            rows.truncate(filters.limit as usize);
            true
        } else {
            false
        };

        Ok(EnforcementSearchResult {
            rows,
            total,
            has_next,
        })
    }

    /// Resolve one representative trace tag per enforcement from linked executions.
    pub async fn trace_tags_by_enforcement_ids<'e, E>(
        db: E,
        enforcement_ids: &[Id],
    ) -> Result<HashMap<Id, String>>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        if enforcement_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = sqlx::query_as::<_, (i64, String)>(
            r#"
            SELECT picked.enforcement_id, picked.trace_tag
            FROM (
                SELECT DISTINCT ON (e.enforcement)
                    e.enforcement AS enforcement_id,
                    e.trace_tag
                FROM execution e
                WHERE e.enforcement = ANY($1)
                  AND e.trace_tag IS NOT NULL
                ORDER BY e.enforcement, e.created ASC, e.id ASC
            ) picked
            "#,
        )
        .bind(enforcement_ids)
        .fetch_all(db)
        .await?;

        Ok(rows.into_iter().collect())
    }
}
