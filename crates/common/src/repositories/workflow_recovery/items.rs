//! Public iteration membership captured before any child can launch.
use super::*;
use crate::{
    repositories::delegated_execution::ExecutionAuthoritySelection, workflow::graph::TaskNode,
};

fn public_membership(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| (1..=MAX_ATTEMPTS).contains(&items.len()))
        && redacted_paths(value).is_empty()
        && !has_artifact_handle(value)
        && check_json(value, Limits::default(), MAX_CONTEXT_BYTES).is_ok()
}

impl WorkflowRecoveryRepository {
    /// Called under the parent workflow lock after retry handling for this
    /// execution. An old delivery cannot replace a later attempt's outcome.
    pub async fn record_item_completion(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        index: i32,
        attempt: Id,
    ) -> Result<bool> {
        let inserted = sqlx::query(
            "INSERT INTO workflow_recovery_item_completion (workflow, task, task_index, attempt, status)
             SELECT d.workflow_execution, d.task_name, d.task_index, e.id, e.status
             FROM workflow_task_dispatch d JOIN execution e ON e.id=$4
             WHERE d.workflow_execution=$1 AND d.task_name=$2 AND d.task_index=$3
               AND (e.id=d.execution_id OR e.original_execution=d.execution_id)
               AND (e.workflow_task->>'workflow_execution')::BIGINT=$1
               AND e.workflow_task->>'task_name'=$2 AND (e.workflow_task->>'task_index')::INT=$3
               AND e.status IN ('completed','failed','timeout','cancelled','abandoned')
               AND (e.status NOT IN ('failed','timeout') OR e.retry_count=(e.workflow_task->>'max_retries')::INT)
               AND NOT EXISTS (SELECT 1 FROM execution retry
                   WHERE retry.original_execution=d.execution_id AND retry.retry_count>e.retry_count)
             ON CONFLICT (workflow,task,task_index) DO NOTHING",
        )
        .bind(workflow)
        .bind(task)
        .bind(index)
        .bind(attempt)
        .execute(conn)
        .await?;
        Ok(inserted.rows_affected() == 1)
    }

    pub async fn item_completion_publications(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        index: i32,
        attempt: Id,
    ) -> Result<Vec<Id>> {
        Ok(sqlx::query_scalar(
            "SELECT requested FROM workflow_recovery_item_completion
             WHERE workflow=$1 AND task=$2 AND task_index=$3 AND attempt=$4",
        )
        .bind(workflow)
        .bind(task)
        .bind(index)
        .bind(attempt)
        .fetch_optional(conn)
        .await?
        .unwrap_or_default())
    }

    pub async fn record_item_completion_publications(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        index: i32,
        attempt: Id,
        ids: &[Id],
    ) -> Result<()> {
        if !ids.is_empty() {
            sqlx::query(
                "UPDATE workflow_recovery_item_completion SET requested=$5
                 WHERE workflow=$1 AND task=$2 AND task_index=$3 AND attempt=$4",
            )
            .bind(workflow)
            .bind(task)
            .bind(index)
            .bind(attempt)
            .bind(ids)
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    pub async fn iteration_completion_summary(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        expected: usize,
    ) -> Result<Option<ExecutionStatus>> {
        let (observed, succeeded, timed_out): (i64, bool, bool) = sqlx::query_as(
            "SELECT count(*), coalesce(bool_and(status='completed'), false),
                              coalesce(bool_and(status IN ('completed','timeout')), false)
             FROM workflow_recovery_item_completion
             WHERE workflow=$1 AND task=$2",
        )
        .bind(workflow)
        .bind(task)
        .fetch_one(conn)
        .await?;
        if observed > expected as i64 {
            return Err(Error::invalid_state(
                "Iteration completion evidence is incomplete",
            ));
        }
        Ok((observed == expected as i64).then_some(if succeeded {
            ExecutionStatus::Completed
        } else if timed_out {
            ExecutionStatus::Timeout
        } else {
            ExecutionStatus::Failed
        }))
    }

    pub async fn record_iteration_outcome(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        transition_attempt: Id,
        named_attempt: Option<Id>,
        succeeded: bool,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO workflow_recovery_item_outcome (workflow, task, transition_attempt, named_attempt, succeeded)
             VALUES ($1,$2,$3,$4,$5)",
        ).bind(workflow).bind(task).bind(transition_attempt).bind(named_attempt).bind(succeeded)
            .execute(conn).await?;
        Ok(())
    }

    pub async fn reused_iteration_items(
        conn: &mut PgConnection,
        execution: Id,
        task: &str,
    ) -> Result<BTreeMap<i32, RecoveryItemResult>> {
        let items: Option<sqlx::types::Json<_>> = sqlx::query_scalar(
            "SELECT reused_items FROM workflow_recovery WHERE execution=$1 AND selected_task=$2 AND recovery_retained",
        )
        .bind(execution)
        .bind(task)
        .fetch_optional(conn)
        .await?;
        Ok(items.map(|items| items.0).unwrap_or_default())
    }

    pub async fn retained_item_membership(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
    ) -> Result<Option<Value>> {
        Ok(sqlx::query_scalar(
            "SELECT items FROM workflow_recovery_item_membership WHERE workflow=$1 AND task=$2 FOR SHARE",
        )
        .bind(workflow)
        .bind(task)
        .fetch_optional(conn)
        .await?)
    }

    pub async fn tracked_item_tasks(
        conn: &mut PgConnection,
        workflow: Id,
    ) -> Result<HashSet<String>> {
        let tasks = sqlx::query_scalar(
            "SELECT task FROM workflow_recovery_item_membership WHERE workflow=$1",
        )
        .bind(workflow)
        .fetch_all(conn)
        .await?;
        Ok(tasks.into_iter().collect())
    }

    pub async fn record_item_membership(
        conn: &mut PgConnection,
        workflow: Id,
        execution: Id,
        task: &str,
        rendered: &RenderedJson,
    ) -> Result<bool> {
        if !rendered.secret_paths.is_empty()
            || !rendered.sources.is_empty()
            || !rendered.secret_path_sources.is_empty()
            || !public_membership(&rendered.value)
        {
            return Ok(false);
        }
        let graph: Option<sqlx::types::Json<TaskGraph>> = sqlx::query_scalar(
            "SELECT w.task_graph FROM workflow_execution w
             JOIN execution_authority_selection a ON a.execution=w.execution
             WHERE w.id=$1 AND w.execution=$2 AND a.mode='delegated' AND a.explicit
               AND w.status='running'
               AND NOT ($3 = ANY(w.completed_tasks) OR $3 = ANY(w.failed_tasks))",
        )
        .bind(workflow)
        .bind(execution)
        .bind(task)
        .fetch_optional(&mut *conn)
        .await?;
        if !graph.is_some_and(|graph| {
            linear_graph_tasks_with_initial_dispatch(&graph.0, false)
                .is_some_and(|ordered| ordered.contains(&task))
        }) {
            return Ok(false);
        }
        let inserted = sqlx::query(
            "INSERT INTO workflow_recovery_item_membership (workflow, task, items)
             VALUES ($1,$2,$3) ON CONFLICT (workflow,task) DO NOTHING",
        )
        .bind(workflow)
        .bind(task)
        .bind(&rendered.value)
        .execute(conn)
        .await?;
        Ok(inserted.rows_affected() == 1)
    }
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct IterationOutcome {
    pub transition_attempt: Id,
    pub named_attempt: Option<Id>,
    pub succeeded: bool,
}

pub(super) struct HistoricalItems<'a> {
    pub workflow: Id,
    pub node: &'a TaskNode,
    pub dispatches: BTreeMap<i32, Id>,
    pub attempts: Vec<&'a Execution>,
    pub ran: &'a HashSet<Id>,
    pub predecessor: Option<&'a str>,
    pub parent_authority: &'a ExecutionAuthoritySelection,
    pub pinned: &'a ExecutionExecutableSnapshot,
    pub executable_snapshot: &'a Value,
    pub binding: &'a super::super::schema_contract::StaticActionSchemaBinding,
    pub retry_count: u32,
    pub previous: Option<&'a RecoveryCandidate>,
}

pub(super) struct IterationProof {
    pub items: Value,
    pub reused: BTreeMap<i32, RecoveryItemResult>,
    pub uncertain: Vec<RecoveryAttempt>,
    pub outcome: Option<IterationOutcome>,
}

impl HistoricalItems<'_> {
    pub async fn prove(
        self,
        conn: &mut PgConnection,
    ) -> std::result::Result<IterationProof, RecoveryProofError> {
        use RecoveryUnavailable::{
            CancellationBoundaryUnproven, IncompleteAttempts, UnavailableValues,
        };
        let items = WorkflowRecoveryRepository::retained_item_membership(
            conn,
            self.workflow,
            &self.node.name,
        )
        .await?
        .filter(public_membership)
        .ok_or(UnavailableValues)?;
        // Workflow state, dispatches and terminal outcome are committed under
        // the same workflow lock. A missing outcome cannot prove a failed boundary.
        let outcome: Option<IterationOutcome> = sqlx::query_as(
            "SELECT transition_attempt, named_attempt, succeeded FROM workflow_recovery_item_outcome
             WHERE workflow=$1 AND task=$2 FOR SHARE",
        ).bind(self.workflow).bind(&self.node.name).fetch_optional(&mut *conn).await?;
        let completions: BTreeMap<i32, (Id, ExecutionStatus)> =
            sqlx::query_as::<_, (i32, Id, ExecutionStatus)>(
                "SELECT task_index, attempt, status FROM workflow_recovery_item_completion
             WHERE workflow=$1 AND task=$2 FOR SHARE",
            )
            .bind(self.workflow)
            .bind(&self.node.name)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|(index, attempt, status)| (index, (attempt, status)))
            .collect();
        let batches = items
            .as_array()
            .ok_or(UnavailableValues)?
            .len()
            .div_ceil(self.node.batch_size.unwrap_or(1).max(1));
        let mut reused = if let Some(prior) = self
            .previous
            .filter(|prior| prior.selected == self.node.name && prior.startup_items.is_some())
        {
            if prior.startup_items.as_ref() != Some(&items) {
                return Err(IncompleteAttempts.into());
            }
            prior.reused_items.clone()
        } else {
            BTreeMap::new()
        };
        let expected = (0..batches as i32)
            .filter(|index| !reused.contains_key(index))
            .collect::<Vec<_>>();
        if self.dispatches.keys().copied().ne(expected.iter().copied()) {
            return Err(IncompleteAttempts.into());
        }
        let mut attempts_by_index = BTreeMap::<i32, Vec<&Execution>>::new();
        for child in self.attempts {
            let index = child
                .workflow_task
                .as_ref()
                .and_then(|metadata| metadata.task_index)
                .ok_or(IncompleteAttempts)?;
            attempts_by_index.entry(index).or_default().push(child);
        }
        if attempts_by_index.keys().ne(self.dispatches.keys()) {
            return Err(IncompleteAttempts.into());
        }
        if outcome.as_ref().is_some_and(|outcome| {
            !completions
                .values()
                .any(|(attempt, _)| *attempt == outcome.transition_attempt)
        }) || completions
            .keys()
            .any(|index| !self.dispatches.contains_key(index))
        {
            return Err(IncompleteAttempts.into());
        }
        let mut uncertain = Vec::new();
        for (index, original) in self.dispatches {
            let mut chain = attempts_by_index.remove(&index).ok_or(IncompleteAttempts)?;
            chain.sort_by_key(|attempt| attempt.retry_count);
            let latest = *chain.last().ok_or(IncompleteAttempts)?;
            let retryable_failure =
                |status| matches!(status, ExecutionStatus::Failed | ExecutionStatus::Timeout);
            let observation = completions.get(&index);
            let observed_final = observation == Some(&(latest.id, latest.status));
            if observation.is_some() && !observed_final
                || (outcome.is_some() && !observed_final)
                || (retryable_failure(latest.status)
                    && latest.retry_count < self.retry_count as i32)
            {
                // A retained early failure cannot account for a missing retry.
                return Err(IncompleteAttempts.into());
            }
            for (retry, child) in chain.iter().enumerate() {
                let metadata = child.workflow_task.as_ref().ok_or(IncompleteAttempts)?;
                let terminal_outcome = matches!(
                    child.status,
                    ExecutionStatus::Completed
                        | ExecutionStatus::Cancelled
                        | ExecutionStatus::Abandoned
                );
                let failed = retryable_failure(child.status);
                if (!failed && (!terminal_outcome || child.id != latest.id))
                    || !valid_attempt(original, retry, child)
                    || retry > self.retry_count as usize
                    || metadata.max_retries != self.retry_count as i32
                    || metadata.triggered_by.as_deref() != self.predecessor
                    || child.action != Some(self.pinned.executable.action.id)
                    || child.action_ref != self.pinned.executable.action.r#ref
                    || child.pack_release != Some(self.pinned.release.id)
                    || child.pack_release_digest.as_ref() != Some(&self.pinned.release.digest)
                    || &serde_json::to_value(&child.executable_snapshot).map_err(Error::from)?
                        != self.executable_snapshot
                {
                    return Err(IncompleteAttempts.into());
                }
                let claimed = child.started_at.is_some()
                    || self.ran.contains(&child.id)
                    || DelegatedExecutionRepository::has_worker_attempt(conn, child.id).await?;
                if (claimed || child.status == ExecutionStatus::Completed)
                    && !DelegatedExecutionRepository::recovery_worker_settled(
                        conn,
                        child.id,
                        child.worker,
                    )
                    .await?
                {
                    return Err(RecoveryUnavailable::AttemptStillUnsettled.into());
                }
                DelegatedExecutionRepository::validate_recovery_child(
                    conn,
                    self.parent_authority,
                    child,
                )
                .await
                .map_err(authority_error)?;
                if claimed && child.status != ExecutionStatus::Completed {
                    uncertain.push(RecoveryAttempt::uncertain_effect(
                        child,
                        &self.node.name,
                        Some(index),
                    ));
                }
            }
            if latest.status == ExecutionStatus::Completed {
                let binding = checked_child_binding(conn, latest.id, self.binding).await?;
                let value = checked_result(conn, latest, &binding).await?;
                reused.insert(
                    index,
                    RecoveryItemResult {
                        execution_id: latest.id,
                        value,
                    },
                );
            }
        }
        if outcome
            .as_ref()
            .is_some_and(|outcome| outcome.succeeded != (reused.len() == batches))
        {
            return Err(IncompleteAttempts.into());
        }
        if reused.len() == batches && outcome.is_none() {
            // No worker will complete the task in a linked run. Recovering
            // across an already completed iteration needs its applied result.
            return Err(CancellationBoundaryUnproven.into());
        }
        check_json(
            &serde_json::to_value(&reused).map_err(Error::from)?,
            Limits::default(),
            MAX_CONTEXT_BYTES,
        )
        .map_err(|_| UnavailableValues)?;
        Ok(IterationProof {
            items,
            reused,
            uncertain,
            outcome,
        })
    }
}
