//! Retain a cancelled scan's proven frontier and protect its generation until startup.
use super::*;
use crate::{
    auth::jwt::STANDARD_EXECUTION_ACCESS_REF,
    models::{CacheMode, CacheNamespace, WorkflowCacheIterationState},
    repositories::{
        cache::CacheNamespaceRepository, workflow_cache_iteration::WorkflowCacheIterationRepository,
    },
    workflow::{graph::TaskNode, template_uses_task_outcome},
};

pub(super) struct BatchHistory<'a> {
    pub dispatches: Vec<Id>,
    pub sizes: Vec<i32>,
    pub latest: Vec<&'a Execution>,
    pub completed_prefix: usize,
    pub uncertain: Vec<RecoveryAttempt>,
}

pub(super) struct HistoricalBatches<'a> {
    pub task: &'a str,
    pub predecessor: Option<&'a str>,
    pub attempts: &'a [&'a Execution],
    pub dispatches: BTreeMap<i32, Id>,
    pub base_ordinal: i64,
    pub retry_count: u32,
    pub complete: bool,
    pub cancelled: bool,
    pub has_recovery_policy: bool,
    pub ran: &'a HashSet<Id>,
    pub authority: &'a super::super::delegated_execution::ExecutionAuthoritySelection,
    pub pinned: &'a ExecutionExecutableSnapshot,
    pub binding: &'a StaticActionSchemaBinding,
}

impl<'a> HistoricalBatches<'a> {
    pub(super) async fn prove(
        self,
        conn: &mut PgConnection,
    ) -> std::result::Result<BatchHistory<'a>, RecoveryProofError> {
        use RecoveryUnavailable::{AttemptStillUnsettled, IncompleteAttempts, UnavailableValues};
        let mut groups = BTreeMap::<i32, Vec<&Execution>>::new();
        for &attempt in self.attempts {
            let ordinal = attempt
                .workflow_task
                .as_ref()
                .and_then(|task| task.task_index)
                .ok_or(IncompleteAttempts)?;
            groups.entry(ordinal).or_default().push(attempt);
        }
        if groups.keys().ne(self.dispatches.keys()) {
            return Err(IncompleteAttempts.into());
        }
        let mut result = BatchHistory {
            dispatches: Vec::with_capacity(groups.len()),
            sizes: Vec::with_capacity(groups.len()),
            latest: Vec::with_capacity(groups.len()),
            completed_prefix: 0,
            uncertain: Vec::new(),
        };
        let retryable =
            |status| matches!(status, ExecutionStatus::Failed | ExecutionStatus::Timeout);
        for (offset, (ordinal, mut chain)) in groups.into_iter().enumerate() {
            if i64::from(ordinal) != self.base_ordinal + offset as i64 {
                return Err(IncompleteAttempts.into());
            }
            chain.sort_by_key(|attempt| attempt.retry_count);
            let first = *chain.first().ok_or(IncompleteAttempts)?;
            let latest = *chain.last().ok_or(IncompleteAttempts)?;
            let batch_size = first
                .workflow_task
                .as_ref()
                .and_then(|task| task.task_batch)
                .filter(|size| *size > 0)
                .ok_or(IncompleteAttempts)?;
            if self.dispatches.get(&ordinal) != Some(&first.id)
                || (retryable(latest.status) && latest.retry_count < self.retry_count as i32)
            {
                // The dispatch identifies retry zero. An early failure cannot
                // prove the tail once a subsequent attempt has expired.
                return Err(IncompleteAttempts.into());
            }
            match latest.status {
                ExecutionStatus::Completed if result.completed_prefix == offset => {
                    result.completed_prefix += 1;
                }
                ExecutionStatus::Failed | ExecutionStatus::Timeout | ExecutionStatus::Abandoned
                    if !self.complete => {}
                ExecutionStatus::Cancelled if !self.complete && self.cancelled => {}
                _ => return Err(IncompleteAttempts.into()),
            }
            for (retry, child) in chain.into_iter().enumerate() {
                let metadata = child.workflow_task.as_ref().ok_or(IncompleteAttempts)?;
                let pinned = self.pinned;
                if !valid_attempt(first.id, retry, child)
                    || retry > self.retry_count as usize
                    || (child.id != latest.id && !retryable(child.status))
                    || metadata.task_batch != Some(batch_size)
                    || metadata.max_retries != self.retry_count as i32
                    || metadata.triggered_by.as_deref() != self.predecessor
                    || child.action != Some(pinned.executable.action.id)
                    || child.action_ref != pinned.executable.action.r#ref
                    || child.pack_release != Some(pinned.release.id)
                    || child.pack_release_digest.as_ref() != Some(&pinned.release.digest)
                    || serde_json::to_value(&child.executable_snapshot).map_err(Error::from)?
                        != self.binding.executable_snapshot
                {
                    return Err(IncompleteAttempts.into());
                }
                DelegatedExecutionRepository::validate_recovery_child(conn, self.authority, child)
                    .await
                    .map_err(authority_error)?;
                checked_child_binding(conn, child.id, self.binding).await?;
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
                    return Err(AttemptStillUnsettled.into());
                }
                if claimed && child.status != ExecutionStatus::Completed {
                    if !self.has_recovery_policy {
                        return Err(IncompleteAttempts.into());
                    }
                    if first.config != child.config
                        || !child.config.as_ref().is_some_and(public_variable_state)
                    {
                        return Err(UnavailableValues.into());
                    }
                    result.uncertain.push(RecoveryAttempt::uncertain_effect(
                        child,
                        self.task,
                        Some(ordinal),
                    ));
                }
            }
            result.dispatches.push(first.id);
            result.sizes.push(batch_size);
            result.latest.push(latest);
        }
        Ok(result)
    }
}

pub(super) enum Reconciliation {
    Required(Vec<ReconciliationChallenge>),
    Verified(reconciliation::Verified),
}

pub(super) async fn historical_fingerprints(
    conn: &mut PgConnection,
    iteration: Id,
    generation: Id,
    ordinals: &[i32],
    admitted: bool,
) -> Result<BTreeMap<i32, String>> {
    if ordinals.is_empty() {
        return Ok(BTreeMap::new());
    }
    WorkflowCacheIterationRepository::recovery_batch_fingerprints(
        conn, iteration, generation, ordinals, admitted,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reconciliation(
    conn: &mut PgConnection,
    history: &[RecoveryAttempt],
    attempts: &[&Execution],
    fingerprints: &BTreeMap<i32, String>,
    policy: &crate::workflow::ExternalRecoveryPolicy,
    binding: &StaticActionSchemaBinding,
    submitted: &BTreeMap<String, &str>,
    verification_time: Option<i64>,
) -> std::result::Result<Reconciliation, RecoveryProofError> {
    use RecoveryUnavailable::{IncompleteAttempts, InvalidReconciliation};
    let mut requirements = Vec::with_capacity(history.len());
    let mut output_binding = None;
    for attempt in history {
        let child = attempts
            .iter()
            .copied()
            .find(|child| child.id == attempt.execution_id)
            .ok_or(IncompleteAttempts)?;
        let index = attempt.item_index.ok_or(IncompleteAttempts)?;
        let digest = fingerprints.get(&index).ok_or(IncompleteAttempts)?;
        let schema = checked_child_binding(conn, child.id, binding).await?;
        let scope = reconciliation::ItemScope {
            index,
            membership_digest: digest,
        };
        requirements
            .push(reconciliation::challenge(conn, child, policy, &schema, Some(scope)).await?);
        output_binding = Some(schema);
    }
    let Some(now) = verification_time else {
        return Ok(Reconciliation::Required(
            requirements
                .into_iter()
                .map(|required| required.challenge)
                .collect(),
        ));
    };
    let verified = reconciliation::verify(
        policy,
        &requirements,
        submitted,
        now,
        &output_binding.ok_or(IncompleteAttempts)?,
    )?;
    if !verified.successes.is_empty() {
        return Err(InvalidReconciliation.into());
    }
    Ok(Reconciliation::Verified(verified))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryCacheStart {
    pub namespace: Id,
    pub generation: Id,
    pub last_external_id: Option<String>,
    pub next_batch_index: i64,
    pub scanned_count: i64,
    sealed_record_count: i64,
    source_iteration: Id,
    source_last_external_id: String,
    attempts: Vec<Id>,
    batch_sizes: Vec<i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) replay_batches: BTreeMap<i32, String>,
}

impl RecoveryCacheStart {
    pub fn has_reconciled_batches(&self) -> bool {
        !self.replay_batches.is_empty()
    }

    pub async fn matches_replayed_batches(
        &self,
        conn: &mut PgConnection,
        iteration: Id,
    ) -> Result<bool> {
        let ordinals = self.replay_batches.keys().copied().collect::<Vec<_>>();
        Ok(
            WorkflowCacheIterationRepository::recovery_batch_fingerprints(
                conn,
                iteration,
                self.generation,
                &ordinals,
                false,
            )
            .await?
                == self.replay_batches,
        )
    }

    pub(super) async fn replay_fingerprints(
        &self,
        conn: &mut PgConnection,
        prior: Option<&Self>,
        newly_claimed: &[i32],
        admitted: bool,
    ) -> std::result::Result<BTreeMap<i32, String>, RecoveryProofError> {
        use RecoveryUnavailable::IncompleteAttempts;
        let inherited = prior
            .into_iter()
            .flat_map(|prior| &prior.replay_batches)
            .filter(|(ordinal, _)| i64::from(**ordinal) >= self.next_batch_index);
        let mut ordinals = newly_claimed.to_vec();
        ordinals.extend(inherited.clone().map(|(&ordinal, _)| ordinal));
        ordinals.sort_unstable();
        ordinals.dedup();
        let fingerprints = historical_fingerprints(
            conn,
            self.source_iteration,
            self.generation,
            &ordinals,
            admitted,
        )
        .await?;
        if fingerprints.len() != ordinals.len()
            || inherited
                .into_iter()
                .any(|(ordinal, expected)| fingerprints.get(ordinal) != Some(expected))
        {
            return Err(IncompleteAttempts.into());
        }
        Ok(fingerprints)
    }

    /// A previous pin cannot extend the window for a new confirmation.
    pub(super) async fn require_readable(&self, conn: &mut PgConnection) -> Result<bool> {
        if !readable_namespace(conn, self.namespace)
            .await?
            .is_some_and(|namespace| namespace.mode == CacheMode::Snapshot)
        {
            return Ok(false);
        }
        Ok(sqlx::query_scalar(
            "SELECT true FROM cache_generation generation
             WHERE generation.id=$1 AND generation.namespace=$2
               AND generation.sealed IS NOT NULL AND generation.record_count=$3
               AND (generation.state='active' OR (generation.state='retired'
                    AND generation.readable_until > clock_timestamp()))
             FOR SHARE OF generation",
        )
        .bind(self.generation)
        .bind(self.namespace)
        .bind(self.sealed_record_count)
        .fetch_optional(conn)
        .await?
        .unwrap_or(false))
    }
}

async fn readable_namespace(
    conn: &mut PgConnection,
    namespace: Id,
) -> Result<Option<CacheNamespace>> {
    match CacheNamespaceRepository::find_by_id_for_share_conn(conn, namespace).await {
        Ok(namespace) => Ok(Some(namespace)),
        Err(Error::CacheSnapshotExpired(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn uses_task_outcome(value: &Value) -> bool {
    match value {
        Value::String(template) => template_uses_task_outcome(template),
        Value::Array(values) => values.iter().any(uses_task_outcome),
        Value::Object(values) => values.values().any(uses_task_outcome),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prove(
    conn: &mut PgConnection,
    workflow: Id,
    node: &TaskNode,
    action: &crate::models::Action,
    root_action: &crate::models::Action,
    selection: &super::super::delegated_execution::ExecutionAuthoritySelection,
    attempts: Vec<Id>,
    counts: Vec<i32>,
    completed_batches: usize,
    from_cancellation: bool,
    prior: Option<&RecoveryCacheStart>,
    admitted: Option<&RecoveryCacheStart>,
) -> std::result::Result<RecoveryCacheStart, RecoveryProofError> {
    use RecoveryUnavailable::{
        AuthorityUnavailable, CancellationBoundaryUnproven, IncompleteAttempts, UnsupportedGraph,
    };
    let config = node.iterate_cache.as_ref().ok_or(UnsupportedGraph)?;
    let standard = STANDARD_EXECUTION_ACCESS_REF;
    let static_standard = node.permission_set_refs.as_ref().map_or_else(
        || action.default_execution_permission_set_refs.as_slice() == [standard],
        |refs| refs.as_str() == Some(standard) || refs == &json!([standard]),
    );
    // Only a literal workflow-pack scope can be reauthorized from the pinned
    // definition without rendering current inputs or resolving another owner.
    if config.owner_type.as_deref() != Some("pack")
        || config.owner_ref.as_deref() != Some(root_action.pack_ref.as_str())
        || has_template(&json!(config.namespace))
        || !static_standard
        || node.wait_for.is_some()
        || node
            .trace_tag_template
            .as_deref()
            .is_some_and(template_uses_task_outcome)
        || [&node.input]
            .into_iter()
            .chain(
                [
                    node.worker_selector.as_ref(),
                    node.worker_tolerations.as_ref(),
                    node.worker_affinity.as_ref(),
                    node.timeout.as_ref(),
                ]
                .into_iter()
                .flatten(),
            )
            .any(uses_task_outcome)
    {
        return Err(UnsupportedGraph.into());
    }
    if !selection
        .selected_refs
        .iter()
        .any(|reference| reference == standard)
    {
        return Err(AuthorityUnavailable.into());
    }
    let base_records = prior.map_or(0, |start| start.scanned_count);
    let base_ordinal = prior.map_or(0, |start| start.next_batch_index);
    let finished = counts.get(..completed_batches).ok_or(IncompleteAttempts)?;
    let scanned_count = base_records + finished.iter().map(|&count| i64::from(count)).sum::<i64>();
    let next_batch_index = base_ordinal + completed_batches as i64;
    let source_records = base_records + counts.iter().map(|&count| i64::from(count)).sum::<i64>();
    let source_next = base_ordinal + attempts.len() as i64;
    let start = if let Some(start) = admitted {
        if start.attempts != attempts
            || start.batch_sizes != counts
            || start.scanned_count != scanned_count
            || start.next_batch_index != next_batch_index
        {
            return Err(IncompleteAttempts.into());
        }
        start.clone()
    } else {
        let iteration = WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
            &mut *conn, workflow, &node.name,
        )
        .await?
        .ok_or(CancellationBoundaryUnproven)?;
        let source_last_external_id = iteration.last_external_id.ok_or(IncompleteAttempts)?;
        let expected_state = if from_cancellation {
            matches!(
                iteration.state,
                WorkflowCacheIterationState::Cancelled | WorkflowCacheIterationState::Scanning
            )
        } else {
            iteration.state == WorkflowCacheIterationState::Failed
        };
        if !expected_state
            || iteration.next_batch_index != source_next
            || iteration.dispatched_count != source_next
            || iteration.scanned_count != source_records
            || prior.is_some_and(|start| {
                start.generation != iteration.generation || start.namespace != iteration.namespace
            })
        {
            return Err(CancellationBoundaryUnproven.into());
        }
        let namespace = readable_namespace(conn, iteration.namespace)
            .await?
            .ok_or(CancellationBoundaryUnproven)?;
        if namespace.owner_type != crate::models::OwnerType::Pack
            || namespace.owner_pack != Some(root_action.pack)
            || namespace.namespace != config.namespace.to_ascii_lowercase()
        {
            return Err(AuthorityUnavailable.into());
        }
        let generation = super::super::cache::CacheGenerationRepository::find_by_id_for_share(
            conn,
            iteration.generation,
        )
        .await?
        .filter(|generation| {
            generation.namespace == iteration.namespace
                && generation.sealed.is_some()
                && generation.record_count >= source_records
                && generation.record_count > scanned_count
        })
        .ok_or(CancellationBoundaryUnproven)?;
        let last_external_id = if completed_batches == 0 {
            prior.and_then(|start| start.last_external_id.clone())
        } else {
            Some(sqlx::query_scalar(
                "SELECT end_at FROM workflow_cache_batch_witness WHERE iteration=$1 AND ordinal=$2 FOR SHARE",
            )
            .bind(iteration.id).bind(next_batch_index - 1)
            .fetch_optional(&mut *conn).await?.ok_or(IncompleteAttempts)?)
        };
        RecoveryCacheStart {
            namespace: iteration.namespace,
            generation: iteration.generation,
            last_external_id,
            next_batch_index,
            scanned_count,
            sealed_record_count: generation.record_count,
            source_iteration: iteration.id,
            source_last_external_id,
            attempts,
            batch_sizes: counts,
            replay_batches: BTreeMap::new(),
        }
    };
    if admitted.is_none() && !start.require_readable(conn).await? {
        return Err(CancellationBoundaryUnproven.into());
    }
    if !WorkflowCacheIterationRepository::recovery_batches_match(
        conn,
        start.source_iteration,
        start.generation,
        base_ordinal,
        prior.and_then(|frontier| frontier.last_external_id.as_deref()),
        &start.source_last_external_id,
        &start.attempts,
        &start.batch_sizes,
        admitted.is_none(),
    )
    .await?
    {
        return Err(IncompleteAttempts.into());
    }
    Ok(start)
}
