//! Attach an admitted nested continuation to its normally admitted child.
use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NestedRecoveryStart {
    source_execution: Id,
    source_workflow: Option<Id>,
    owner: Id,
    pub config: Option<Value>,
    pub permission_set_refs: Vec<String>,
    pub binding: ActionSchemaBinding,
    release_ids: Vec<Id>,
    edge: Value,
    pub(super) tasks: Vec<RecoveryTask>,
    pub(super) uncertain: Vec<RecoveryAttempt>,
}

impl NestedRecoveryStart {
    pub(super) fn from_candidate(
        proof: &RecoveryCandidate,
    ) -> std::result::Result<Self, RecoveryProofError> {
        let (reused_tasks, reused_attempts): (Vec<&str>, Vec<Id>) = proof
            .tasks
            .iter()
            .filter_map(|task| task.reused_execution_id.map(|id| (task.task.as_str(), id)))
            .unzip();
        let release_ids = std::iter::once(proof.snapshot.release.id)
            .chain(proof.tasks.iter().map(|task| task.release_id))
            .chain(
                proof
                    .nested_starts
                    .values()
                    .flat_map(|start| start.release_ids.iter().copied()),
            )
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok(Self {
            source_execution: proof.source.id,
            source_workflow: proof.workflow,
            owner: proof
                .owner()
                .ok_or(RecoveryUnavailable::AuthorityUnavailable)?,
            config: proof.source.config.clone(),
            permission_set_refs: proof.source.permission_set_refs.clone(),
            binding: proof.binding.clone(),
            release_ids,
            edge: json!({
                "selected_task": proof.selected,
                "selected_attempt": proof.selected_attempt,
                "reused_tasks": reused_tasks,
                "reused_attempts": reused_attempts,
                "acknowledged_attempts": proof.required_acknowledgements(),
                "prefix_results": proof.prefix_results,
                "prefix_variables": proof.prefix_variables,
                "prefix_inquiry": proof.prefix_inquiry,
                "prefix_transition_results": proof.prefix_transition_results,
                "startup_predecessor": proof.startup_predecessor,
                "additional_start_tasks": proof.additional_start_tasks,
                "startup_items": proof.startup_items,
                "reused_items": proof.reused_items,
                "reused_transition_attempts": proof.reused_transition_attempts(),
                "nested_starts": proof.nested_starts,
            }),
            tasks: proof.preview_tasks(),
            uncertain: proof.preview_uncertainty(),
        })
    }
}

impl WorkflowRecoveryRepository {
    pub async fn attach_nested_start(
        conn: &mut PgConnection,
        parent: Id,
        task: &str,
        child: Id,
        start: &NestedRecoveryStart,
    ) -> Result<()> {
        let unavailable =
            || Error::PermissionDenied("Nested recovery inputs or authority changed".into());
        let child = ExecutionRepository::find_by_id_for_update(conn, child)
            .await?
            .ok_or_else(unavailable)?;
        if child.status != ExecutionStatus::Requested
            || child.parent != Some(parent)
            || child.executor != Some(start.owner)
            || child.workflow_task.as_ref().is_none_or(|meta| {
                meta.task_name != task || meta.task_index.is_some() || meta.retry_count != 0
            })
            || !is_nested_workflow(&child)
            || child.config != start.config
            || child.permission_set_refs != start.permission_set_refs
            || contains_secrets(conn, child.id, ENTITY_EXECUTION_CONFIG).await?
        {
            return Err(unavailable());
        }
        let binding = SchemaContractRepository::find(conn, BindingOwner::Execution, child.id)
            .await?
            .ok_or_else(unavailable)?;
        if binding != start.binding {
            return Err(unavailable());
        }
        DelegatedExecutionRepository::validate_child(conn, parent, child.id).await?;

        // Retain source presence through publication of the lineage row. The
        // saved public context can start even when the historical row expired.
        let source_retained =
            sqlx::query_scalar::<_, Id>("SELECT id FROM execution WHERE id=$1 FOR SHARE")
                .bind(start.source_execution)
                .fetch_optional(&mut *conn)
                .await?
                .is_some();
        let inserted = sqlx::query(
            "INSERT INTO workflow_recovery
                (source_execution, source_workflow, execution, actor, owner, idempotency_key,
                 request_digest, source_retained, selected_task, selected_attempt, reused_tasks,
                 reused_attempts, acknowledged_attempts, prefix_results, prefix_variables,
                 prefix_inquiry, prefix_transition_results, startup_predecessor,
                 additional_start_tasks, startup_items, reused_items, reused_transition_attempts,
                 nested_starts)
             SELECT $1,$2,$3,r.actor,r.owner,gen_random_uuid(),r.request_digest,$4,
                    p.selected_task,p.selected_attempt,p.reused_tasks,p.reused_attempts,
                    p.acknowledged_attempts,p.prefix_results,p.prefix_variables,p.prefix_inquiry,
                    p.prefix_transition_results,p.startup_predecessor,p.additional_start_tasks,
                    p.startup_items,p.reused_items,p.reused_transition_attempts,p.nested_starts
             FROM workflow_recovery r
             CROSS JOIN LATERAL jsonb_populate_record(NULL::workflow_recovery, $5) p
             WHERE r.execution=$6 AND r.recovery_retained AND r.owner=$7
               AND r.nested_starts->($8::text)=$9",
        )
        .bind(start.source_execution)
        .bind(start.source_workflow)
        .bind(child.id)
        .bind(source_retained)
        .bind(&start.edge)
        .bind(parent)
        .bind(start.owner)
        .bind(task)
        .bind(sqlx::types::Json(start))
        .execute(conn)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(unavailable());
        }
        Ok(())
    }
}
