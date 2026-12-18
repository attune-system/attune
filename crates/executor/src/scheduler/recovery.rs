//! Atomic startup for linked recovery executions.
use super::*;
use attune_common::repositories::{
    delegated_execution::DelegatedExecutionRepository,
    schema_contract::{BindingOwner, SchemaContractRepository},
    workflow::UpdateWorkflowExecutionInput,
    workflow_recovery::RecoveryContext,
};
use sqlx::{Acquire, Postgres, Transaction};

impl ExecutionScheduler {
    pub(super) async fn fail_recovery_with_lost_queue_lease(
        conn: &mut PgConnection,
        execution: i64,
        encryption_key: Option<&str>,
    ) -> Result<Option<PendingExecutionCompleted>> {
        let workflow =
            WorkflowExecutionRepository::find_by_execution(&mut *conn, execution).await?;
        let workflow = if let Some(workflow) = workflow {
            WorkflowExecutionRepository::find_by_id_for_update(&mut *conn, workflow.id).await?
        } else {
            None
        };
        let Some(parent) = ExecutionRepository::find_by_id_for_update(conn, execution).await?
        else {
            return Ok(None);
        };
        if parent.status != ExecutionStatus::Scheduling
            || !ExecutionRepository::find_by_parent(&mut *conn, execution)
                .await?
                .is_empty()
        {
            return Ok(None);
        }
        WorkflowRecoveryRepository::release_queue_after_failed_start(conn, execution).await?;
        attune_common::repositories::runtime_read::RuntimeReadRepository::close_execution(
            conn, execution,
        )
        .await?;
        let completed = if let Some(workflow) = workflow {
            let completed = Self::complete_workflow_with_conn(
                conn,
                execution,
                workflow.id,
                false,
                Some("Queue lease expired or was released before recovery started"),
                None,
                encryption_key,
            )
            .await?;
            WorkflowLogger::new(workflow.id, 0)
                .seal_with_conn(conn)
                .await?;
            completed
        } else {
            ExecutionRepository::update_if_status(
                &mut *conn,
                execution,
                ExecutionStatus::Scheduling,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Failed),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("Queue recovery lost its locked scheduling claim"))?
        };
        Self::workflow_completion_publication(conn, &completed).await
    }

    pub(super) async fn settle_lost_queue_recovery(
        pool: &PgPool,
        publisher: &Publisher,
        execution: i64,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let mut tx = pool.begin().await?;
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        let completion = if !WorkflowRecoveryRepository::queue_start_allowed(&mut tx, execution)
            .await?
        {
            Self::fail_recovery_with_lost_queue_lease(&mut tx, execution, encryption_key).await?
        } else {
            None
        };
        tx.commit().await?;
        if let Some(completion) = completion {
            Self::publish_execution_completed_payload(publisher, completion).await?;
        }
        Ok(())
    }
}

pub(super) fn task_results(recovery: &RecoveryContext) -> HashMap<String, JsonValue> {
    recovery
        .prefix_results
        .iter()
        .map(|(name, result)| (name.clone(), result.clone()))
        .collect()
}

pub(super) struct TaskResultViews<'a> {
    results: HashMap<String, JsonValue>,
    iteration: Option<IterationResult<'a>>,
}

struct IterationResult<'a> {
    task: &'a str,
    selected: Option<OrdinalResult>,
}

struct OrdinalResult {
    index: i32,
    retry: i32,
    value: JsonValue,
    local_attempt: Option<i64>,
}

pub(super) type IterationResultOrigin<'a> = Option<(&'a str, Option<i64>)>;

impl<'a> TaskResultViews<'a> {
    pub(super) fn new(recovery: Option<&'a RecoveryContext>) -> Self {
        let iteration = recovery.and_then(|recovery| {
            let cached = recovery
                .cache_start
                .as_ref()
                .and_then(|start| start.last_reused_result());
            if recovery.startup_items.is_none() && cached.is_none() {
                return None;
            }
            let retained = cached.or_else(|| {
                recovery
                    .reused_items
                    .last_key_value()
                    .map(|(&index, result)| (index, result))
            });
            Some(IterationResult {
                task: &recovery.selected_task,
                selected: retained.map(|(index, result)| OrdinalResult {
                    index,
                    retry: 0,
                    value: result.value.clone(),
                    local_attempt: None,
                }),
            })
        });
        Self {
            results: recovery.map_or_else(HashMap::new, task_results),
            iteration,
        }
    }

    pub(super) fn hide_active_cache_result(&mut self, task: &str) {
        if self
            .iteration
            .as_ref()
            .is_some_and(|iteration| iteration.task == task)
        {
            self.iteration = None;
        }
    }

    pub(super) fn insert(&mut self, task: &WorkflowTaskMetadata, id: i64, result: JsonValue) {
        if let Some((iteration, index)) = self
            .iteration
            .as_mut()
            .zip(task.task_index)
            .filter(|(iteration, _)| iteration.task == task.task_name)
        {
            if iteration
                .selected
                .as_ref()
                .is_none_or(|prior| (index, task.retry_count) >= (prior.index, prior.retry))
            {
                iteration.selected = Some(OrdinalResult {
                    index,
                    retry: task.retry_count,
                    value: result,
                    local_attempt: Some(id),
                });
            }
        } else {
            self.results.insert(task.task_name.clone(), result);
        }
    }

    pub(super) fn finish(mut self) -> (HashMap<String, JsonValue>, IterationResultOrigin<'a>) {
        let origin = self.iteration.and_then(|iteration| {
            let selected = iteration.selected?;
            self.results
                .insert(iteration.task.to_owned(), selected.value);
            Some((iteration.task, selected.local_attempt))
        });
        (self.results, origin)
    }
}

pub(super) fn restore_inquiry(recovery: &RecoveryContext, context: &mut WorkflowContext) {
    if let Some(inquiry) = &recovery.prefix_inquiry {
        context.set_inquiry(&inquiry.task, inquiry.snapshot.clone());
    }
}

impl ExecutionScheduler {
    pub(super) async fn set_recovered_cache_named_result(
        conn: &mut PgConnection,
        context: &mut WorkflowContext,
        parent: &Execution,
        workflow: i64,
        task: &str,
        retained: (
            i32,
            &attune_common::repositories::workflow_recovery::RecoveryItemResult,
        ),
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let (ordinal, retained) = retained;
        let last = ExecutionRepository::last_workflow_batch_attempt(conn, workflow, task).await?;
        if let Some(child) = last.filter(|child| {
            child
                .workflow_task
                .as_ref()
                .and_then(|task| task.task_index)
                .is_some_and(|index| index > ordinal)
        }) {
            anyhow::ensure!(
                child.parent == Some(parent.id) && child.status == ExecutionStatus::Completed,
                "Recovered cache named result is unavailable"
            );
            let stored = Self::restore_secret_entity(
                conn,
                encryption_key,
                ENTITY_EXECUTION_RESULT,
                child.id,
                child
                    .result
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
                parent.id,
            )
            .await?;
            context.set_task_result(task, workflow_result_view(&stored));
            Self::mark_workflow_task_result_secret_sources(context, &[child], workflow, None);
        } else {
            context.set_task_result(task, retained.value.clone());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // The caller owns the normal scheduling claim and transaction.
    pub(super) fn start_recovered_workflow<'a>(
        mut tx: Transaction<'a, Postgres>,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        log_segment_bytes: usize,
        encryption_key: Option<&'a str>,
        claimed: &'a Execution,
        definition: i64,
        graph: &'a TaskGraph,
        task_graph: JsonValue,
        variables: JsonValue,
        recovery: RecoveryContext,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let Some(outcome) = Self::stage_recovered_workflow(
                &mut tx,
                round_robin_counter,
                log_segment_bytes,
                encryption_key,
                claimed,
                definition,
                graph,
                task_graph,
                variables,
                recovery,
            )
            .await?
            else {
                tx.rollback().await?;
                return Ok(());
            };
            let publications = outcome.execution_requests;
            let proof =
                PreparedWorkflowInputPublications::prepare(&mut tx, &publications, encryption_key)
                    .await?;
            proof.ensure_fresh_on(&mut tx).await?;
            tx.commit().await?;
            proof.ensure_fresh()?;
            for pending in publications.into_messages_after_preparation() {
                let child = pending.execution_id;
                Self::publish_execution_requested_payload_guarded(
                    publisher,
                    pending,
                    proof.publication_wait_deadline(child)?,
                    &|| proof.ensure_child_fresh(child),
                )
                .await?;
            }
            for completed in outcome.completed_children {
                Self::publish_execution_completed_payload(publisher, completed).await?;
            }
            if let Some(completed) = outcome.completed_execution {
                Self::publish_execution_completed_payload(publisher, completed).await?;
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)] // Uses the caller's cancellation-safe SQL transaction.
    pub(super) fn stage_recovered_workflow<'a>(
        conn: &'a mut PgConnection,
        round_robin_counter: &'a AtomicUsize,
        log_segment_bytes: usize,
        encryption_key: Option<&'a str>,
        claimed: &'a Execution,
        definition: i64,
        graph: &'a TaskGraph,
        task_graph: JsonValue,
        variables: JsonValue,
        recovery: RecoveryContext,
    ) -> futures::future::BoxFuture<'a, Result<Option<WorkflowAdvanceOutcome>>> {
        Box::pin(async move {
            let execution = ExecutionRepository::find_by_id_for_update(conn, claimed.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Recovery execution is unavailable"))?;
            if execution.status != ExecutionStatus::Scheduling
                || execution.updated != claimed.updated
            {
                // Another scheduler or cancellation owns the newer transition.
                return Ok(None);
            }
            DelegatedExecutionRepository::validate(conn, execution.id).await?;
            let node = graph.get_task(&recovery.selected_task).ok_or_else(|| {
                anyhow::anyhow!("Recovery task is absent from the pinned workflow")
            })?;
            let mut result_views = task_results(&recovery);
            let verified_task = recovery.verified_startup_task.as_deref();
            let completes_workflow = verified_task == Some(node.name.as_str());
            anyhow::ensure!(
                verified_task.is_none() || recovery.additional_start_tasks.is_empty(),
                "A verified result requires a single recovery boundary"
            );
            let predecessor_name = recovery
                .startup_predecessor
                .or_else(|| recovery.reused_tasks.last().cloned());
            let predecessor = predecessor_name.as_deref();
            let predecessor_result = predecessor
                .map(|name| {
                    recovery
                        .prefix_transition_results
                        .get(name)
                        .or_else(|| result_views.get(name))
                        .cloned()
                        .ok_or_else(|| {
                            anyhow::anyhow!("Recovery predecessor result is unavailable")
                        })
                })
                .transpose()?;
            // Cache completion supplies its child result through result().
            // Normal advancement omits that cache's named result for the
            // immediate transition, then exposes it to later tasks.
            if let Some(predecessor) = predecessor.filter(|task| {
                recovery.cache_start.is_none()
                    && !recovery
                        .cache_named_predecessors
                        .iter()
                        .any(|name| name == *task)
                    && graph
                        .get_task(task)
                        .is_some_and(|node| node.iterate_cache.is_some())
            }) {
                result_views.remove(predecessor);
            }
            let parameters = workflow_parameters_for_execution(
                &mut *conn,
                execution.id,
                extract_workflow_params(&execution.config),
                &None,
            )
            .await?;
            let variables = recovery.prefix_variables.unwrap_or(variables);
            let mut context = WorkflowContext::rebuild(parameters, &variables, result_views);
            if let Some(inquiry) = recovery.prefix_inquiry.as_ref() {
                context.set_inquiry(&inquiry.task, inquiry.snapshot.clone());
            }
            if let Some(result) = predecessor_result {
                context.set_last_task_outcome(result, TaskOutcome::Succeeded);
            }
            context.set_template_origin("workflow", &execution.action_ref);
            Self::populate_workflow_pack_config(conn, &execution, &mut context, encryption_key)
                .await?;

            let verified_edge = if let Some(task) = verified_task {
                anyhow::ensure!(
                    predecessor == Some(task),
                    "Verified task is not the predecessor"
                );
                if completes_workflow {
                    let edge = WorkflowRecoveryRepository::terminal_publish_edge(&node.transitions);
                    anyhow::ensure!(
                        node.transitions.is_empty() || edge.is_some(),
                        "Verified final task has an unsupported transition"
                    );
                    edge.map(|edge| (task, edge))
                } else {
                    let edge = WorkflowRecoveryRepository::public_publish_edge(graph, task)
                        .filter(|edge| edge.do_tasks.as_slice() == [node.name.as_str()])
                        .ok_or_else(|| {
                            anyhow::anyhow!("Verified task's publishing transition is unavailable")
                        })?;
                    Some((task, edge))
                }
            } else {
                None
            };
            let verified_publish = if let Some((task, edge)) = verified_edge {
                let publish = edge
                    .publish
                    .iter()
                    .map(|directive| (directive.name.clone(), directive.value.clone()))
                    .collect();
                context.publish_from_result(&serde_json::json!({}), &[], Some(&publish))?;
                let rendered = context.export_variables_with_sensitivity()?;
                let attempt = recovery
                    .verified_startup_attempt
                    .ok_or_else(|| anyhow::anyhow!("Verified producer attempt is unavailable"))?;
                Some((task, attempt, edge, rendered))
            } else {
                None
            };
            let (variables, variable_secrets) = match &verified_publish {
                Some((_, _, _, rendered)) => {
                    attune_common::secret_values::redact_secret_path_sources(
                        rendered.value.clone(),
                        &rendered.secret_path_sources,
                    )
                }
                None => (variables, Vec::new()),
            };

            let row = WorkflowExecutionRepository::create_or_get_by_execution_with_conn(
                conn,
                CreateWorkflowExecutionInput {
                    execution: execution.id,
                    workflow_def: definition,
                    task_graph,
                    variables,
                    status: ExecutionStatus::Running,
                },
            )
            .await?;
            anyhow::ensure!(row.created, "Recovery startup already has workflow state");
            let workflow = row.workflow_execution.id;
            if let Some(start) = &recovery.cache_start {
                let config = node
                    .iterate_cache
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Recovery cache task is unavailable"))?;
                anyhow::ensure!(
                    recovery.additional_start_tasks.is_empty() && verified_task.is_none(),
                    "Invalid recovery cache boundary"
                );
                WorkflowCacheIterationRepository::resume_admitted_scan(
                    conn,
                    CreateWorkflowCacheIterationInput {
                        workflow_execution: workflow,
                        task_name: node.name.clone(),
                        namespace: start.namespace,
                        generation: start.generation,
                        page_size: i32::try_from(config.page_size)?,
                        batch_size: i32::try_from(node.batch_size.unwrap_or(1))?,
                        concurrency: i32::try_from(node.concurrency.unwrap_or(1))?,
                    },
                    start,
                )
                .await?;
            }
            if let Some(items) = &recovery.startup_items {
                anyhow::ensure!(
                    node.with_items.is_some()
                        && recovery.additional_start_tasks.is_empty()
                        && verified_task.is_none(),
                    "Invalid recovery iteration boundary"
                );
                anyhow::ensure!(
                    WorkflowRecoveryRepository::record_item_membership(
                        conn,
                        workflow,
                        execution.id,
                        &node.name,
                        &RenderedJson::plain(items.clone()),
                    )
                    .await?,
                    "Recovery item membership is unavailable"
                );
            }
            let starts = std::iter::once((node.name.as_str(), predecessor)).chain(
                recovery
                    .additional_start_tasks
                    .iter()
                    .map(|start| (start.task.as_str(), start.predecessor.as_deref())),
            );
            WorkflowExecutionRepository::update(
                &mut *conn,
                workflow,
                UpdateWorkflowExecutionInput {
                    completed_tasks: Some(recovery.reused_tasks),
                    current_tasks: Some(if completes_workflow {
                        Vec::new()
                    } else {
                        starts.clone().map(|(task, _)| task.to_owned()).collect()
                    }),
                    ..Default::default()
                },
            )
            .await?;
            if !variable_secrets.is_empty() {
                let key = encryption_key.ok_or_else(|| {
                    anyhow::anyhow!("Workflow variable encryption is not configured")
                })?;
                ExecutionSecretValueRepository::replace_entity_with_conn(
                    conn,
                    attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                    execution.id,
                    &prepare_secret_values(variable_secrets, key)?,
                )
                .await?;
            }
            let running = ExecutionRepository::update_if_status(
                &mut *conn,
                execution.id,
                ExecutionStatus::Scheduling,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Running),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("Recovery lost its scheduling claim"))?;

            if completes_workflow {
                let logger = WorkflowLogger::new(workflow, log_segment_bytes);
                logger
                    .log_with_conn(
                        conn,
                        LogLevel::Info,
                        format!("Recovery accepted verified final task '{}'", node.name),
                    )
                    .await?;
                let completed = Self::complete_verified_recovery(
                    conn,
                    &running,
                    workflow,
                    &context,
                    encryption_key,
                )
                .await?;
                logger.seal_with_conn(conn).await?;
                return Ok(Some(WorkflowAdvanceOutcome {
                    completed_execution: Self::workflow_completion_publication(conn, &completed)
                        .await?,
                    ..Default::default()
                }));
            }

            let mut publications = WorkflowPublications::default();
            let mut completions = Vec::new();
            for (task, dispatch_predecessor) in starts {
                let node = graph.get_task(task).ok_or_else(|| {
                    anyhow::anyhow!("Recovery task is absent from the pinned workflow")
                })?;
                let mut dispatch_context = context.clone();
                if let Some(predecessor) =
                    dispatch_predecessor.filter(|task| Some(*task) != predecessor)
                {
                    let result = recovery
                        .prefix_transition_results
                        .get(predecessor)
                        .cloned()
                        .or_else(|| context.get_task_result(predecessor))
                        .ok_or_else(|| {
                            anyhow::anyhow!("Recovery predecessor result is unavailable")
                        })?;
                    dispatch_context.set_last_task_outcome(result, TaskOutcome::Succeeded);
                }
                let previous_count = publications.len();
                let mut dispatch = conn.begin().await?;
                Self::dispatch_workflow_task_with_input_plan(
                    &mut dispatch,
                    round_robin_counter,
                    &running,
                    &workflow,
                    node,
                    &dispatch_context,
                    encryption_key,
                    dispatch_predecessor,
                    &mut publications,
                    &mut completions,
                    None,
                    recovery.cache_start.as_ref(),
                    recovery.nested_starts.get(task),
                )
                .await?;
                if let Some(start) = recovery.nested_starts.get(task) {
                    let [child] = &publications[previous_count..] else {
                        anyhow::bail!("A nested recovery requires one requested child");
                    };
                    WorkflowRecoveryRepository::attach_nested_start(
                        &mut dispatch,
                        running.id,
                        task,
                        child.execution_id,
                        start,
                    )
                    .await?;
                }
                if let Some(start) = &recovery.cache_start {
                    let iteration = WorkflowCacheIterationRepository::find_by_workflow_task(
                        &mut *dispatch,
                        workflow,
                        task,
                    )
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("Cache recovery scan disappeared during startup")
                    })?;
                    let needs_verification = start.needs_start_verification();
                    let failed_before_admitting_batches = !needs_verification
                        && iteration.state == WorkflowCacheIterationState::Failed
                        && ExecutionRepository::find_by_parent(&mut *dispatch, running.id)
                            .await?
                            .iter()
                            .all(|child| {
                                child.status == ExecutionStatus::Failed
                                    && child.workflow_task.as_ref().is_some_and(|metadata| {
                                        metadata.task_name == task
                                            && metadata.task_index.is_none()
                                            && metadata.task_batch == Some(0)
                                    })
                            });
                    if !failed_before_admitting_batches
                        && (iteration.state != WorkflowCacheIterationState::Scanning
                            || (needs_verification
                                && (!start.verified_reused_batches(iteration.next_batch_index)
                                    || !start
                                        .matches_replayed_batches(&mut dispatch, iteration.id)
                                        .await?)))
                    {
                        // No message can escape the staged dispatch. Discard the
                        // proposed children, receipts and cursor updates together.
                        dispatch.rollback().await?;
                        publications = WorkflowPublications::default();
                        completions.clear();
                        let error = iteration.error_summary.as_deref().unwrap_or(
                            "Cache replay does not match the verified batch inputs or membership",
                        );
                        WorkflowCacheIterationRepository::mark_terminal(
                            &mut *conn,
                            iteration.id,
                            WorkflowCacheIterationState::Failed,
                            Some(error),
                        )
                        .await?;
                    } else {
                        dispatch.commit().await?;
                    }
                } else {
                    dispatch.commit().await?;
                }
                let failed_cache_start =
                    if recovery.cache_start.is_some() && publications.len() == previous_count {
                        WorkflowCacheIterationRepository::find_by_workflow_task(
                            &mut *conn, workflow, task,
                        )
                        .await?
                        .filter(|iteration| iteration.state == WorkflowCacheIterationState::Failed)
                    } else {
                        None
                    };
                if let Some(iteration) = failed_cache_start {
                    let error = iteration
                        .error_summary
                        .unwrap_or_else(|| "Cache recovery could not start".into());
                    WorkflowExecutionRepository::update(
                        &mut *conn,
                        workflow,
                        UpdateWorkflowExecutionInput {
                            failed_tasks: Some(vec![task.to_owned()]),
                            ..Default::default()
                        },
                    )
                    .await?;
                    let failure = Self::complete_workflow_with_conn(
                        conn,
                        running.id,
                        workflow,
                        false,
                        Some(&error),
                        None,
                        encryption_key,
                    )
                    .await?;
                    attune_common::repositories::workflow_log_outbox::WorkflowLogOutboxRepository::enqueue_seal(conn, workflow).await?;
                    return Ok(Some(WorkflowAdvanceOutcome {
                        completed_children: completions,
                        completed_execution: Self::workflow_completion_publication(conn, &failure)
                            .await?,
                        ..Default::default()
                    }));
                }
                let expected_dispatch =
                    if recovery.startup_items.is_some() || recovery.cache_start.is_some() {
                        publications.len() > previous_count
                    } else {
                        publications.len() == previous_count + 1
                    };
                anyhow::ensure!(
                    expected_dispatch && completions.is_empty(),
                    "Recovery did not admit the expected Requested children for {task}"
                );
                WorkflowLogger::new(workflow, log_segment_bytes)
                    .log_with_conn(
                        conn,
                        LogLevel::Info,
                        format!("Recovery started at task '{task}'"),
                    )
                    .await?;
            }
            if let Some((task, attempt, edge, rendered)) = verified_publish {
                WorkflowRecoveryRepository::write_publish_checkpoint(
                    conn,
                    workflow,
                    task,
                    attempt,
                    publications[0].execution_id,
                    edge,
                    &rendered,
                )
                .await?;
            }
            Ok(Some(WorkflowAdvanceOutcome {
                execution_requests: publications,
                ..Default::default()
            }))
        })
    }

    async fn complete_verified_recovery(
        conn: &mut PgConnection,
        execution: &Execution,
        workflow: i64,
        context: &WorkflowContext,
        encryption_key: Option<&str>,
    ) -> Result<Execution> {
        let definition = execution
            .executable_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.executable.workflow_definition.as_ref())
            .ok_or_else(|| anyhow::anyhow!("Pinned recovery definition is unavailable"))?;
        let binding = SchemaContractRepository::find(conn, BindingOwner::Execution, execution.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Workflow is missing its output schema binding"))?;
        let mut rendered = build_output_map_result(&definition.definition, context)
            .unwrap_or_else(|| RenderedJson::plain(serde_json::json!({})));
        rendered
            .secret_path_sources
            .extend(context.native_control_sources());
        let (value, secrets) = prepare_bound_workflow_output(binding.output.as_ref(), rendered)?;
        if !secrets.is_empty() {
            let key = encryption_key
                .ok_or_else(|| anyhow::anyhow!("Workflow output encryption is not configured"))?;
            ExecutionSecretValueRepository::replace_entity_with_conn(
                conn,
                ENTITY_EXECUTION_RESULT,
                execution.id,
                &prepare_secret_values(secrets, key)?,
            )
            .await?;
        }
        Self::complete_workflow_with_conn(
            conn,
            execution.id,
            workflow,
            true,
            None,
            Some(value),
            encryption_key,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_keeps_the_highest_ordinal_when_all_items_replay() {
        let context = RecoveryContext {
            selected_task: "iterate".into(),
            reused_tasks: Vec::new(),
            prefix_results: Default::default(),
            prefix_transition_results: Default::default(),
            prefix_variables: None,
            prefix_inquiry: None,
            startup_predecessor: None,
            verified_startup_task: None,
            verified_startup_attempt: None,
            additional_start_tasks: Vec::new(),
            startup_items: Some(serde_json::json!(["east", "west"])),
            reused_items: Default::default(),
            cache_start: None,
            cache_named_predecessors: Vec::new(),
            queue_handoff: false,
            nested_starts: Default::default(),
        };
        let mut views = TaskResultViews::new(Some(&context));
        let mut task = WorkflowTaskMetadata {
            workflow_execution: 7,
            task_name: "iterate".into(),
            triggered_by: None,
            task_index: Some(1),
            task_batch: None,
            retry_count: 1,
            max_retries: 2,
            next_retry_at: None,
            timeout_seconds: None,
            timed_out: false,
            duration_ms: None,
            started_at: None,
            completed_at: None,
        };
        views.insert(&task, 11, serde_json::json!("west"));
        task.retry_count = 0;
        views.insert(&task, 9, serde_json::json!("superseded west"));
        task.task_index = Some(0);
        task.retry_count = 2;
        views.insert(&task, 12, serde_json::json!("east"));
        let (results, origin) = views.finish();
        assert_eq!(results["iterate"], "west");
        assert_eq!(origin, Some(("iterate", Some(11))));
    }
}
