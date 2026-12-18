#[tokio::test]
async fn recovery_atomically_dispatches_suffix_and_retains_original_results() -> Result<()> {
    exercise_recovery_suffix(ExecutionStatus::Failed, false).await
}

#[tokio::test]
async fn recovery_continues_cancelled_workflow_after_unapplied_success() -> Result<()> {
    exercise_recovery_suffix(ExecutionStatus::Cancelled, false).await
}

#[tokio::test]
async fn recovery_repeats_from_failed_suffix_and_skips_both_completed_tasks() -> Result<()> {
    exercise_recovery_suffix(ExecutionStatus::Failed, true).await
}

async fn exercise_recovery_suffix(source_status: ExecutionStatus, repeat: bool) -> Result<()> {
    use attune_common::{
        models::{WorkerStatus, WorkerType},
        repositories::runtime::{CreateWorkerInput, WorkerRepository},
    };
    let fixture = WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [recover]
  - name: recover
    action: adhoc_workflow_delegation_it.consume
    input:
      named: "{{ task.first.data.manifest }}"
      previous: "{{ result().manifest }}"
    next:
      - when: "{{ succeeded() }}"
        do: [last]
  - name: last
    action: adhoc_workflow_delegation_it.consume
    input:
      saved: "{{ task.first.manifest }}"
      from_recovery: "{{ result().receipt }}"
output_map:
  original_manifest: "{{ task.first.manifest }}"
"#,
    )
    .await?;
    let pool = fixture.database.pool();
    let worker = WorkerRepository::create(
        pool,
        CreateWorkerInput {
            name: "recovery-worker".into(),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(WorkerStatus::Active),
            capabilities: None,
            meta: None,
        },
    )
    .await?;

    let recovery = seed_workflow_recovery(&fixture, worker.id, source_status).await?;
    let round_robin = AtomicUsize::new(0);
    let key = "ab".repeat(32);
    let first = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &round_robin,
        &key,
        "recover",
        serde_json::json!({"named":"stable-result", "previous":"stable-result"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker.id,
        first,
        &round_robin,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"receipt":"saved-receipt"}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
    let last = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "last")
        .unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(
        last.config,
        Some(serde_json::json!({"saved":"stable-result", "from_recovery":"saved-receipt"}))
    );
    let (finishing_run, finishing_child) = if repeat {
        advance_recovery_fixture_child(
            pool,
            worker.id,
            last.id,
            &round_robin,
            &key,
            ExecutionStatus::Failed,
            serde_json::json!({"error":"fixture stopped again"}),
        )
        .await?;
        let next = admit_recovery_fixture(pool, recovery.id, "last").await?;
        let child = start_recovery_fixture_suffix(
            &fixture,
            &next,
            &round_robin,
            &key,
            "last",
            serde_json::json!({"saved":"stable-result", "from_recovery":"saved-receipt"}),
        )
        .await?;
        (next.id, child)
    } else {
        (recovery.id, last.id)
    };
    advance_recovery_fixture_child(
        pool,
        worker.id,
        finishing_child,
        &round_robin,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let recovered = ExecutionRepository::find_by_id(pool, finishing_run)
        .await?
        .unwrap();
    assert_eq!(recovered.status, ExecutionStatus::Completed);
    assert_eq!(
        recovered.result.unwrap()["original_manifest"],
        "stable-result"
    );
    assert_eq!(
        ExecutionRepository::find_by_id(pool, fixture.parent.id)
            .await?
            .unwrap()
            .status,
        source_status
    );
    fixture.cleanup().await
}

// Separate the large seed, startup and advancement futures at construction.
// The test exercises the engine on the same stack limit as the service.
fn seed_workflow_recovery(
    fixture: &WorkflowDelegationFixture,
    worker: i64,
    status: ExecutionStatus,
) -> futures::future::BoxFuture<'_, Result<Execution>> {
    Box::pin(async move {
        use attune_common::{
            audit::{
                event_type::execution::REQUESTED, AuditCategory, AuditEventBuilder, AuditOutcome,
                AuditRepository,
            },
            repositories::{
                execution_admission::ExecutionAdmissionRepository as Admission,
                schema_contract::{BindingOwner, SchemaContractRepository},
                schema_type::SchemaTypeRepository,
                workflow::UpdateWorkflowExecutionInput,
            },
        };
        let pool = fixture.database.pool();
        let mut source_tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut source_tx).await?;
        let binding = SchemaContractRepository::find(
            &mut source_tx,
            BindingOwner::Execution,
            fixture.parent.id,
        )
        .await?
        .unwrap();
        let action_ref = "adhoc_workflow_delegation_it.consume";
        let cancelled = status == ExecutionStatus::Cancelled;
        let snapshot: ExecutionExecutableSnapshot = serde_json::from_value(
            binding.static_actions[action_ref]
                .executable_snapshot
                .clone(),
        )?;
        let mut attempts = Vec::new();
        let mut tasks = vec![("first", None)];
        if !cancelled {
            tasks.push(("recover", Some("first".into())));
        }
        for (name, predecessor) in tasks {
            let child = Admission::create_workflow_task_if_absent_pinned_with_conn(
                &mut source_tx,
                CreateExecutionInput {
                    action: Some(snapshot.executable.action.id),
                    action_ref: action_ref.into(),
                    parent: Some(fixture.parent.id),
                    executor: fixture.parent.executor,
                    workflow_task: Some(WorkflowTaskMetadata {
                        workflow_execution: fixture.workflow_execution_id,
                        task_name: name.into(),
                        triggered_by: predecessor,
                        task_index: None,
                        task_batch: None,
                        retry_count: 0,
                        max_retries: 0,
                        next_retry_at: None,
                        timeout_seconds: None,
                        timed_out: false,
                        duration_ms: None,
                        started_at: None,
                        completed_at: None,
                    }),
                    ..Default::default()
                },
                &snapshot,
                fixture.workflow_execution_id,
                name,
                None,
            )
            .await?
            .execution;
            attempts.push(child.id);
        }
        source_tx.commit().await?;
        finish_recovery_fixture_child(
            pool,
            worker,
            attempts[0],
            ExecutionStatus::Completed,
            serde_json::json!({"data":{"manifest":"stable-result"}}),
        )
        .await?;
        if let Some(&failed) = attempts.get(1) {
            finish_recovery_fixture_child(
                pool,
                worker,
                failed,
                ExecutionStatus::Failed,
                serde_json::json!({"error":"fixture stopped"}),
            )
            .await?;
        }
        let mut source_tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut source_tx).await?;
        WorkflowExecutionRepository::update(
            &mut *source_tx,
            fixture.workflow_execution_id,
            UpdateWorkflowExecutionInput {
                status: Some(status),
                completed_tasks: (!cancelled).then_some(vec!["first".into()]),
                failed_tasks: (!cancelled).then_some(vec!["recover".into()]),
                ..Default::default()
            },
        )
        .await?;
        let source = ExecutionRepository::update(
            &mut *source_tx,
            fixture.parent.id,
            UpdateExecutionInput {
                status: Some(status),
                ..Default::default()
            },
        )
        .await?;
        let evidence = WorkflowRecoveryRepository::evidence(&mut source_tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        AuditRepository::insert(
            &mut *source_tx,
            AuditEventBuilder::new(AuditCategory::Execution, REQUESTED, AuditOutcome::Success)
                .resource("executions")
                .resource_id(source.id)
                .actor_identity(fixture.identity_id)
                .actor_token_type("access")
                .build(),
        )
        .await?;
        let candidate =
            WorkflowRecoveryRepository::prove(&mut source_tx, source, evidence, Some("recover"))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let acknowledged = candidate.required_acknowledgements();
        let recovery = WorkflowRecoveryRepository::admit(
            &mut source_tx,
            &candidate,
            fixture.identity_id,
            uuid::Uuid::new_v4(),
            "fixture-recovery",
            &acknowledged,
        )
        .await?;
        source_tx.commit().await?;
        Ok(recovery)
    })
}

fn start_recovery_fixture_suffix<'a>(
    fixture: &'a WorkflowDelegationFixture,
    recovery: &'a Execution,
    round_robin: &'a AtomicUsize,
    key: &'a str,
    expected_task: &'static str,
    expected_config: JsonValue,
) -> futures::future::BoxFuture<'a, Result<i64>> {
    Box::pin(async move {
        use attune_common::repositories::{
            requested_execution_publication::RequestedExecutionPublicationRepository,
            schema_type::SchemaTypeRepository,
        };
        let pool = fixture.database.pool();
        let definition = recovery
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .workflow_definition
            .as_ref()
            .unwrap();
        let claimed = ExecutionRepository::claim_for_scheduling(pool, recovery.id, None)
            .await?
            .unwrap();
        let encryption_key = Some(key);
        let graph = TaskGraph::from_workflow(&serde_json::from_value(definition.definition.clone())?)?;
        for commit in [false, true] {
            let mut tx = pool.begin().await?;
            let context = WorkflowRecoveryRepository::context(&mut tx, claimed.id)
                .await?
                .unwrap();
            let pinned_generation = context.cache_start.as_ref().map(|start| start.generation);
            if context.cache_start.is_some() {
                CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
            } else {
                SchemaTypeRepository::lock_selection(&mut tx).await?;
            }
            let pending = ExecutionScheduler::stage_recovered_workflow(
                &mut tx,
                round_robin,
                1024,
                encryption_key,
                &claimed,
                definition.id,
                &graph,
                serde_json::to_value(&graph)?,
                serde_json::json!({}),
                context,
            )
            .await?
            .unwrap()
            .execution_requests;
            let proof =
                PreparedWorkflowInputPublications::prepare(&mut tx, &pending, encryption_key)
                    .await?;
            proof.ensure_fresh_on(&mut tx).await?;
            if commit {
                // Simulate a lost initial publication after commit. The already
                // admitted child must be eligible for Requested republication.
                tx.commit().await?;
            } else {
                tx.rollback().await?;
                if let Some(generation) = pinned_generation {
                    assert!(sqlx::query_scalar::<_, bool>("SELECT workflow_recovery_cache_generation_pinned($1)")
                        .bind(generation).fetch_one(pool).await?);
                }
                assert!(
                    WorkflowExecutionRepository::find_by_execution(pool, claimed.id)
                        .await?
                        .is_none()
                );
                assert!(ExecutionRepository::find_by_parent(pool, claimed.id)
                    .await?
                    .is_empty());
                assert_eq!(
                    ExecutionRepository::find_by_id(pool, claimed.id)
                        .await?
                        .unwrap()
                        .status,
                    ExecutionStatus::Scheduling
                );
            }
        }

        let children = ExecutionRepository::find_by_parent(pool, claimed.id).await?;
        let [child] = children.as_slice() else {
            anyhow::bail!("expected only the first suffix child")
        };
        assert_eq!(
            child.workflow_task.as_ref().unwrap().task_name,
            expected_task
        );
        assert_eq!(
            child
                .config
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
            expected_config
        );
        let mut tx = pool.begin().await?;
        let proof = RequestedExecutionPublicationRepository::prepare(&mut tx, child, key).await?;
        assert!(proof.is_some());
        tx.rollback().await?;

        Ok(child.id)
    })
}

fn admit_recovery_fixture<'a>(
    pool: &'a PgPool,
    source: i64,
    selected_task: &'static str,
) -> futures::future::BoxFuture<'a, Result<Execution>> {
    Box::pin(async move {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, source)
            .await?
            .unwrap();
        assert!(matches!(
            source.status,
            ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ));
        let actor = source.executor.unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let proof =
            WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some(selected_task))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let acknowledged = proof.required_acknowledgements();
        let next = WorkflowRecoveryRepository::admit(
            &mut tx,
            &proof,
            actor,
            uuid::Uuid::new_v4(),
            "fixture-repeat-recovery",
            &acknowledged,
        )
        .await?;
        tx.commit().await?;
        Ok(next)
    })
}

fn finish_recovery_fixture_child(
    pool: &PgPool,
    worker: i64,
    id: i64,
    status: ExecutionStatus,
    result: JsonValue,
) -> futures::future::BoxFuture<'_, Result<Execution>> {
    Box::pin(async move {
        let mut tx = pool.begin().await?;
        ExecutionRepository::update(
            &mut *tx,
            id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Scheduled),
                worker: Some(worker),
                ..Default::default()
            },
        )
        .await?;
        let claim =
            ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, id, worker, None)
                .await?;
        assert!(attune_common::repositories::delegated_execution::DelegatedExecutionRepository::record_worker_settlement(
            &mut tx, id, worker, claim.delegated_attempt.unwrap(),
        )
        .await?);
        let child = ExecutionRepository::update(
            &mut *tx,
            id,
            UpdateExecutionInput {
                status: Some(status),
                result: Some(result),
                ..Default::default()
            },
        )
        .await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(child)
    })
}

fn advance_recovery_fixture_child<'a>(
    pool: &'a PgPool,
    worker: i64,
    child: i64,
    round_robin: &'a AtomicUsize,
    key: &'a str,
    status: ExecutionStatus,
    result: JsonValue,
) -> futures::future::BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let completed = finish_recovery_fixture_child(pool, worker, child, status, result).await?;
        apply_recovery_fixture_completion(pool, &completed, round_robin, key).await?;
        Ok(())
    })
}

fn apply_recovery_fixture_completion<'a>(
    pool: &'a PgPool,
    completed: &'a Execution,
    round_robin: &'a AtomicUsize,
    key: &'a str,
) -> futures::future::BoxFuture<'a, Result<WorkflowAdvanceOutcome>> {
    Box::pin(async move {
        let mut tx = pool.begin().await?;
        let outcome = ExecutionScheduler::advance_workflow_serialized(
            &mut tx,
            round_robin,
            Some(key),
            completed,
            &SchedulerMetadataCaches::new(),
        )
        .await?;
        tx.commit().await?;
        Ok(outcome)
    })
}

#[tokio::test]
async fn recovery_restores_public_publishes_across_config_changes_and_repeat_recovery() -> Result<()>
{
    use attune_common::repositories::Delete;

    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
vars:
  start_time: null
  label: null
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        publish:
          - start_time: "{{ result().timestamp }}"
            label: "{{ config.label }}"
        do: [middle]
  - name: middle
    action: adhoc_workflow_delegation_it.consume
    input:
      saved_label: "{{ workflow.label }}"
      live_label: "{{ config.label }}"
    next:
      - when: "{{ succeeded() }}"
        publish:
          - label: "{{ config.label }}"
        do: [last]
  - name: last
    action: adhoc_workflow_delegation_it.consume
    input:
      start_time: "{{ workflow.start_time }}"
      label: "{{ workflow.label }}"
output_map:
  start_time: "{{ workflow.start_time }}"
  label: "{{ workflow.label }}"
"#,
    ))
    .await?;
    let pool = fixture.database.pool();
    let counter = AtomicUsize::new(0);
    let key = "ab".repeat(32);
    // Emulate a retained graph written before publish mappings were ordered.
    // Ordinary advancement hashes this original edge into the checkpoint.
    let mut retained = fixture.graph.clone();
    retained.nodes.get_mut("first").unwrap().transitions[0].publish.reverse();
    sqlx::query("UPDATE workflow_execution SET task_graph=$1 WHERE id=$2")
        .bind(serde_json::to_value(retained)?)
        .bind(fixture.workflow_execution_id)
        .execute(pool).await?;
    write_publish_fixture_config(&fixture, "original", false, &key).await?;
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    let succeeded = finish_recovery_fixture_child(
        pool,
        worker,
        first,
        ExecutionStatus::Completed,
        serde_json::json!({"timestamp":"2026-12-13T09:00:00Z"}),
    )
    .await?;
    let first_advance = apply_recovery_fixture_completion(pool, &succeeded, &counter, &key).await?;
    let [original_middle] = &*first_advance.execution_requests else {
        anyhow::bail!("expected one successor of the publishing task");
    };

    write_publish_fixture_config(&fixture, "updated", false, &key).await?;
    let redelivery = apply_recovery_fixture_completion(pool, &succeeded, &counter, &key).await?;
    assert_eq!(redelivery.execution_requests.len(), 1);
    assert_eq!(
        redelivery.execution_requests[0].execution_id,
        original_middle.execution_id
    );
    assert_eq!(
        WorkflowExecutionRepository::find_by_id(pool, fixture.workflow_execution_id)
            .await?
            .unwrap()
            .variables["label"],
        "original"
    );
    advance_recovery_fixture_child(
        pool,
        worker,
        original_middle.execution_id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({"error":"temporarily unavailable"}),
    )
    .await?;

    let recovery = admit_recovery_fixture(pool, fixture.parent.id, "middle").await?;
    let middle = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "middle",
        serde_json::json!({"saved_label":"original", "live_label":"updated"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        middle,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let last = ExecutionRepository::find_by_parent(pool, recovery.id)
        .await?
        .into_iter()
        .find(|child| {
            child
                .workflow_task
                .as_ref()
                .is_some_and(|task| task.task_name == "last")
        })
        .unwrap();
    advance_recovery_fixture_child(
        pool,
        worker,
        last.id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({"error":"further outage"}),
    )
    .await?;

    write_publish_fixture_config(&fixture, "latest", false, &key).await?;
    let repeated = admit_recovery_fixture(pool, recovery.id, "last").await?;
    // The admission owns its checkpoint before any source retention occurs.
    assert!(ExecutionRepository::delete(pool, last.id).await?);
    assert!(ExecutionRepository::delete(pool, fixture.parent.id).await?);
    let retry = start_recovery_fixture_suffix(
        &fixture,
        &repeated,
        &counter,
        &key,
        "last",
        serde_json::json!({"start_time":"2026-12-13T09:00:00Z", "label":"updated"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        retry,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let final_run = ExecutionRepository::find_by_id(pool, repeated.id)
        .await?
        .unwrap();
    assert_eq!(final_run.status, ExecutionStatus::Completed);
    let result = final_run.result.unwrap();
    assert_eq!(result["start_time"], "2026-12-13T09:00:00Z");
    assert_eq!(result["label"], "updated");
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_does_not_checkpoint_a_public_shaped_value_derived_from_protected_config(
) -> Result<()> {
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
vars:
  length: null
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        publish:
          - length: "{{ length(config.label) }}"
        do: [last]
  - name: last
    action: adhoc_workflow_delegation_it.consume
"#,
    ))
    .await?;
    let pool = fixture.database.pool();
    let counter = AtomicUsize::new(0);
    let key = "ab".repeat(32);
    write_publish_fixture_config(&fixture, "fixture-only-protected-input", true, &key).await?;
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let workflow = WorkflowExecutionRepository::find_by_id(pool, fixture.workflow_execution_id)
        .await?
        .unwrap();
    let is_redacted = attune_common::secret_values::is_redaction_marker(&workflow.variables)
        || attune_common::secret_values::is_redaction_marker(&workflow.variables["length"]);
    assert!(is_redacted, "a protected publish must stay encrypted");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM workflow_publish_checkpoint c
         JOIN workflow_task_dispatch d ON d.id=c.successor_dispatch
         WHERE d.workflow_execution=$1",
    )
    .bind(workflow.id)
    .fetch_one(pool)
    .await?;
    assert_eq!(count, 0);
    fixture.cleanup().await
}

fn write_publish_fixture_config<'a>(
    fixture: &'a WorkflowDelegationFixture,
    label: &'a str,
    protected: bool,
    key: &'a str,
) -> futures::future::BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        use attune_common::repositories::{
            component_configuration::ComponentConfigurationRepository, pack::UpdatePackInput,
        };
        let id = fixture
            .parent
            .executable_snapshot
            .as_ref()
            .unwrap()
            .executable
            .action
            .pack;
        let mut tx = fixture.database.pool().begin().await?;
        let pack = PackRepository::update(
            &mut tx,
            id,
            UpdatePackInput {
                conf_schema: Some(
                    serde_json::json!({"label":{"type":"string","secret":protected}}),
                ),
                ..Default::default()
            },
        )
        .await?;
        ComponentConfigurationRepository::patch_pack(
            &mut tx,
            &pack,
            Some(&serde_json::json!({"label":label})),
            &[],
            Some(key),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    })
}

fn start_publish_fixture<'a>(
    fixture: &'a WorkflowDelegationFixture,
    counter: &'a AtomicUsize,
    key: &'a str,
) -> futures::future::BoxFuture<'a, Result<(i64, i64)>> {
    Box::pin(async move {
        use attune_common::{
            audit::{
                event_type::execution::REQUESTED, AuditCategory, AuditEventBuilder, AuditOutcome,
                AuditRepository,
            },
            models::{WorkerStatus, WorkerType},
            repositories::{
                runtime::{CreateWorkerInput, WorkerRepository},
                schema_type::SchemaTypeRepository,
            },
        };
        let pool = fixture.database.pool();
        let worker = WorkerRepository::create(
            pool,
            CreateWorkerInput {
                name: "publish-checkpoint-worker".into(),
                worker_type: WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: Some(WorkerStatus::Active),
                capabilities: None,
                meta: None,
            },
        )
        .await?;
        let mut tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        AuditRepository::insert(
            &mut *tx,
            AuditEventBuilder::new(AuditCategory::Execution, REQUESTED, AuditOutcome::Success)
                .resource("executions")
                .resource_id(fixture.parent.id)
                .actor_identity(fixture.identity_id)
                .actor_token_type("access")
                .build(),
        )
        .await?;
        let mut requests = WorkflowPublications::default();
        let mut completions = Vec::new();
        ExecutionScheduler::dispatch_workflow_task_with_input_plan(
            &mut tx,
            counter,
            &fixture.parent,
            &fixture.workflow_execution_id,
            &fixture.graph.nodes["first"],
            &fixture.context,
            Some(key),
            None,
            &mut requests,
            &mut completions,
            None,
            None,
            None,
        )
        .await?;
        let [first] = &*requests else {
            anyhow::bail!("expected one initial task");
        };
        let inputs =
            PreparedWorkflowInputPublications::prepare(&mut tx, &requests, Some(key)).await?;
        inputs.ensure_fresh_on(&mut tx).await?;
        tx.commit().await?;
        Ok((worker.id, first.execution_id))
    })
}

#[tokio::test]
async fn recovery_resumes_cancelled_nested_workflow_at_its_unfinished_task() -> Result<()> {
    use attune_common::repositories::{schema_type::SchemaTypeRepository, Delete};

    let mut fixture = Box::pin(WorkflowDelegationFixture::create_with_nested_source(
        false,
        false,
        r#"
version: "1.0.0"
cancellation_policy: cancel_running
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.nested
    input:
      label: "{{ config.label }}"
    next:
      - when: "{{ succeeded() }}"
        do: [last]
  - name: last
    action: adhoc_workflow_delegation_it.consume
    input:
      receipt: "{{ task.first.receipt }}"
"#,
        Some(
            r#"
version: "1.0.0"
output:
  receipt: {type: string, required: true}
  succeeded: {type: boolean}
output_map:
  receipt: "{{ task.prepare.receipt }}"
tasks:
  - name: prepare
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [send]
  - name: send
    action: adhoc_workflow_delegation_it.consume
    input:
      label: "{{ parameters.label }}"
      receipt: "{{ task.prepare.receipt }}"
"#,
        ),
    ))
    .await?;
    let pool = fixture.database.pool();
    let counter = AtomicUsize::new(0);
    let key = "35".repeat(32);
    write_publish_fixture_config(&fixture, "original", false, &key).await?;
    fixture
        .context
        .set_pack_config(serde_json::json!({"label":"original"}));
    let (worker, nested) = start_publish_fixture(&fixture, &counter, &key).await?;
    let mut tx = pool.begin().await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    let nested = ExecutionRepository::update(
        &mut *tx,
        nested,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Running),
            started_at: Some(chrono::Utc::now()),
            ..Default::default()
        },
    )
    .await?;
    let definition = nested
        .executable_snapshot
        .as_ref()
        .unwrap()
        .executable
        .workflow_definition
        .as_ref()
        .unwrap();
    let graph = TaskGraph::from_workflow(&serde_json::from_value(definition.definition.clone())?)?;
    let workflow = WorkflowExecutionRepository::create(
        &mut *tx,
        attune_common::repositories::workflow::CreateWorkflowExecutionInput {
            execution: nested.id,
            workflow_def: definition.id,
            task_graph: serde_json::to_value(&graph)?,
            variables: serde_json::json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await?;
    let mut requests = WorkflowPublications::default();
    let mut completions = Vec::new();
    ExecutionScheduler::dispatch_workflow_task_with_input_plan(
        &mut tx,
        &counter,
        &nested,
        &workflow.id,
        &graph.nodes["prepare"],
        &WorkflowContext::new(serde_json::json!({"label":"original"}), HashMap::new()),
        Some(&key),
        None,
        &mut requests,
        &mut completions,
        None,
        None,
        None,
    )
    .await?;
    let prepare = requests[0].execution_id;
    tx.commit().await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        prepare,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"data":{"receipt":"retained"}}),
    )
    .await?;
    let send = ExecutionRepository::find_by_parent(pool, nested.id)
        .await?
        .into_iter()
        .find(|child| {
            child
                .workflow_task
                .as_ref()
                .is_some_and(|task| task.task_name == "send")
        })
        .unwrap();
    let mut tx = pool.begin().await?;
    ExecutionRepository::update(
        &mut *tx,
        send.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Scheduled),
            worker: Some(worker),
            ..Default::default()
        },
    )
    .await?;
    ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, send.id, worker, None)
        .await?;
    WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
        &mut tx,
        workflow.id,
        "operator cancelled",
        Some((ExecutionStatus::Cancelled, None)),
    )
    .await?;
    ExecutionRepository::update(
        &mut *tx,
        send.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await?;
    WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
        &mut tx,
        fixture.workflow_execution_id,
        "operator cancelled",
        Some((ExecutionStatus::Cancelled, None)),
    )
    .await?;
    tx.commit().await?;

    let mut tx = pool.begin().await?;
    let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
        .await?
        .unwrap();
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert!(evidence
        .executions()
        .any(|execution| execution.id == send.id));
    let proof = WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("first"))
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(proof.required_acknowledgements(), vec![send.id]);
    assert_eq!(proof.preview_uncertainty()[0].task, "first / send");
    assert!(proof
        .preview_tasks()
        .iter()
        .any(|task| task.task == "first / prepare" && task.reused_execution_id == Some(prepare)));
    tx.rollback().await?;

    // Cancellation before the new root starts must carry its nested continuation forward.
    let first_recovery = admit_recovery_fixture(pool, fixture.parent.id, "first").await?;
    ExecutionRepository::update(
        pool,
        first_recovery.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await?;
    write_publish_fixture_config(&fixture, "changed", false, &key).await?;
    let recovery = admit_recovery_fixture(pool, first_recovery.id, "first").await?;
    let child = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "first",
        serde_json::json!({"label":"original"}),
    )
    .await?;
    let child = ExecutionRepository::find_by_id(pool, child).await?.unwrap();
    {
        let mut conn = pool.acquire().await?;
        let outer = WorkflowRecoveryRepository::predecessor(&mut conn, recovery.id)
            .await?
            .unwrap();
        let inner = WorkflowRecoveryRepository::predecessor(&mut conn, child.id)
            .await?
            .unwrap();
        assert_eq!(inner.source_execution, nested.id);
        assert_ne!(outer.idempotency_key, inner.idempotency_key);
    }
    let replay = start_recovery_fixture_suffix(
        &fixture,
        &child,
        &counter,
        &key,
        "send",
        serde_json::json!({"label":"original","receipt":"retained"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        replay,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let child = ExecutionRepository::find_by_id(pool, child.id)
        .await?
        .unwrap();
    assert_eq!(child.status, ExecutionStatus::Completed);
    let outcome = apply_recovery_fixture_completion(pool, &child, &counter, &key).await?;
    let [next] = &*outcome.execution_requests else {
        anyhow::bail!("expected the parent workflow to continue");
    };
    advance_recovery_fixture_child(
        pool,
        worker,
        next.execution_id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;
    let suffix = admit_recovery_fixture(pool, recovery.id, "last").await?;
    let final_action = start_recovery_fixture_suffix(
        &fixture,
        &suffix,
        &counter,
        &key,
        "last",
        serde_json::json!({"receipt":"retained"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        final_action,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, suffix.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    // Recovery state has its owner's lifetime even while the source survives.
    assert!(ExecutionRepository::delete(pool, recovery.id).await?);
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_applies_verified_success_at_startup() -> Result<()> {
    use attune_common::repositories::schema_type::SchemaTypeRepository;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    for (terminal, publish) in [(false, true), (true, false), (true, true)] {
        let signer = Ed25519KeyPair::from_seed_unchecked(&[31; 32]).expect("valid fixture key");
        let mut yaml = r#"
version: "1.0.0"
recovery_policies:
  first:
    account: test-merchant
    operation_input: /operation_id
    public_key: VERIFIER_KEY
output_map:
  receipt: "{{ OUTPUT_EXPR }}"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    input:
      operation_id: payment-42
"#
        .replace(
            "VERIFIER_KEY",
            &URL_SAFE_NO_PAD.encode(signer.public_key().as_ref()),
        )
        .replace(
            "OUTPUT_EXPR",
            if terminal && publish {
                "workflow.receipt"
            } else {
                "result().confirmation"
            },
        );
        if publish {
            yaml.push_str(
                r#"    next:
      - when: "{{ succeeded() }}"
        publish: [{ receipt: "{{ result().confirmation }}" }]
"#,
            );
        }
        if !terminal {
            yaml.push_str(
                r#"        do: [archive]
  - name: archive
    action: adhoc_workflow_delegation_it.consume
    input:
      receipt: "{{ workflow.receipt }}"
"#,
            );
        }
        let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
            false, false, &yaml,
        ))
        .await?;
        let counter = AtomicUsize::new(0);
        let key = "43".repeat(32);
        let pool = fixture.database.pool();
        let (worker, attempt) = start_publish_fixture(&fixture, &counter, &key).await?;
        advance_recovery_fixture_child(
            pool,
            worker,
            attempt,
            &counter,
            &key,
            ExecutionStatus::Timeout,
            serde_json::json!({}),
        )
        .await?;

        let mut tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let draft = WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, None)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let [challenge] = draft.required_reconciliation.as_slice() else {
            anyhow::bail!("expected a single provider challenge");
        };
        let issued_at = chrono::Utc::now().timestamp();
        let statement = serde_json::to_vec(&serde_json::json!({
            "challenge": challenge.challenge, "account": challenge.account, "operation": challenge.operation,
            "issued_at": issued_at, "expires_at": issued_at + 300,
            "outcome": {"status": "succeeded", "data": {"confirmation": "merchant-receipt"}},
        }))?;
        let mut message = b"attune:workflow-recovery:outcome:v1\0".to_vec();
        message.extend(&statement);
        let receipt = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(statement),
            URL_SAFE_NO_PAD.encode(signer.sign(&message).as_ref())
        );
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let proof = WorkflowRecoveryRepository::prove_reconciled(
            &mut tx,
            source,
            evidence,
            None,
            &[receipt],
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let recovery = WorkflowRecoveryRepository::admit(
            &mut tx,
            &proof,
            fixture.identity_id,
            uuid::Uuid::new_v4(),
            "verified-startup",
            &[],
        )
        .await?;
        tx.commit().await?;

        if terminal {
            let claimed = ExecutionRepository::claim_for_scheduling(pool, recovery.id, None)
                .await?
                .unwrap();
            let definition = claimed
                .executable_snapshot
                .as_ref()
                .unwrap()
                .executable
                .workflow_definition
                .as_ref()
                .unwrap();
            let mut tx = pool.begin().await?;
            SchemaTypeRepository::lock_selection(&mut tx).await?;
            let context = WorkflowRecoveryRepository::context(&mut tx, claimed.id)
                .await?
                .unwrap();
            let outcome = ExecutionScheduler::stage_recovered_workflow(
                &mut tx,
                &counter,
                1024,
                Some(&key),
                &claimed,
                definition.id,
                &fixture.graph,
                serde_json::to_value(&fixture.graph)?,
                serde_json::json!({}),
                context,
            )
            .await?
            .unwrap();
            assert!(outcome.execution_requests.is_empty());
            tx.commit().await?;
            let execution = ExecutionRepository::find_by_id(pool, recovery.id)
                .await?
                .unwrap();
            assert_eq!(execution.status, ExecutionStatus::Completed);
            assert_eq!(execution.result.unwrap()["receipt"], "merchant-receipt");
            assert!(ExecutionRepository::find_by_parent(pool, recovery.id)
                .await?
                .is_empty());
        } else {
            let archive = start_recovery_fixture_suffix(
                &fixture,
                &recovery,
                &counter,
                &key,
                "archive",
                serde_json::json!({"receipt":"merchant-receipt"}),
            )
            .await?;
            advance_recovery_fixture_child(
                pool,
                worker,
                archive,
                &counter,
                &key,
                ExecutionStatus::Failed,
                serde_json::json!({}),
            )
            .await?;
            let repeated = admit_recovery_fixture(pool, recovery.id, "archive").await?;
            let context =
                WorkflowRecoveryRepository::context(&mut *pool.acquire().await?, repeated.id)
                    .await?
                    .unwrap();
            assert_eq!(
                context.prefix_variables.unwrap()["receipt"],
                "merchant-receipt"
            );
            start_recovery_fixture_suffix(
                &fixture,
                &repeated,
                &counter,
                &key,
                "archive",
                serde_json::json!({"receipt":"merchant-receipt"}),
            )
            .await?;
        }
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovery_preserves_the_taken_path_in_a_conditional_tree() -> Result<()> {
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ result().region == 'west' }}"
        do: [west]
      - when: "{{ result().region == 'east' }}"
        do: [east]
  - name: east
    action: adhoc_workflow_delegation_it.consume
  - name: west
    action: adhoc_workflow_delegation_it.consume
    input:
      region: "{{ result().region }}"
"#,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "32".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"west"}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, fixture.parent.id).await?;
    assert_eq!(children.len(), 2);
    let west = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "west")
        .unwrap();
    advance_recovery_fixture_child(
        pool,
        worker,
        west.id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;

    let mut tx = pool.begin().await?;
    let parent = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
        .await?
        .unwrap();
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &parent)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let proof = WorkflowRecoveryRepository::prove(&mut tx, parent, evidence, Some("west"))
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert!(proof.pruned_tasks.contains("east"));
    tx.rollback().await?;
    let recovery = admit_recovery_fixture(pool, fixture.parent.id, "west").await?;
    let recovered_west = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "west",
        serde_json::json!({"region":"west"}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        recovered_west,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_parent(pool, recovery.id)
            .await?
            .len(),
        1
    );
    assert_eq!(
        ExecutionRepository::find_by_id(pool, recovery.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_can_reach_an_iteration_that_has_never_dispatched() -> Result<()> {
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
vars:
  last_completed: null
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [iterate]
  - name: iterate
    action: adhoc_workflow_delegation_it.consume
    with_items: "{{ ['east', 'west'] }}"
    concurrency: 2
    input:
      region: "{{ item }}"
    next:
      - when: "{{ succeeded() }}"
        publish:
          - last_completed: "{{ result().region }}"
        do: [report]
  - name: report
    action: adhoc_workflow_delegation_it.consume
    input:
      named_region: "{{ task.iterate.region }}"
      last_region: "{{ result().region }}"
      published_region: "{{ workflow.last_completed }}"
"#,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "28".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;
    let recovery = admit_recovery_fixture(pool, fixture.parent.id, "first").await?;
    let recovered_first = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "first",
        fixture.parent.config.clone().unwrap(),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        recovered_first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
    let items: Vec<_> = children
        .iter()
        .filter(|child| child.workflow_task.as_ref().unwrap().task_name == "iterate")
        .collect();
    assert_eq!(items.len(), 2);
    let workflow = WorkflowExecutionRepository::find_by_execution(pool, recovery.id)
        .await?
        .unwrap();
    let mut tx = pool.begin().await?;
    WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
        &mut tx,
        workflow.id,
        "cancel before worker claim",
        Some((ExecutionStatus::Cancelled, None)),
    )
    .await?;
    for item in items {
        ExecutionRepository::update(
            &mut *tx,
            item.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                ..Default::default()
            },
        )
        .await?;
    }
    tx.commit().await?;

    let continued = admit_recovery_fixture(pool, recovery.id, "iterate").await?;
    let claimed = ExecutionRepository::claim_for_scheduling(pool, continued.id, None)
        .await?
        .unwrap();
    let definition = claimed
        .executable_snapshot
        .as_ref()
        .unwrap()
        .executable
        .workflow_definition
        .as_ref()
        .unwrap();
    let mut tx = pool.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
    let context = WorkflowRecoveryRepository::context(&mut tx, claimed.id)
        .await?
        .unwrap();
    assert_eq!(
        context.startup_items.as_ref().unwrap(),
        &serde_json::json!(["east", "west"])
    );
    let outcome = ExecutionScheduler::stage_recovered_workflow(
        &mut tx,
        &counter,
        1024,
        Some(&key),
        &claimed,
        definition.id,
        &fixture.graph,
        serde_json::to_value(&fixture.graph)?,
        serde_json::json!({}),
        context,
    )
    .await?
    .unwrap();
    assert_eq!(outcome.execution_requests.len(), 2);
    let prepared = PreparedWorkflowInputPublications::prepare(
        &mut tx,
        &outcome.execution_requests,
        Some(&key),
    )
    .await?;
    prepared.ensure_fresh_on(&mut tx).await?;
    tx.commit().await?;
    let mut items = ExecutionRepository::find_by_parent(pool, continued.id).await?;
    items.sort_by_key(|child| child.workflow_task.as_ref().unwrap().task_index);
    assert_eq!(items.len(), 2);
    for (index, (item, region)) in items.iter().zip(["east", "west"]).enumerate() {
        assert_eq!(
            item.workflow_task.as_ref().unwrap().task_index,
            Some(index as i32)
        );
        assert_eq!(item.config.as_ref().unwrap()["region"], region);
    }
    advance_recovery_fixture_child(
        pool,
        worker,
        items[1].id,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"west"}),
    )
    .await?;
    let workflow = WorkflowExecutionRepository::find_by_execution(pool, continued.id)
        .await?
        .unwrap();
    let mut tx = pool.begin().await?;
    ExecutionRepository::update(
        &mut *tx,
        items[0].id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Scheduled),
            worker: Some(worker),
            ..Default::default()
        },
    )
    .await?;
    ExecutionRepository::claim_worker_execution_with_attempt(
        &mut tx,
        items[0].id,
        worker,
        None,
    )
    .await?;
    WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
        &mut tx,
        workflow.id,
        "cancel after the first item completed",
        Some((ExecutionStatus::Cancelled, None)),
    )
    .await?;
    ExecutionRepository::update(
        &mut *tx,
        items[0].id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await?;
    tx.commit().await?;
    let mut tx = pool.begin().await?;
    let source = ExecutionRepository::find_by_id_for_update(&mut tx, continued.id)
        .await?
        .unwrap();
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let proof = WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("iterate"))
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let replay_effects: Vec<_> = proof
        .uncertain
        .iter()
        .filter(|attempt| attempt.will_retry_task)
        .map(|attempt| (attempt.execution_id, attempt.item_index))
        .collect();
    assert_eq!(replay_effects, vec![(items[0].id, Some(0))]);
    tx.commit().await?;
    let resumed = admit_recovery_fixture(pool, continued.id, "iterate").await?;
    let replay = start_recovery_fixture_suffix(
        &fixture,
        &resumed,
        &counter,
        &key,
        "iterate",
        serde_json::json!({"region":"east"}),
    )
    .await?;
    let child = ExecutionRepository::find_by_id(pool, replay)
        .await?
        .unwrap();
    assert_eq!(child.workflow_task.as_ref().unwrap().task_index, Some(0));
    advance_recovery_fixture_child(
        pool,
        worker,
        replay,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"east"}),
    )
    .await?;
    let report_config = serde_json::json!({
        "named_region":"west", "last_region":"east", "published_region":"east"
    });
    let report = ExecutionRepository::find_by_parent(pool, resumed.id)
        .await?
        .into_iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "report")
        .unwrap();
    assert_eq!(report.config.as_ref(), Some(&report_config));
    advance_recovery_fixture_child(
        pool,
        worker,
        report.id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;
    let final_run = admit_recovery_fixture(pool, resumed.id, "report").await?;
    let recovered_report = start_recovery_fixture_suffix(
        &fixture,
        &final_run,
        &counter,
        &key,
        "report",
        report_config,
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        recovered_report,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let result = ExecutionRepository::find_by_id(pool, final_run.id)
        .await?
        .unwrap();
    assert_eq!(result.status, ExecutionStatus::Completed);
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_replays_only_failed_items_after_the_iteration_settles() -> Result<()> {
    use attune_common::repositories::{
        native_retry_materialization::NativeRetryMaterializationRepository as Retries,
        workflow_recovery::{RecoveryProofError, RecoveryUnavailable},
        Delete,
    };

    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [iterate]
  - name: iterate
    action: adhoc_workflow_delegation_it.consume
    with_items: "{{ ['east', 'west'] }}"
    concurrency: 2
    retry:
      count: 1
      delay: 0
    input:
      region: "{{ item }}"
    next:
      - when: "{{ succeeded() }}"
        do: [report]
  - name: report
    action: adhoc_workflow_delegation_it.consume
"#,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "28".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let mut items: Vec<_> = ExecutionRepository::find_by_parent(pool, fixture.parent.id)
        .await?
        .into_iter()
        .filter(|child| child.workflow_task.as_ref().unwrap().task_name == "iterate")
        .collect();
    items.sort_by_key(|child| child.workflow_task.as_ref().unwrap().task_index);
    let [east, west] = items.as_slice() else {
        anyhow::bail!("expected two items")
    };
    let east_failure = finish_recovery_fixture_child(
        pool,
        worker,
        east.id,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;
    let workflow = WorkflowExecutionRepository::find_by_execution(pool, fixture.parent.id)
        .await?
        .unwrap();
    let mut tx = pool.begin().await?;
    let prepared = Retries::prepare(&mut tx, &east_failure, &workflow, &key).await?;
    let mut retry_metadata = ad_hoc_retry_metadata(&east_failure);
    retry_metadata.next_retry_at = Some(Utc::now() + chrono::Duration::minutes(10));
    let east_retry = prepared
        .materialize(&mut tx, retry_metadata)
        .await?
        .unwrap();
    prepared.ensure_fresh_on(&mut tx).await?;
    tx.commit().await?;

    let stale = apply_recovery_fixture_completion(pool, &east_failure, &counter, &key).await?;
    assert!(stale.execution_requests.is_empty());
    assert_eq!(
        ExecutionRepository::find_by_id(pool, fixture.parent.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Running
    );
    let completed_west = finish_recovery_fixture_child(
        pool,
        worker,
        west.id,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"west"}),
    )
    .await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        WorkflowExecutionRepository::settled_item_status(&mut tx, workflow.id, "iterate").await?,
        None,
    );
    let during_backoff = ExecutionScheduler::advance_workflow_serialized(
        &mut tx,
        &counter,
        Some(&key),
        &completed_west,
        &SchedulerMetadataCaches::new(),
    )
    .await?;
    assert!(during_backoff.execution_requests.is_empty());
    tx.rollback().await?;

    let timed_out_east = finish_recovery_fixture_child(
        pool,
        worker,
        east_retry.id,
        ExecutionStatus::Timeout,
        serde_json::json!({}),
    )
    .await?;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        WorkflowExecutionRepository::settled_item_status(&mut conn, workflow.id, "iterate").await?,
        Some(ExecutionStatus::Timeout),
    );
    drop(conn);
    apply_recovery_fixture_completion(pool, &timed_out_east, &counter, &key).await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, fixture.parent.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Running,
    );
    apply_recovery_fixture_completion(pool, &completed_west, &counter, &key).await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, fixture.parent.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Failed
    );
    assert_eq!(
        ExecutionRepository::find_by_parent(pool, fixture.parent.id)
            .await?
            .len(),
        4
    );

    let mut tx = pool.begin().await?;
    assert!(ExecutionRepository::delete(&mut *tx, east_retry.id).await?);
    let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
        .await?
        .unwrap();
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert!(matches!(
        WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("iterate")).await,
        Err(RecoveryProofError::Unavailable(
            RecoveryUnavailable::IncompleteAttempts
        )),
    ));
    tx.rollback().await?;

    let recovery = admit_recovery_fixture(pool, fixture.parent.id, "iterate").await?;
    let replay = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "iterate",
        serde_json::json!({"region":"east"}),
    )
    .await?;
    let replayed = finish_recovery_fixture_child(
        pool,
        worker,
        replay,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"east"}),
    )
    .await?;
    let dispatched = apply_recovery_fixture_completion(pool, &replayed, &counter, &key).await?;
    let duplicated = apply_recovery_fixture_completion(pool, &replayed, &counter, &key).await?;
    let [first] = &*dispatched.execution_requests else {
        anyhow::bail!("expected one successor")
    };
    let [second] = &*duplicated.execution_requests else {
        anyhow::bail!("expected one republished successor")
    };
    assert_eq!(first.execution_id, second.execution_id);
    let report = ExecutionRepository::find_by_parent(pool, recovery.id)
        .await?
        .into_iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "report");
    assert!(report.is_some());
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_reconciles_each_iteration_ordinal_before_replay_or_advancement() -> Result<()> {
    use attune_common::repositories::{
        schema_type::SchemaTypeRepository,
        workflow_recovery::{ReconciliationChallenge, RecoveryProofError, RecoveryUnavailable},
    };
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    let signer = Ed25519KeyPair::from_seed_unchecked(&[36; 32]).expect("valid fixture key");
    let yaml = r#"
version: "1.0.0"
recovery_policies:
  iterate:
    account: test-merchant
    operation_input: /payment
    public_key: VERIFIER_KEY
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [iterate]
  - name: iterate
    action: adhoc_workflow_delegation_it.consume
    with_items: "{{ ['east', 'north', 'west'] }}"
    concurrency: 3
    input:
      payment: "{{ item }}"
    next:
      - when: "{{ succeeded() }}"
        publish: [{ receipt: "{{ result().confirmation }}" }]
        do: [report]
  - name: report
    action: adhoc_workflow_delegation_it.consume
    input:
      named: "{{ task.iterate.confirmation }}"
      previous: "{{ result().confirmation }}"
      published: "{{ workflow.receipt }}"
"#
    .replace(
        "VERIFIER_KEY",
        &URL_SAFE_NO_PAD.encode(signer.public_key().as_ref()),
    );
    let sign = |challenge: &ReconciliationChallenge, operation: &str, outcome: JsonValue| {
        let now = Utc::now().timestamp();
        let statement = serde_json::to_vec(&serde_json::json!({
            "challenge": challenge.challenge, "account": challenge.account, "operation": operation,
            "issued_at": now, "expires_at": now + 300, "outcome": outcome,
        }))?;
        let mut message = b"attune:workflow-recovery:outcome:v1\0".to_vec();
        message.extend(&statement);
        Ok::<_, anyhow::Error>(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(statement),
            URL_SAFE_NO_PAD.encode(signer.sign(&message).as_ref())
        ))
    };

    for (replay_north, earlier_admission) in [(false, false), (false, true), (true, false)] {
        let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
            false, false, &yaml,
        ))
        .await?;
        let key = "36".repeat(32);
        let counter = AtomicUsize::new(0);
        let pool = fixture.database.pool();
        let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
        advance_recovery_fixture_child(
            pool,
            worker,
            first,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({"confirmation":"prepared"}),
        )
        .await?;
        let mut items = ExecutionRepository::find_by_parent(pool, fixture.parent.id).await?;
        items.retain(|child| child.workflow_task.as_ref().unwrap().task_name == "iterate");
        items.sort_by_key(|child| child.workflow_task.as_ref().unwrap().task_index);
        let [east, north, west] = items.as_slice() else {
            anyhow::bail!("expected exactly three items")
        };
        for child in [east, north] {
            advance_recovery_fixture_child(
                pool,
                worker,
                child.id,
                &counter,
                &key,
                ExecutionStatus::Timeout,
                serde_json::json!({}),
            )
            .await?;
        }
        advance_recovery_fixture_child(
            pool,
            worker,
            west.id,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({"confirmation":"west-worker"}),
        )
        .await?;

        let mut tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let draft = WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, None)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let [east_challenge, north_challenge] = draft.required_reconciliation.as_slice() else {
            anyhow::bail!("expected two item challenges")
        };
        assert_eq!(
            (east_challenge.execution_id, east_challenge.item_index),
            (east.id, Some(0))
        );
        assert_eq!(
            (north_challenge.execution_id, north_challenge.item_index),
            (north.id, Some(1))
        );
        let east_receipt = sign(
            east_challenge,
            "east",
            serde_json::json!({"status":"succeeded", "data":{"confirmation":"east-provider"}}),
        )?;
        let north_outcome = if replay_north {
            serde_json::json!({"status":"not_applied"})
        } else {
            serde_json::json!({"status":"succeeded", "data":{"confirmation":"north-provider"}})
        };
        let wrong_receipt = sign(north_challenge, "east", north_outcome.clone())?;
        for invalid in [
            vec![east_receipt.clone()],
            vec![east_receipt.clone(), wrong_receipt],
        ] {
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove_reconciled(
                    &mut tx,
                    source.clone(),
                    evidence,
                    None,
                    &invalid
                )
                .await,
                Err(RecoveryProofError::Unavailable(
                    RecoveryUnavailable::InvalidReconciliation
                ))
            ));
        }
        let statements = [east_receipt, sign(north_challenge, "north", north_outcome)?];
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let proof = WorkflowRecoveryRepository::prove_reconciled(
            &mut tx,
            source,
            evidence,
            None,
            &statements,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(
            proof.selected,
            if replay_north { "iterate" } else { "report" }
        );
        assert_eq!(proof.reconciled.len(), 2);
        assert!(proof.uncertain.is_empty());
        if !replay_north {
            let task = proof.tasks.iter().find(|task| task.task == "iterate").unwrap();
            assert_eq!(task.reused_execution_id, Some(west.id));
            assert_eq!(task.transition_execution_id, Some(north.id));
            assert!(task.output_paths.iter().any(|path| path.ends_with("confirmation")));
            assert!(task.transition_output_paths.iter().any(|path| path.ends_with("confirmation")));
        }
        let recovery = WorkflowRecoveryRepository::admit(
            &mut tx,
            &proof,
            fixture.identity_id,
            uuid::Uuid::new_v4(),
            "signed-items",
            &[],
        )
        .await?;
        if !replay_north {
            let context = WorkflowRecoveryRepository::context(&mut tx, recovery.id).await?.unwrap();
            assert_eq!(context.verified_startup_attempt, Some(north.id));
        }
        if earlier_admission {
            sqlx::query("UPDATE workflow_recovery SET reused_transition_attempts=NULL,
                    reused_attempts[array_position(reused_tasks,'iterate')]=$2 WHERE execution=$1")
                .bind(recovery.id).bind(north.id).execute(&mut *tx).await?;
        }
        tx.commit().await?;

        let (prefix, transition_attempt) = if replay_north {
            let replay = start_recovery_fixture_suffix(
                &fixture,
                &recovery,
                &counter,
                &key,
                "iterate",
                serde_json::json!({"payment":"north"}),
            )
            .await?;
            let replayed_item = ExecutionRepository::find_by_id(pool, replay)
                .await?
                .unwrap();
            assert_eq!(
                replayed_item.workflow_task.as_ref().unwrap().task_index,
                Some(1)
            );
            advance_recovery_fixture_child(
                pool,
                worker,
                replay,
                &counter,
                &key,
                ExecutionStatus::Completed,
                serde_json::json!({"confirmation":"north-worker"}),
            )
            .await?;
            let report = ExecutionRepository::find_by_parent(pool, recovery.id)
                .await?
                .into_iter()
                .find(|child| child.workflow_task.as_ref().unwrap().task_name == "report")
                .unwrap();
            assert_eq!(
                report.config,
                Some(
                    serde_json::json!({"named":"west-worker", "previous":"north-worker", "published":"north-worker"})
                )
            );
            (report.id, replay)
        } else {
            (start_recovery_fixture_suffix(&fixture, &recovery, &counter, &key, "report",
                serde_json::json!({"named":"west-worker", "previous":"north-provider", "published":"north-provider"}),
            ).await?, north.id)
        };
        advance_recovery_fixture_child(
            pool,
            worker,
            prefix,
            &counter,
            &key,
            ExecutionStatus::Failed,
            serde_json::json!({}),
        )
        .await?;
        let repeated = admit_recovery_fixture(pool, recovery.id, "report").await?;
        let producers: (i64, i64) = sqlx::query_as(
            "SELECT reused_attempts[array_position(reused_tasks,'iterate')],
                    (reused_transition_attempts->>'iterate')::BIGINT
             FROM workflow_recovery WHERE execution=$1",
        ).bind(repeated.id).fetch_one(pool).await?;
        assert_eq!(producers, (west.id, transition_attempt));
        let confirmation = if replay_north {
            "north-worker"
        } else {
            "north-provider"
        };
        start_recovery_fixture_suffix(&fixture, &repeated, &counter, &key, "report",
            serde_json::json!({"named":"west-worker", "previous":confirmation, "published":confirmation}),
        ).await?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovery_reuses_completed_cache_batches() -> Result<()> {
    for record_count in [1, 2, 3] {
        Box::pin(exercise_completed_cache_recovery(record_count, false, None)).await?;
    }
    Box::pin(exercise_completed_cache_recovery(2, false, Some(ClaimedCacheBatch::SuccessfulRetry))).await?;
    Ok(())
}

#[tokio::test]
async fn recovery_hands_off_an_unfinished_cache_scan() -> Result<()> {
    for record_count in [2, 3, 4, 5, 6] {
        Box::pin(exercise_completed_cache_recovery(record_count, true, None)).await?;
    }
    Box::pin(exercise_completed_cache_recovery(4, true, Some(ClaimedCacheBatch::UnsignedCancelled))).await?;
    Ok(())
}

async fn assert_cache_recovery_start_failed(
    fixture: &WorkflowDelegationFixture,
    recovery: &Execution,
    counter: &AtomicUsize,
    key: &str,
    generation: i64,
) -> Result<()> {
    let pool = fixture.database.pool();
    let claimed = ExecutionRepository::claim_for_scheduling(pool, recovery.id, None).await?.unwrap();
    let mut tx = pool.begin().await?;
    CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
    let context = WorkflowRecoveryRepository::context(&mut tx, recovery.id).await?.unwrap();
    let outcome = ExecutionScheduler::stage_recovered_workflow(
        &mut tx, counter, 1024, Some(key), &claimed, fixture.parent.executable_snapshot
            .as_ref().unwrap().executable.workflow_definition.as_ref().unwrap().id,
        &fixture.graph, serde_json::to_value(&fixture.graph)?, serde_json::json!({}), context,
    ).await?.unwrap();
    assert!(outcome.execution_requests.is_empty());
    tx.commit().await?;
    assert_eq!(ExecutionRepository::find_by_id(pool, recovery.id).await?.unwrap().status, ExecutionStatus::Failed);
    assert!(ExecutionRepository::find_by_parent(pool, recovery.id).await?.is_empty());
    assert!(!sqlx::query_scalar::<_, bool>("SELECT workflow_recovery_cache_generation_pinned($1)")
        .bind(generation).fetch_one(pool).await?);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimedCacheBatch {
    Cancelled,
    UnsignedCancelled,
    Failed,
    ChangedInput,
    ExhaustedRetries,
    SuccessfulRetry,
    LaterSuccess,
    LaterSuccessDirect,
    ImportedSuccess,
    ImportedLaterSuccess,
    VerifiedCompletion,
    VerifiedFinalTask,
}

#[tokio::test]
async fn recovery_preserves_a_successful_cache_batch_after_a_gap() -> Result<()> {
    for case in [ClaimedCacheBatch::LaterSuccess, ClaimedCacheBatch::LaterSuccessDirect] {
        Box::pin(exercise_completed_cache_recovery(4, true, Some(case))).await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovery_imports_a_verified_cache_batch_and_finishes_unread_records() -> Result<()> {
    Box::pin(exercise_completed_cache_recovery(5, true, Some(ClaimedCacheBatch::ImportedSuccess))).await
}

#[tokio::test]
async fn recovery_imports_the_later_cache_batch_while_replaying_the_gap() -> Result<()> {
    Box::pin(exercise_completed_cache_recovery(4, true, Some(ClaimedCacheBatch::ImportedLaterSuccess))).await
}

#[tokio::test]
async fn recovery_finishes_a_cache_scan_without_replaying_a_batch() -> Result<()> {
    for case in [ClaimedCacheBatch::VerifiedCompletion, ClaimedCacheBatch::VerifiedFinalTask] {
        Box::pin(exercise_completed_cache_recovery(4, true, Some(case))).await?;
    }
    Ok(())
}

struct CacheAttemptClaim {
    execution_id: i64,
    attempt: uuid::Uuid,
    ordinal: i32,
    operation: &'static str,
    will_replay: bool,
}

#[tokio::test]
async fn recovery_replays_only_verified_claimed_cache_batches() -> Result<()> {
    for case in [
        ClaimedCacheBatch::Cancelled,
        ClaimedCacheBatch::Failed,
        ClaimedCacheBatch::ChangedInput,
        ClaimedCacheBatch::ExhaustedRetries,
    ] {
        Box::pin(exercise_completed_cache_recovery(4, true, Some(case))).await?;
    }
    Ok(())
}

async fn admit_claimed_cache_batch(
    pool: &PgPool,
    source: i64,
    worker: i64,
    claims: &[CacheAttemptClaim],
    task: &str,
    signer: &ring::signature::Ed25519KeyPair,
    imported_attempts: &[i64],
) -> Result<Execution> {
    use attune_common::repositories::{
        delegated_execution::DelegatedExecutionRepository,
        workflow_recovery::{RecoveryProofError, RecoveryUnavailable},
    };
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    let mut tx = pool.begin().await?;
    if claims.len() > 1 {
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(&mut tx).await?;
    }
    CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
    let source = ExecutionRepository::find_by_id_for_update(&mut tx, source).await?.unwrap();
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert!(matches!(
        WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some(task)).await,
        Err(RecoveryProofError::Unavailable(RecoveryUnavailable::AttemptStillUnsettled)),
    ));
    for (index, claim) in claims.iter().enumerate() {
        assert!(DelegatedExecutionRepository::record_worker_settlement(
            &mut tx, claim.execution_id, worker, claim.attempt,
        ).await?);
        if index + 1 < claims.len() {
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some(task)).await,
                Err(RecoveryProofError::Unavailable(RecoveryUnavailable::AttemptStillUnsettled)),
            ));
        }
    }
    if let [_, .., tail] = claims {
        use sqlx::Acquire;
        let mut expired = (&mut *tx).begin().await?;
        assert!(ExecutionRepository::delete(&mut *expired, tail.execution_id).await?);
        let evidence = WorkflowRecoveryRepository::evidence(&mut expired, &source).await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(matches!(
            WorkflowRecoveryRepository::prove(&mut expired, source.clone(), evidence, Some(task)).await,
            Err(RecoveryProofError::Unavailable(
                RecoveryUnavailable::IncompleteAttempts | RecoveryUnavailable::CancellationBoundaryUnproven,
            )),
        ));
        expired.rollback().await?;
    }
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let preview = WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some(task)).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(preview.required_reconciliation.len(), claims.len());
    for (challenge, claim) in preview.required_reconciliation.iter().zip(claims) {
        assert_eq!(challenge.execution_id, claim.execution_id);
        assert_eq!(challenge.item_index, Some(claim.ordinal));
        assert_eq!(challenge.operation, claim.operation);
        let attempt = preview.uncertain.iter().find(|attempt| attempt.execution_id == claim.execution_id).unwrap();
        assert_eq!(attempt.will_retry_task, claim.will_replay);
    }
    let actor = source.executor.unwrap();
    assert!(WorkflowRecoveryRepository::admit(
        &mut tx, &preview, actor, uuid::Uuid::new_v4(), "unsigned-cache-replay", &[],
    ).await.is_err());

    let issued = Utc::now().timestamp();
    let sign = |challenge: &attune_common::repositories::workflow_recovery::ReconciliationChallenge,
                operation: &str, outcome: JsonValue| -> Result<String> {
        let statement = serde_json::to_vec(&serde_json::json!({
            "challenge": challenge.challenge, "account": challenge.account, "operation": operation,
            "issued_at": issued, "expires_at": issued + 300, "outcome": outcome,
        }))?;
        let mut message = b"attune:workflow-recovery:outcome:v1\0".to_vec();
        message.extend(&statement);
        Ok(format!("{}.{}", URL_SAFE_NO_PAD.encode(statement), URL_SAFE_NO_PAD.encode(signer.sign(&message).as_ref())))
    };
    let mut statements = preview.required_reconciliation.iter().map(|challenge| {
        let outcome = if imported_attempts.contains(&challenge.execution_id) {
            let confirmation = if imported_attempts.len() > 1 {
                format!("verified-batch-{}", challenge.item_index.unwrap())
            } else {
                "verified-batch".to_owned()
            };
            serde_json::json!({"status":"succeeded", "data":{"confirmation":confirmation}})
        } else {
            serde_json::json!({"status":"not_applied"})
        };
        sign(challenge, &challenge.operation, outcome)
    }).collect::<Result<Vec<_>>>()?;
    let first = &preview.required_reconciliation[0];
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let mut invalid = statements.clone();
    invalid[0] = sign(first, "sample-other", serde_json::json!({"status":"not_applied"}))?;
    assert!(matches!(
        WorkflowRecoveryRepository::prove_reconciled(&mut tx, source.clone(), evidence, None, &invalid).await,
        Err(RecoveryProofError::Unavailable(RecoveryUnavailable::InvalidReconciliation)),
    ));
    if imported_attempts.is_empty() {
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        invalid = statements.clone();
        invalid.push(invalid[0].clone());
        assert!(matches!(
            WorkflowRecoveryRepository::prove_reconciled(&mut tx, source.clone(), evidence, None, &invalid).await,
            Err(RecoveryProofError::Unavailable(RecoveryUnavailable::InvalidReconciliation)),
        ));
        if !claims[0].will_replay {
            // The ordinal already has a successful execution. A second
            // outcome cannot supply a competing result for it.
            invalid = statements.clone();
            invalid[0] = sign(first, &first.operation, serde_json::json!({
                "status":"succeeded", "data":{"confirmation":"competing success"},
            }))?;
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove_reconciled(&mut tx, source.clone(), evidence, None, &invalid).await,
                Err(RecoveryProofError::Unavailable(RecoveryUnavailable::InvalidReconciliation)),
            ));
        }
    }
    if claims.len() > 1 {
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(matches!(
            WorkflowRecoveryRepository::prove_reconciled(&mut tx, source.clone(), evidence, Some(task), &statements[..1]).await,
            Err(RecoveryProofError::Unavailable(RecoveryUnavailable::InvalidReconciliation)),
        ));
        statements.reverse();
    }
    let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let proof = WorkflowRecoveryRepository::prove_reconciled(&mut tx, source, evidence, None, &statements).await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    for &imported in imported_attempts {
        assert!(proof.reconciled.iter().any(|fact| fact.execution_id == imported && fact.outcome == "succeeded"));
        assert!(proof.reused_item_attempts().contains(&imported));
    }
    let acknowledgements = proof.required_acknowledgements();
    let expected_acknowledgements = preview.uncertain.iter()
        .filter(|attempt| attempt.will_retry_task && attempt.task != "cached")
        .map(|attempt| attempt.execution_id)
        .collect::<Vec<_>>();
    assert_eq!(acknowledgements, expected_acknowledgements);
    let recovery = WorkflowRecoveryRepository::admit(
        &mut tx, &proof, actor, uuid::Uuid::new_v4(), "signed-cache-replay", &acknowledgements,
    ).await?;
    tx.commit().await?;
    Ok(recovery)
}

async fn exercise_completed_cache_recovery(record_count: i64, interrupted: bool, replay_claimed: Option<ClaimedCacheBatch>) -> Result<()> {
    use attune_common::repositories::pack::UpdatePackInput;
    use attune_common::repositories::native_retry_materialization::NativeRetryMaterializationRepository as Retries;
    use attune_common::repositories::cache::{
        CacheEntryInput, CacheGenerationCleanupOutcome, CacheGenerationRepository,
        CacheIngestRepository, CacheNamespacePolicy, CacheNamespaceRepository, CacheOwnerScope,
        CreateCacheGenerationInput, CreateCacheGenerationResult, CreateCacheNamespaceInput,
    };

    let yaml = r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [cached]
  - name: cached
    action: adhoc_workflow_delegation_it.consume
    permission_set_refs: [standard]
    batch_size: 2
    concurrency: 2
    iterate_cache:
      owner_type: pack
      owner_ref: adhoc_workflow_delegation_it
      namespace: recovery_sample
    input:
      entry: "{{ item }}"
    next:
      - when: "{{ succeeded() }}"
        do: [report]
  - name: report
    action: adhoc_workflow_delegation_it.consume
    input:
      previous: "{{ result().receipt }}"
    next:
      - when: "{{ succeeded() }}"
        do: [notify]
  - name: notify
    action: adhoc_workflow_delegation_it.consume
    input:
      named: "{{ task.cached.receipt }}"
"#;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let verified_final_task = replay_claimed == Some(ClaimedCacheBatch::VerifiedFinalTask);
    let verifies_scan = verified_final_task || replay_claimed == Some(ClaimedCacheBatch::VerifiedCompletion);
    let imports_later_batch = replay_claimed == Some(ClaimedCacheBatch::ImportedLaterSuccess);
    let preserves_later_batch = imports_later_batch || matches!(replay_claimed, Some(
        ClaimedCacheBatch::LaterSuccess | ClaimedCacheBatch::LaterSuccessDirect,
    ));
    let signer = replay_claimed.filter(|case| {
        *case != ClaimedCacheBatch::UnsignedCancelled
            && (!preserves_later_batch || imports_later_batch)
    })
        .map(|_| Ed25519KeyPair::from_seed_unchecked(&[63; 32]).unwrap());
    let fail_materialization = interrupted && record_count == 6;
    let imports_success = replay_claimed == Some(ClaimedCacheBatch::ImportedSuccess);
    let replay_dispatched = interrupted && (record_count == 4 || fail_materialization || imports_success);
    let exhaust_retries = replay_claimed == Some(ClaimedCacheBatch::ExhaustedRetries);
    let publishes = (!interrupted && record_count == 3) || exhaust_retries;
    let successful_retry = (!interrupted && record_count == 2) || exhaust_retries;
    let mut yaml = if interrupted {
        let yaml = yaml.replace("entry: \"{{ item }}\"", "entry: \"{{ item[0].external_id }}\"");
        if replay_dispatched { yaml } else { yaml.replace("concurrency: 2", "concurrency: 1") }
    } else {
        yaml.to_owned()
    };
    if verified_final_task {
        let (tasks, _) = yaml.split_once("  - name: report").unwrap();
        yaml = tasks.replace("        do: [report]", "        publish:\n          - captured: \"{{ result().confirmation }}\"");
        yaml.push_str("output_map:\n  captured: \"{{ workflow.captured }}\"\n  named: \"{{ task.cached.confirmation }}\"\n");
    } else if verifies_scan {
        yaml = yaml
            .replace("        do: [report]", "        publish:\n          - captured: \"{{ result().confirmation }}\"\n        do: [report]")
            .replace("      previous: \"{{ result().receipt }}\"", concat!(
                "      previous: \"{{ result().confirmation }}\"\n",
                "      captured: \"{{ workflow.captured }}\"\n",
                "      named_at_dispatch: \"{{ task.cached.confirmation }}\"",
            ))
            .replace("task.cached.receipt", "task.cached.confirmation");
    }
    if let Some(signer) = &signer {
        yaml.push_str(&format!(
            "recovery_policies:\n  cached:\n    account: test-cache\n    operation_input: /entry\n    public_key: {}\n",
            URL_SAFE_NO_PAD.encode(signer.public_key().as_ref()),
        ));
    }
    if successful_retry {
        yaml = yaml.replace("    concurrency: 2", "    concurrency: 2\n    retry:\n      count: 1\n      delay: 1");
    }
    if replay_claimed == Some(ClaimedCacheBatch::SuccessfulRetry) {
        yaml = yaml.replace("entry: \"{{ item }}\"", "entry: \"{{ item[0].external_id }}\"");
    }
    if preserves_later_batch {
        yaml = yaml.replace("      previous:", "      named_at_dispatch: \"{{ task.cached.receipt }}\"\n      previous:");
    }
    if imports_later_batch {
        yaml = yaml.replace("task.cached.receipt", "task.cached.confirmation");
    }
    if replay_claimed == Some(ClaimedCacheBatch::ChangedInput) {
        yaml = yaml.replace("entry: \"{{ item[0].external_id }}\"", "entry: \"{{ item[0].external_id }}\"\n      marker: \"{{ config.marker }}\"");
    }
    if fail_materialization {
        yaml = yaml.replace(
            "    input:\n      entry:",
            "    worker_selector: \"{{ config.selectors[index] }}\"\n    input:\n      entry:",
        );
    }
    if publishes {
        yaml = yaml
            .replace(
                "        do: [report]",
                concat!(
                    "        publish:\n",
                    "          - captured: \"{{ result().receipt }}\"\n",
                    "          - saved_marker: \"{{ config.marker }}\"\n",
                    "        do: [report]",
                ),
            )
            .replace(
                "      previous:",
                concat!(
                    "      saved_marker: \"{{ workflow.saved_marker }}\"\n",
                    "      live_marker: \"{{ config.marker }}\"\n",
                    "      previous:",
                ),
            )
            .replace("      named:", "      captured: \"{{ workflow.captured }}\"\n      named:");
    }
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(false, false, &yaml)).await?;
    let pool = fixture.database.pool();
    let action = &fixture
        .parent
        .executable_snapshot
        .as_ref()
        .unwrap()
        .executable
        .action;
    let change_config = |config| PackRepository::update(pool, action.pack, UpdatePackInput {
        config: Some(config),
        ..Default::default()
    });
    if replay_claimed == Some(ClaimedCacheBatch::ChangedInput) || publishes {
        change_config(serde_json::json!({"marker":"original"})).await?;
    }
    if fail_materialization {
        change_config(serde_json::json!({"selectors":[{}, {}, {}]})).await?;
    }
    let namespace = CacheNamespaceRepository::create(
        pool,
        CreateCacheNamespaceInput {
            mode: Default::default(),
            owner: CacheOwnerScope::pack(action.pack, Some(action.pack_ref.clone())),
            namespace: "recovery_sample".into(),
            policy: CacheNamespacePolicy::default(),
        },
    )
    .await?;
    let generation_input = CreateCacheGenerationInput {
        namespace: namespace.id,
        client_refresh_id: "recovery-sample".into(),
        expected_active_generation: None,
        expected_chunk_count: 1,
        expected_count: Some(record_count),
        expected_bytes: None,
        checksum_algorithm: None,
        checksum: None,
        source_revision: None,
        created_by: None,
        created_by_execution: None,
    };
    let CreateCacheGenerationResult::Created(generation) =
        CacheGenerationRepository::create_or_get(pool, &generation_input).await?
    else {
        anyhow::bail!("expected a new snapshot")
    };
    CacheIngestRepository::insert_chunk(
        pool,
        generation.id,
        0,
        "original",
        &(0..record_count).map(|index| CacheEntryInput {
            external_id: format!("sample-{index}"),
            value: serde_json::json!({"id": index}),
            source_updated_at: None,
            source_checksum: None,
        }).collect::<Vec<_>>(),
    )
    .await?;
    CacheGenerationRepository::seal(pool, generation.id).await?;
    CacheGenerationRepository::promote(
        pool,
        namespace.id,
        generation.id,
        None,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await?;

    let promote_empty = || async {
    let CreateCacheGenerationResult::Created(replacement) =
        CacheGenerationRepository::create_or_get(
            pool,
            &CreateCacheGenerationInput {
                client_refresh_id: "replacement".into(),
                expected_active_generation: Some(generation.id),
                expected_chunk_count: 0,
                expected_count: Some(0),
                ..generation_input.clone()
            },
        )
        .await?
    else {
        anyhow::bail!("expected a replacement snapshot")
    };
    CacheGenerationRepository::seal(pool, replacement.id).await?;
    CacheGenerationRepository::promote(
        pool,
        namespace.id,
        replacement.id,
        Some(generation.id),
        Utc::now(),
    )
    .await?;
        Ok::<_, anyhow::Error>(())
    };
    let cleanup_config = attune_common::config::CacheRetentionConfig {
        min_traversal_window_seconds: 0,
        ..Default::default()
    };

    let counter = AtomicUsize::new(0);
    let key = "37".repeat(32);
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    let first = finish_recovery_fixture_child(
        pool,
        worker,
        first,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let mut tx = pool.begin().await?;
    CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
    let scan = ExecutionScheduler::advance_workflow_serialized(
        &mut tx,
        &counter,
        Some(&key),
        &first,
        &SchedulerMetadataCaches::new(),
    )
    .await?;
    let batch_count = if record_count <= 2 || (interrupted && !replay_dispatched) { 1 } else { 2 };
    assert_eq!(scan.execution_requests.len(), batch_count);
    tx.commit().await?;
    let first_batch = scan.execution_requests[0].execution_id;
    if fail_materialization {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
        WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
            &mut tx, fixture.workflow_execution_id, "cancel before the first two batches are claimed",
            Some((ExecutionStatus::Cancelled, None)),
        ).await?;
        for batch in &*scan.execution_requests {
            ExecutionRepository::update(&mut *tx, batch.execution_id, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled), ..Default::default()
            }).await?;
        }
        tx.commit().await?;
        let recovery = admit_recovery_fixture(pool, fixture.parent.id, "cached").await?;
        change_config(serde_json::json!({"selectors":[{}, false, {}]})).await?;
        assert_cache_recovery_start_failed(&fixture, &recovery, &counter, &key, generation.id).await?;
        return fixture.cleanup().await;
    }
    if interrupted && record_count == 2 {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
        WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
            &mut tx, fixture.workflow_execution_id, "cancel before any batch was claimed",
            Some((ExecutionStatus::Cancelled, None)),
        ).await?;
        ExecutionRepository::update(&mut *tx, first_batch, UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled), ..Default::default()
        }).await?;
        tx.commit().await?;
        let recovery = admit_recovery_fixture(pool, fixture.parent.id, "cached").await?;
        assert!(CacheNamespaceRepository::tombstone(pool, namespace.id).await?);
        let claimed = ExecutionRepository::claim_for_scheduling(pool, recovery.id, None).await?.unwrap();
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
        let context = WorkflowRecoveryRepository::context(&mut tx, recovery.id).await?.unwrap();
        assert_eq!(context.cache_start.as_ref().unwrap().next_batch_index, 0);
        let outcome = ExecutionScheduler::stage_recovered_workflow(
            &mut tx, &counter, 1024, Some(&key), &claimed, fixture.parent.executable_snapshot
                .as_ref().unwrap().executable.workflow_definition.as_ref().unwrap().id,
            &fixture.graph, serde_json::to_value(&fixture.graph)?, serde_json::json!({}), context,
        ).await?.unwrap();
        assert!(outcome.execution_requests.is_empty());
        assert_eq!(outcome.completed_children.len(), 1);
        tx.commit().await?;
        assert_eq!(ExecutionRepository::find_by_id(pool, recovery.id).await?.unwrap().status, ExecutionStatus::Failed);
        assert!(!sqlx::query_scalar::<_, bool>("SELECT workflow_recovery_cache_generation_pinned($1)")
            .bind(generation.id).fetch_one(pool).await?);
        return fixture.cleanup().await;
    }
    if verifies_scan {
        let later = scan.execution_requests[1].execution_id;
        if !verified_final_task {
            finish_recovery_fixture_child(
                pool, worker, later, ExecutionStatus::Completed,
                serde_json::json!({"confirmation":"later-batch"}),
            ).await?;
        }
        let mut stop = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut stop).await?;
        let mut claims = Vec::new();
        for (ordinal, (execution_id, operation)) in [(first_batch, "sample-0"), (later, "sample-2")]
            .into_iter().take(if verified_final_task { 2 } else { 1 }).enumerate()
        {
            ExecutionRepository::update(&mut *stop, execution_id, UpdateExecutionInput {
                status: Some(ExecutionStatus::Scheduled), worker: Some(worker), ..Default::default()
            }).await?;
            let claim = ExecutionRepository::claim_worker_execution_with_attempt(&mut stop, execution_id, worker, None).await?;
            claims.push(CacheAttemptClaim {
                execution_id, attempt: claim.delegated_attempt.unwrap(), ordinal: i32::try_from(ordinal)?,
                operation, will_replay: true,
            });
        }
        WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
            &mut stop, fixture.workflow_execution_id, "cancel after cache batches were claimed",
            Some((ExecutionStatus::Cancelled, None)),
        ).await?;
        for claim in &claims {
            ExecutionRepository::update(&mut *stop, claim.execution_id, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled), ..Default::default()
            }).await?;
        }
        stop.commit().await?;
        let imported = claims.iter().map(|claim| claim.execution_id).collect::<Vec<_>>();
        let admitted = admit_claimed_cache_batch(
            pool, fixture.parent.id, worker, &claims, "cached", signer.as_ref().unwrap(), &imported,
        ).await?;
        promote_empty().await?;
        assert!(matches!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Dropped { records: 4, .. },
        ));
        if verified_final_task {
            let claimed = ExecutionRepository::claim_for_scheduling(pool, admitted.id, None).await?.unwrap();
            let definition = fixture.parent.executable_snapshot.as_ref().unwrap()
                .executable.workflow_definition.as_ref().unwrap();
            let mut tx = pool.begin().await?;
            let context = WorkflowRecoveryRepository::context(&mut tx, admitted.id).await?.unwrap();
            assert!(context.cache_start.is_none());
            assert_eq!(context.verified_startup_attempt, Some(later));
            let outcome = ExecutionScheduler::stage_recovered_workflow(
                &mut tx, &counter, 1024, Some(&key), &claimed, definition.id, &fixture.graph,
                serde_json::to_value(&fixture.graph)?, serde_json::json!({}), context,
            ).await?.unwrap();
            assert!(outcome.execution_requests.is_empty());
            assert!(outcome.completed_children.is_empty());
            tx.commit().await?;
            let execution = ExecutionRepository::find_by_id(pool, admitted.id).await?.unwrap();
            assert_eq!(execution.status, ExecutionStatus::Completed);
            let result = execution.result.unwrap();
            assert_eq!(result["captured"], "verified-batch-1");
            assert_eq!(result["named"], "verified-batch-1");
            assert!(ExecutionRepository::find_by_parent(pool, admitted.id).await?.is_empty());
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM workflow_log_outbox logs
                 JOIN workflow_execution workflow ON workflow.id = logs.workflow_execution
                 WHERE workflow.execution = $1 AND logs.kind = 'seal')",
            ).bind(admitted.id).fetch_one(pool).await?);
        } else {
            ExecutionRepository::update(pool, admitted.id, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled), ..Default::default()
            }).await?;
            let recovery = admit_recovery_fixture(pool, admitted.id, "report").await?;
            let input = serde_json::json!({
                "previous":"verified-batch", "captured":"verified-batch", "named_at_dispatch":"later-batch"
            });
            let report = start_recovery_fixture_suffix(
                &fixture, &recovery, &counter, &key, "report", input.clone(),
            ).await?;
            let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
            assert_eq!(children.len(), 1);
            advance_recovery_fixture_child(
                pool, worker, report, &counter, &key, ExecutionStatus::Failed, serde_json::json!({}),
            ).await?;
            let repeated = admit_recovery_fixture(pool, recovery.id, "report").await?;
            start_recovery_fixture_suffix(&fixture, &repeated, &counter, &key, "report", input).await?;
        }
        return fixture.cleanup().await;
    }
    if preserves_later_batch {
        let later = scan.execution_requests[1].execution_id;
        let retained_name = if imports_later_batch { "verified-batch" } else { "retained-later-batch" };
        if !imports_later_batch {
            finish_recovery_fixture_child(
                pool, worker, later, ExecutionStatus::Completed,
                serde_json::json!({"receipt":retained_name}),
            ).await?;
        }
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
        let claim = if imports_later_batch {
            ExecutionRepository::update(&mut *tx, later, UpdateExecutionInput {
                status: Some(ExecutionStatus::Scheduled), worker: Some(worker), ..Default::default()
            }).await?;
            let claim = ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, later, worker, None).await?;
            ExecutionRepository::update(&mut *tx, later, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled), ..Default::default()
            }).await?;
            Some(CacheAttemptClaim {
                execution_id: later,
                attempt: claim.delegated_attempt.unwrap(),
                ordinal: 1,
                operation: "sample-2",
                will_replay: true,
            })
        } else {
            None
        };
        WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
            &mut tx, fixture.workflow_execution_id, "cancel with first batch unclaimed",
            Some((ExecutionStatus::Cancelled, None)),
        ).await?;
        ExecutionRepository::update(&mut *tx, first_batch, UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled), ..Default::default()
        }).await?;
        tx.commit().await?;

        let mut recovery = if let Some(claim) = claim {
            admit_claimed_cache_batch(pool, fixture.parent.id, worker, &[claim], "cached", signer.as_ref().unwrap(), &[later]).await?
        } else {
            let mut preview = pool.begin().await?;
            CacheEntryRepository::protect_recovery_pin(&mut preview).await?;
            let source = ExecutionRepository::find_by_id_for_update(&mut preview, fixture.parent.id).await?.unwrap();
            let evidence = WorkflowRecoveryRepository::evidence(&mut preview, &source).await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let proof = WorkflowRecoveryRepository::prove(&mut preview, source, evidence, Some("cached")).await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(proof.reused_item_attempts(), vec![later]);
            preview.rollback().await?;
            admit_recovery_fixture(pool, fixture.parent.id, "cached").await?
        };
        let pending = start_recovery_fixture_suffix(
            &fixture, &recovery, &counter, &key, "cached", serde_json::json!({"entry":"sample-0"}),
        ).await?;
        let workflow = WorkflowExecutionRepository::find_by_execution(pool, recovery.id).await?.unwrap();
        let mut stop = pool.begin().await?;
        CacheEntryRepository::protect_recovery_pin(&mut stop).await?;
        WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
            &mut stop, workflow.id, "cancel the linked run before its replay starts",
            Some((ExecutionStatus::Cancelled, None)),
        ).await?;
        ExecutionRepository::update(&mut *stop, pending, UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled), ..Default::default()
        }).await?;
        stop.commit().await?;

        recovery = admit_recovery_fixture(pool, recovery.id, "cached").await?;
        promote_empty().await?;
        assert_eq!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Ineligible,
        );
        let replayed = start_recovery_fixture_suffix(
            &fixture, &recovery, &counter, &key, "cached", serde_json::json!({"entry":"sample-0"}),
        ).await?;
        let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].workflow_task.as_ref().unwrap().task_index, Some(0));
        let witness: (i64, i64, Option<i64>) = sqlx::query_as(
            "SELECT ordinal, execution, dispatch FROM workflow_cache_batch_witness WHERE recovery=$1",
        ).bind(recovery.id).fetch_one(pool).await?;
        assert_eq!(witness, (1, later, None));

        advance_recovery_fixture_child(
            pool, worker, replayed, &counter, &key, ExecutionStatus::Completed,
            serde_json::json!({"receipt":"from-replayed-gap"}),
        ).await?;
        let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
        let report = children.iter().find(|child| child.workflow_task.as_ref().unwrap().task_name == "report").unwrap();
        let report_inputs = serde_json::json!({
            "previous":"from-replayed-gap", "named_at_dispatch":retained_name
        });
        assert_eq!(report.config.as_ref(), Some(&report_inputs));
        if replay_claimed == Some(ClaimedCacheBatch::LaterSuccessDirect) {
            advance_recovery_fixture_child(
                pool, worker, report.id, &counter, &key, ExecutionStatus::Completed, serde_json::json!({}),
            ).await?;
            let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
            let notify = children.iter().find(|child| child.workflow_task.as_ref().unwrap().task_name == "notify").unwrap();
            assert_eq!(notify.config, Some(serde_json::json!({"named":retained_name})));
            return fixture.cleanup().await;
        }
        advance_recovery_fixture_child(
            pool, worker, report.id, &counter, &key, ExecutionStatus::Failed, serde_json::json!({}),
        ).await?;
        let downstream = admit_recovery_fixture(pool, recovery.id, "report").await?;
        assert!(matches!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Dropped { records: 4, .. },
        ));
        let report = start_recovery_fixture_suffix(
            &fixture, &downstream, &counter, &key, "report",
            report_inputs,
        ).await?;
        advance_recovery_fixture_child(
            pool, worker, report, &counter, &key, ExecutionStatus::Completed, serde_json::json!({}),
        ).await?;
        let children = ExecutionRepository::find_by_parent(pool, downstream.id).await?;
        let notify = children.iter().find(|child| child.workflow_task.as_ref().unwrap().task_name == "notify").unwrap();
        assert_eq!(notify.config, Some(serde_json::json!({"named":retained_name})));
        advance_recovery_fixture_child(
            pool, worker, notify.id, &counter, &key, ExecutionStatus::Failed, serde_json::json!({}),
        ).await?;
        let last = admit_recovery_fixture(pool, downstream.id, "notify").await?;
        start_recovery_fixture_suffix(
            &fixture, &last, &counter, &key, "notify", serde_json::json!({"named":retained_name}),
        ).await?;
        return fixture.cleanup().await;
    }
    let named_receipt = if batch_count == 2 && !interrupted {
        let batch = finish_recovery_fixture_child(
            pool, worker, scan.execution_requests[1].execution_id, ExecutionStatus::Completed,
            serde_json::json!({"receipt":"last-created-batch"}),
        ).await?;
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        let advance = ExecutionScheduler::advance_workflow_serialized(
            &mut tx, &counter, Some(&key), &batch, &SchedulerMetadataCaches::new(),
        ).await?;
        assert!(advance.execution_requests.is_empty());
        tx.commit().await?;
        "last-created-batch"
    } else {
        "from-snapshot"
    };
    let mut reused_claim = None;
    let completing_batch = if successful_retry {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        if exhaust_retries || replay_claimed == Some(ClaimedCacheBatch::SuccessfulRetry) {
            ExecutionRepository::update(&mut *tx, first_batch, UpdateExecutionInput {
                status: Some(ExecutionStatus::Scheduled), worker: Some(worker), ..Default::default()
            }).await?;
            let claim = ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, first_batch, worker, None).await?;
            reused_claim = Some(CacheAttemptClaim {
                execution_id: first_batch,
                attempt: claim.delegated_attempt.unwrap(),
                ordinal: 0,
                operation: "sample-0",
                will_replay: false,
            });
        }
        let failed = ExecutionRepository::update(&mut *tx, first_batch, UpdateExecutionInput {
            status: Some(ExecutionStatus::Failed), ..Default::default()
        }).await?;
        let workflow = WorkflowExecutionRepository::find_by_id(&mut *tx, fixture.workflow_execution_id)
            .await?.unwrap();
        let prepared = Retries::prepare(&mut tx, &failed, &workflow, &key).await?;
        let retry = prepared.materialize(&mut tx, ad_hoc_retry_metadata(&failed))
            .await?.unwrap();
        prepared.ensure_fresh_on(&mut tx).await?;
        tx.commit().await?;
        retry.id
    } else {
        first_batch
    };
    let batch = finish_recovery_fixture_child(
        pool,
        worker,
        completing_batch,
        ExecutionStatus::Completed,
        serde_json::json!({"receipt":"from-snapshot"}),
    )
    .await?;
    if interrupted {
        let status = if exhaust_retries || imports_success || matches!(replay_claimed, Some(ClaimedCacheBatch::Failed | ClaimedCacheBatch::ChangedInput)) {
            ExecutionStatus::Failed
        } else {
            ExecutionStatus::Cancelled
        };
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        let mut claims: Vec<_> = reused_claim.into_iter().collect();
        let failed_source = exhaust_retries || imports_success || replay_claimed == Some(ClaimedCacheBatch::Failed);
        if replay_dispatched {
            let child = scan.execution_requests[1].execution_id;
            if replay_claimed.is_some() {
                ExecutionRepository::update(&mut *tx, child, UpdateExecutionInput {
                    status: Some(ExecutionStatus::Scheduled), worker: Some(worker), ..Default::default()
                }).await?;
                let claim = ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, child, worker, None).await?;
                claims.push(CacheAttemptClaim {
                    execution_id: child,
                    attempt: claim.delegated_attempt.unwrap(),
                    ordinal: 1,
                    operation: "sample-2",
                    will_replay: true,
                });
            }
            let stopped = ExecutionRepository::update(&mut *tx, child, UpdateExecutionInput {
                status: Some(status), ..Default::default()
            }).await?;
            let stopped = if exhaust_retries {
                let sibling = ExecutionScheduler::advance_workflow_serialized(
                    &mut tx, &counter, Some(&key), &batch, &SchedulerMetadataCaches::new(),
                ).await?;
                assert!(sibling.execution_requests.is_empty());
                assert!(sibling.completed_execution.is_none());
                let workflow = WorkflowExecutionRepository::find_by_id(&mut *tx, fixture.workflow_execution_id)
                    .await?.unwrap();
                assert_eq!(workflow.status, ExecutionStatus::Running);
                let prepared = Retries::prepare(&mut tx, &stopped, &workflow, &key).await?;
                let retry = prepared.materialize(&mut tx, ad_hoc_retry_metadata(&stopped))
                    .await?.unwrap();
                prepared.ensure_fresh_on(&mut tx).await?;
                ExecutionRepository::update(&mut *tx, retry.id, UpdateExecutionInput {
                    status: Some(ExecutionStatus::Scheduled), worker: Some(worker), ..Default::default()
                }).await?;
                let claim = ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, retry.id, worker, None).await?;
                claims.push(CacheAttemptClaim {
                    execution_id: retry.id,
                    attempt: claim.delegated_attempt.unwrap(),
                    ordinal: 1,
                    operation: "sample-2",
                    will_replay: true,
                });
                ExecutionRepository::update(&mut *tx, retry.id, UpdateExecutionInput {
                    status: Some(ExecutionStatus::Timeout), ..Default::default()
                }).await?
            } else {
                stopped
            };
            if failed_source {
                let advance = ExecutionScheduler::advance_workflow_serialized(
                    &mut tx, &counter, Some(&key), &stopped, &SchedulerMetadataCaches::new(),
                ).await?;
                assert!(advance.execution_requests.is_empty());
            }
        }
        if !failed_source {
            WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
                &mut tx, fixture.workflow_execution_id, "cancel between cache batches",
                Some((ExecutionStatus::Cancelled, None)),
            ).await?;
        }
        tx.commit().await?;

        let mut check = pool.begin().await?;
        assert!(WorkflowRecoveryRepository::may_pin_cache(&mut check, fixture.parent.id).await?);
        if replay_claimed == Some(ClaimedCacheBatch::UnsignedCancelled) {
            CacheEntryRepository::protect_recovery_pin(&mut check).await?;
            let source = ExecutionRepository::find_by_id_for_update(&mut check, fixture.parent.id)
                .await?.unwrap();
            let evidence = WorkflowRecoveryRepository::evidence(&mut check, &source).await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let proof = WorkflowRecoveryRepository::prove(&mut check, source, evidence, Some("cached"))
                .await.map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(proof.required_reconciliation.is_empty());
            assert_eq!(proof.required_acknowledgements(), vec![claims[0].execution_id]);
        }
        check.rollback().await?;
        let mut recovery = if claims.is_empty() || signer.is_none() {
            admit_recovery_fixture(pool, fixture.parent.id, "cached").await?
        } else {
            admit_claimed_cache_batch(
                pool, fixture.parent.id, worker, &claims, "cached", signer.as_ref().unwrap(),
                imports_success.then(|| claims[0].execution_id).as_slice(),
            ).await?
        };
        if replay_claimed == Some(ClaimedCacheBatch::ChangedInput) {
            let unclaimed = start_recovery_fixture_suffix(
                &fixture, &recovery, &counter, &key, "cached",
                serde_json::json!({"entry":"sample-2", "marker":"original"}),
            ).await?;
            let workflow = WorkflowExecutionRepository::find_by_execution(pool, recovery.id).await?.unwrap();
            let mut stop = pool.begin().await?;
            CacheEntryRepository::protect_recovery_pin(&mut stop).await?;
            WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
                &mut stop, workflow.id, "cancel the replay before a worker claims it",
                Some((ExecutionStatus::Cancelled, None)),
            ).await?;
            ExecutionRepository::update(&mut *stop, unclaimed, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled), ..Default::default()
            }).await?;
            stop.commit().await?;
            recovery = admit_recovery_fixture(pool, recovery.id, "cached").await?;
            change_config(serde_json::json!({"marker":"changed"})).await?;
            assert_cache_recovery_start_failed(&fixture, &recovery, &counter, &key, generation.id).await?;
            return fixture.cleanup().await;
        }
        if record_count == 5 && !imports_success {
            let mut tx = pool.begin().await?;
            ExecutionRepository::update(&mut *tx, recovery.id, UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                ..Default::default()
            }).await?;
            tx.commit().await?;
            assert!(!sqlx::query_scalar::<_, bool>("SELECT workflow_recovery_cache_generation_pinned($1)")
                .bind(generation.id).fetch_one(pool).await?);
            recovery = admit_recovery_fixture(pool, recovery.id, "cached").await?;
            let next_batch = start_recovery_fixture_suffix(
                &fixture, &recovery, &counter, &key, "cached",
                serde_json::json!({"entry":"sample-2"}),
            ).await?;
            finish_recovery_fixture_child(
                pool, worker, next_batch, ExecutionStatus::Completed, serde_json::json!({}),
            ).await?;
            let workflow = WorkflowExecutionRepository::find_by_execution(pool, recovery.id).await?.unwrap();
            let mut tx = pool.begin().await?;
            CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
            WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
                &mut tx, workflow.id, "interrupt the linked scan",
                Some((ExecutionStatus::Cancelled, None)),
            ).await?;
            tx.commit().await?;
            recovery = admit_recovery_fixture(pool, recovery.id, "cached").await?;
        }

        promote_empty().await?;
        assert!(CacheGenerationRepository::select_cleanup_candidates(pool, 100).await?
            .iter().all(|candidate| candidate.id != generation.id));
        assert_eq!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Ineligible,
        );
        let next_index = if record_count == 5 { 2 } else { 1 };
        let tail = start_recovery_fixture_suffix(
            &fixture, &recovery, &counter, &key, "cached",
            serde_json::json!({"entry":format!("sample-{}", next_index * 2)}),
        ).await?;
        let tail = ExecutionRepository::find_by_id(pool, tail).await?.unwrap();
        let metadata = tail.workflow_task.as_ref().unwrap();
        assert_eq!(metadata.task_index, Some(next_index));
        if imports_success {
            let mut inspect = pool.begin().await?;
            let context = WorkflowRecoveryRepository::context(&mut inspect, recovery.id).await?.unwrap();
            let (ordinal, retained) = context.cache_start.as_ref().unwrap().last_reused_result().unwrap();
            assert_eq!(ordinal, 1);
            assert_eq!(retained.value["confirmation"], "verified-batch");
            inspect.rollback().await?;
        }
        if exhaust_retries {
            assert_eq!(metadata.max_retries, 1);
            assert_eq!(tail.retry_count, 0);
            assert!(tail.original_execution.is_none());
        }
        assert_eq!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Ineligible,
        );
        let tail = finish_recovery_fixture_child(
            pool, worker, tail.id, ExecutionStatus::Completed,
            serde_json::json!({"receipt":"from-original-tail"}),
        ).await?;
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        let advance = ExecutionScheduler::advance_workflow_serialized(
            &mut tx, &counter, Some(&key), &tail, &SchedulerMetadataCaches::new(),
        ).await?;
        let [report] = &*advance.execution_requests else {
            anyhow::bail!("expected a successor after resuming the cache tail");
        };
        let report_inputs = |live_marker: &str| {
            if publishes {
                serde_json::json!({"previous":"from-original-tail", "saved_marker":"original", "live_marker":live_marker})
            } else {
                serde_json::json!({"previous":"from-original-tail"})
            }
        };
        assert_eq!(report.config, Some(report_inputs("original")));
        tx.commit().await?;
        if publishes {
            change_config(serde_json::json!({"marker":"changed"})).await?;
        }
        advance_recovery_fixture_child(
            pool, worker, report.execution_id, &counter, &key,
            ExecutionStatus::Failed, serde_json::json!({}),
        ).await?;
        let repeated = admit_recovery_fixture(pool, recovery.id, "report").await?;
        assert!(matches!(
            CacheGenerationRepository::drop_if_cleanup_eligible(pool, generation.id, &cleanup_config).await?,
            CacheGenerationCleanupOutcome::Dropped { records, .. } if records == record_count as u64
        ));
        let repeated_report = start_recovery_fixture_suffix(
            &fixture, &repeated, &counter, &key, "report",
            report_inputs("changed"),
        ).await?;
        if exhaust_retries || imports_success {
            advance_recovery_fixture_child(
                pool, worker, repeated_report, &counter, &key,
                ExecutionStatus::Failed, serde_json::json!({}),
            ).await?;
            let after_reclamation = admit_recovery_fixture(pool, repeated.id, "report").await?;
            start_recovery_fixture_suffix(
                &fixture, &after_reclamation, &counter, &key, "report",
                report_inputs("changed"),
            ).await?;
        }
        return fixture.cleanup().await;
    }
    if batch_count == 2 {
        let witnesses: Vec<(i64, Option<String>, String, i32)> = sqlx::query_as(
            "SELECT batch.ordinal, batch.start_after, batch.end_at, batch.record_count
             FROM workflow_cache_batch_witness batch JOIN workflow_cache_iteration iteration
               ON iteration.id=batch.iteration
             WHERE iteration.workflow_execution=$1 AND iteration.task_name='cached'
             ORDER BY batch.ordinal",
        )
        .bind(fixture.workflow_execution_id)
        .fetch_all(pool)
        .await?;
        assert_eq!(witnesses, vec![
            (0, None, "sample-1".into(), 2),
            (1, Some("sample-1".into()), "sample-2".into(), 1),
        ]);
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        let redelivery = ExecutionScheduler::advance_workflow_serialized(
            &mut tx, &counter, Some(&key), &first, &SchedulerMetadataCaches::new(),
        ).await?;
        assert!(redelivery.execution_requests.is_empty());
        tx.commit().await?;
        assert_eq!(ExecutionRepository::find_by_id(pool, fixture.parent.id).await?.unwrap().status, ExecutionStatus::Running);
    }
    let mut tx = pool.begin().await?;
    CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
    let advance = ExecutionScheduler::advance_workflow_serialized(
        &mut tx,
        &counter,
        Some(&key),
        &batch,
        &SchedulerMetadataCaches::new(),
    )
    .await?;
    let [report] = &*advance.execution_requests else {
        anyhow::bail!("expected the cache successor")
    };
    tx.commit().await?;
    if publishes {
        change_config(serde_json::json!({"marker":"changed"})).await?;
        let other_batch = ExecutionRepository::find_by_id(pool, scan.execution_requests[1].execution_id)
            .await?
            .unwrap();
        for (driver, expected_successor) in [(&batch, Some(report.execution_id)), (&other_batch, None)] {
            let mut tx = pool.begin().await?;
            CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
            let redelivery = ExecutionScheduler::advance_workflow_serialized(
                &mut tx, &counter, Some(&key), driver, &SchedulerMetadataCaches::new(),
            ).await?;
            assert_eq!(redelivery.execution_requests.len(), usize::from(expected_successor.is_some()));
            assert_eq!(redelivery.execution_requests.first().map(|child| child.execution_id), expected_successor);
            tx.commit().await?;
        }
    }
    advance_recovery_fixture_child(
        pool,
        worker,
        report.execution_id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;

    if reused_claim.is_none() {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation).await?;
        if record_count == 1 {
            sqlx::query("UPDATE workflow_cache_iteration SET scanned_count=2 WHERE workflow_execution=$1 AND task_name='cached'")
                .bind(fixture.workflow_execution_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE execution SET workflow_task=jsonb_set(workflow_task, '{task_batch}', '2') WHERE id=$1")
                .bind(batch.id)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("UPDATE workflow_cache_iteration SET transition_attempt=NULL WHERE workflow_execution=$1 AND task_name='cached'")
                .bind(fixture.workflow_execution_id)
                .execute(&mut *tx)
                .await?;
        }
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(matches!(WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("report")).await,
            Err(attune_common::repositories::workflow_recovery::RecoveryProofError::Unavailable(
                attune_common::repositories::workflow_recovery::RecoveryUnavailable::IncompleteAttempts
            ))));
        tx.rollback().await?;
    }

    if batch_count == 2 {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::Read).await?;
        sqlx::query("DELETE FROM workflow_cache_batch_witness WHERE ordinal=1 AND iteration IN
            (SELECT id FROM workflow_cache_iteration WHERE workflow_execution=$1 AND task_name='cached')")
            .bind(fixture.workflow_execution_id)
            .execute(&mut *tx)
            .await?;
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(matches!(
            WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("report")).await,
            Err(attune_common::repositories::workflow_recovery::RecoveryProofError::Unavailable(
                attune_common::repositories::workflow_recovery::RecoveryUnavailable::IncompleteAttempts
            ))
        ));
        tx.rollback().await?;
    }

    if publishes {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::Read).await?;
        let deleted = sqlx::query(
            "DELETE FROM workflow_publish_checkpoint WHERE producer_attempt=$1",
        )
        .bind(batch.id)
        .execute(&mut *tx)
        .await?;
        assert_eq!(deleted.rows_affected(), 1);
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(matches!(
            WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("report")).await,
            Err(attune_common::repositories::workflow_recovery::RecoveryProofError::Unavailable(
                attune_common::repositories::workflow_recovery::RecoveryUnavailable::UnavailableValues
            ))
        ));
        tx.rollback().await?;
    }
    let recovery = if let Some(claim) = reused_claim {
        admit_claimed_cache_batch(pool, fixture.parent.id, worker, &[claim], "report", signer.as_ref().unwrap(), &[]).await?
    } else {
        admit_recovery_fixture(pool, fixture.parent.id, "report").await?
    };
    promote_empty().await?;
    assert!(matches!(
        CacheGenerationRepository::drop_if_cleanup_eligible(
            pool,
            generation.id,
            &attune_common::config::CacheRetentionConfig {
                min_traversal_window_seconds: 0,
                ..Default::default()
            }
        )
        .await?,
        CacheGenerationCleanupOutcome::Dropped { records, .. } if records == record_count as u64
    ));
    let report = start_recovery_fixture_suffix(
        &fixture,
        &recovery,
        &counter,
        &key,
        "report",
        if publishes {
            serde_json::json!({"previous":"from-snapshot", "saved_marker":"original", "live_marker":"changed"})
        } else {
            serde_json::json!({"previous":"from-snapshot"})
        },
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        report,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
    assert_eq!(children.len(), 2);
    let notify = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "notify")
        .unwrap();
    let expected_notify = if publishes {
        serde_json::json!({"named":named_receipt, "captured":"from-snapshot"})
    } else {
        serde_json::json!({"named":named_receipt})
    };
    assert_eq!(notify.config.as_ref(), Some(&expected_notify));
    advance_recovery_fixture_child(
        pool,
        worker,
        notify.id,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;
    let repeated = admit_recovery_fixture(pool, recovery.id, "notify").await?;
    start_recovery_fixture_suffix(
        &fixture,
        &repeated,
        &counter,
        &key,
        "notify",
        expected_notify,
    )
    .await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_does_not_repeat_an_already_dispatched_threshold_join() -> Result<()> {
    exercise_recovered_threshold_join(false).await?;
    exercise_recovered_threshold_join(true).await
}

#[tokio::test]
async fn recovery_preserves_a_join_that_never_became_ready_when_its_edge_fired() -> Result<()> {
    use attune_common::repositories::workflow_recovery::{RecoveryProofError, RecoveryUnavailable};

    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - do: [left, right]
  - name: left
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ result().allow }}"
        do: [join]
  - name: right
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ result().allow }}"
        do: [join]
      - when: "{{ succeeded() }}"
        do: [send]
  - name: join
    action: adhoc_workflow_delegation_it.consume
    join: 2
  - name: send
    action: adhoc_workflow_delegation_it.consume
"#,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "64".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    for (name, allow, status) in [
        ("left", true, ExecutionStatus::Completed),
        ("right", false, ExecutionStatus::Completed),
        ("send", false, ExecutionStatus::Failed),
    ] {
        let child = ExecutionRepository::find_by_parent(pool, fixture.parent.id)
            .await?
            .into_iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == name)
            .unwrap();
        advance_recovery_fixture_child(
            pool,
            worker,
            child.id,
            &counter,
            &key,
            status,
            serde_json::json!({"allow":allow}),
        )
        .await?;
    }
    for retained in [false, true] {
        let mut tx = pool.begin().await?;
        if !retained {
            sqlx::query("UPDATE workflow_recovery_fork_outcome SET dispatch_targets=NULL WHERE workflow=$1 AND task='left'")
                .bind(fixture.workflow_execution_id).execute(&mut *tx).await?;
        }
        let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
            .await?
            .unwrap();
        let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let proof = WorkflowRecoveryRepository::prove(&mut tx, source, evidence, None).await;
        if retained {
            let proof = proof.map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(proof.selected, "send");
            assert!(proof.pruned_tasks.contains("join"));
        } else {
            assert!(matches!(
                proof,
                Err(RecoveryProofError::Unavailable(
                    RecoveryUnavailable::FailureBeforeDispatch
                ))
            ));
        }
        tx.rollback().await?;
    }
    let recovered = admit_recovery_fixture(pool, fixture.parent.id, "send").await?;
    let send = start_recovery_fixture_suffix(
        &fixture,
        &recovered,
        &counter,
        &key,
        "send",
        fixture.parent.config.clone().unwrap(),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        send,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, recovered.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    fixture.cleanup().await
}

async fn exercise_recovered_threshold_join(conditional: bool) -> Result<()> {
    let mut definition = r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - do: [left, right]
  - name: left
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [join]
  - name: right
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
RIGHT_PUBLISH
        do: [join]
  - name: join
    action: adhoc_workflow_delegation_it.consume
    join: 1
"#
    .to_owned();
    definition = definition.replace(
        "RIGHT_PUBLISH\n",
        if conditional {
            "        publish: [{region: '{{ result().region }}'}]\n"
        } else {
            ""
        },
    );
    if conditional {
        definition = definition.replace(
            "      - do: [left, right]",
            r#"      - do: [left, right]
      - when: "{{ result().optional }}"
        do: [optional]"#,
        );
        definition.push_str(
            r#"  - name: optional
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [join]
"#,
        );
    }
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        &definition,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "54".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"optional":false}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, fixture.parent.id).await?;
    assert_eq!(children.len(), 3);
    let left = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "left")
        .unwrap()
        .id;
    let right = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "right")
        .unwrap()
        .id;
    advance_recovery_fixture_child(
        pool,
        worker,
        right,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"region":"west"}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, fixture.parent.id).await?;
    let join = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "join")
        .unwrap();
    assert_eq!(
        join.workflow_task.as_ref().unwrap().triggered_by.as_deref(),
        Some("right")
    );
    advance_recovery_fixture_child(
        pool,
        worker,
        join.id,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        left,
        &counter,
        &key,
        ExecutionStatus::Failed,
        serde_json::json!({}),
    )
    .await?;

    let recovered = admit_recovery_fixture(pool, fixture.parent.id, "left").await?;
    if conditional {
        let mut conn = pool.acquire().await?;
        let recovery = WorkflowRecoveryRepository::context(&mut conn, recovered.id)
            .await?
            .unwrap();
        assert_eq!(recovery.prefix_variables.unwrap()["region"], "west");
    }
    let retry = start_recovery_fixture_suffix(
        &fixture,
        &recovered,
        &counter,
        &key,
        "left",
        fixture.parent.config.clone().unwrap(),
    )
    .await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        retry,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, recovered.id).await?;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, retry);
    assert_eq!(
        ExecutionRepository::find_by_id(pool, recovered.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_starts_both_failed_branches_from_their_own_predecessors() -> Result<()> {
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - do: [prepare_left, prepare_right]
  - name: prepare_left
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [left]
  - name: prepare_right
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [right]
  - name: left
    action: adhoc_workflow_delegation_it.consume
    input:
      region: "{{ result().region }}"
    next:
      - when: "{{ succeeded() }}"
        do: [join]
  - name: right
    action: adhoc_workflow_delegation_it.consume
    input:
      region: "{{ result().region }}"
    next:
      - when: "{{ succeeded() }}"
        do: [join]
  - name: join
    action: adhoc_workflow_delegation_it.consume
    join: 2
"#,
    ))
    .await?;
    use attune_common::repositories::schema_type::SchemaTypeRepository;

    let counter = AtomicUsize::new(0);
    let key = "58".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    for (task, region) in [("prepare_left", "west"), ("prepare_right", "east")] {
        let child = ExecutionRepository::find_by_parent(pool, fixture.parent.id)
            .await?
            .into_iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == task)
            .unwrap();
        advance_recovery_fixture_child(
            pool,
            worker,
            child.id,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({"region":region}),
        )
        .await?;
    }
    for task in ["left", "right"] {
        let child = ExecutionRepository::find_by_parent(pool, fixture.parent.id)
            .await?
            .into_iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == task)
            .unwrap();
        advance_recovery_fixture_child(
            pool,
            worker,
            child.id,
            &counter,
            &key,
            ExecutionStatus::Timeout,
            serde_json::json!({}),
        )
        .await?;
    }

    let first_recovery = admit_recovery_fixture(pool, fixture.parent.id, "left").await?;
    ExecutionRepository::update(
        pool,
        first_recovery.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await?;
    let recovery = admit_recovery_fixture(pool, first_recovery.id, "left").await?;
    let claimed = ExecutionRepository::claim_for_scheduling(pool, recovery.id, None)
        .await?
        .unwrap();
    let definition = claimed
        .executable_snapshot
        .as_ref()
        .unwrap()
        .executable
        .workflow_definition
        .as_ref()
        .unwrap();
    for commit in [false, true] {
        let mut tx = pool.begin().await?;
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        let context = WorkflowRecoveryRepository::context(&mut tx, recovery.id)
            .await?
            .unwrap();
        let outcome = ExecutionScheduler::stage_recovered_workflow(
            &mut tx,
            &counter,
            1024,
            Some(&key),
            &claimed,
            definition.id,
            &fixture.graph,
            serde_json::to_value(&fixture.graph)?,
            serde_json::json!({}),
            context,
        )
        .await?
        .unwrap();
        assert_eq!(outcome.execution_requests.len(), 2);
        let prepared = PreparedWorkflowInputPublications::prepare(
            &mut tx,
            &outcome.execution_requests,
            Some(&key),
        )
        .await?;
        prepared.ensure_fresh_on(&mut tx).await?;
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
            assert!(ExecutionRepository::find_by_parent(pool, claimed.id)
                .await?
                .is_empty());
        }
    }
    let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
    assert_eq!(children.len(), 2);
    for (task, region) in [("right", "east"), ("left", "west")] {
        let child = children
            .iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == task)
            .unwrap();
        assert_eq!(child.config.as_ref().unwrap()["region"], region);
        assert_eq!(child.retry_count, 0);
        advance_recovery_fixture_child(
            pool,
            worker,
            child.id,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({}),
        )
        .await?;
    }
    let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
    assert_eq!(children.len(), 3);
    let join = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "join")
        .unwrap();
    advance_recovery_fixture_child(
        pool,
        worker,
        join.id,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, recovery.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn recovery_reissues_an_approval_and_requires_a_new_response() -> Result<()> {
    use attune_common::repositories::delegated_execution::DelegatedExecutionRepository;
    use attune_common::repositories::inquiry::CreateWorkflowInquiryInput;
    use attune_common::repositories::workflow_recovery::{RecoveryProofError, RecoveryUnavailable};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    for (cancelled, released, claimed, signed) in [
        (false, false, false, false),
        (true, false, false, false),
        (true, true, false, false),
        (true, true, true, false),
        (false, true, true, false),
        (true, true, true, true),
        (false, true, true, true),
    ] {
        let signer = Ed25519KeyPair::from_seed_unchecked(&[59; 32]).expect("valid fixture key");
        let mut yaml = r#"
version: "1.0.0"
output_map:
  approved: "{{ inquiry.deploy.response.approved }}"
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        do: [deploy]
  - name: deploy
    action: adhoc_workflow_delegation_it.consume
    wait_for:
      inquiry: "{{ task.first.inquiry_id }}"
    input:
      approved: "{{ inquiry.deploy.response.approved }}"
      operation_id: guarded-deploy
    next:
      - when: "{{ succeeded() }}"
        do: [notify]
  - name: notify
    action: adhoc_workflow_delegation_it.consume
    input:
      approved: "{{ inquiry.deploy.response.approved }}"
"#
        .to_owned();
        if signed {
            yaml.push_str(&format!(
                "recovery_policies:\n  deploy:\n    account: test-merchant\n    operation_input: /operation_id\n    public_key: {}\n",
                URL_SAFE_NO_PAD.encode(signer.public_key().as_ref()),
            ));
        }
        let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(false, false, &yaml))
        .await?;
        let counter = AtomicUsize::new(0);
        let key = "59".repeat(32);
        let pool = fixture.database.pool();
        let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
        let create_request = |created_by_execution| CreateWorkflowInquiryInput {
            created_by_execution,
            purpose: "deploy".to_owned(),
            prompt: "Approve deployment?".to_owned(),
            response_schema: Some(
                serde_json::json!({"approved":{"type":"boolean","required":true}}),
            ),
            response_options: vec![InquiryResponseOption {
                r#ref: "approve".to_owned(),
                label: "Approve".to_owned(),
                style: InquiryResponseOptionStyle::Positive,
                response: serde_json::json!({"approved":true}),
            }],
            assigned_to: Some(fixture.identity_id),
            timeout_seconds: Some(3600),
        };
        let mut tx = pool.begin().await?;
        let original =
            InquiryRepository::create_workflow_inquiry_idempotent(&mut tx, create_request(first))
                .await?;
        tx.commit().await?;
        advance_recovery_fixture_child(
            pool,
            worker,
            first,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({"inquiry_id":original.id}),
        )
        .await?;
        let mut tx = pool.begin().await?;
        let wait = WorkflowTaskWaitRepository::find_by_workflow_task_for_update(
            &mut tx,
            fixture.workflow_execution_id,
            "deploy",
        )
        .await?
        .unwrap();
        assert_eq!(wait.state, WorkflowTaskWaitState::Waiting);
        let original_guard = if released {
            tx.commit().await?;
            assert!(InquiryRepository::respond_pending(
                pool,
                original.id,
                serde_json::json!({"approved":false}),
                fixture.identity_id,
                None,
            )
            .await?
            .is_some());
            tx = pool.begin().await?;
            let context = WorkflowContext::rebuild(
                fixture.parent.config.clone().unwrap(),
                &serde_json::json!({}),
                HashMap::from([(
                    "first".to_owned(),
                    serde_json::json!({"inquiry_id":original.id}),
                )]),
            );
            let mut requests = WorkflowPublications::default();
            ExecutionScheduler::activate_workflow_task_with_input_plan(
                &mut tx,
                &counter,
                &fixture.parent,
                &fixture.workflow_execution_id,
                &fixture.graph.nodes["deploy"],
                &context,
                Some(&key),
                None,
                &mut requests,
                &mut Vec::new(),
                None,
            )
            .await?;
            let [guard] = &*requests else {
                anyhow::bail!("expected one released guarded action")
            };
            assert_eq!(guard.config.as_ref().unwrap()["approved"], false);
            let prepared =
                PreparedWorkflowInputPublications::prepare(&mut tx, &requests, Some(&key)).await?;
            prepared.ensure_fresh_on(&mut tx).await?;
            tx.commit().await?;
            tx = pool.begin().await?;
            Some(guard.execution_id)
        } else {
            None
        };
        let claim = if claimed {
            let guard = original_guard.unwrap();
            ExecutionRepository::update(
                &mut *tx,
                guard,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Scheduled),
                    worker: Some(worker),
                    ..Default::default()
                },
            )
            .await?;
            Some(
                ExecutionRepository::claim_worker_execution_with_attempt(&mut tx, guard, worker, None)
                    .await?
                    .delegated_attempt
                    .unwrap(),
            )
        } else {
            None
        };
        if cancelled {
            WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
                &mut tx,
                fixture.workflow_execution_id,
                "operator cancelled",
                Some((ExecutionStatus::Cancelled, None)),
            )
            .await?;
            if let Some(guard) = original_guard {
                ExecutionRepository::update(
                    &mut *tx,
                    guard,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Cancelled),
                        ..Default::default()
                    },
                )
                .await?;
            }
        } else if let Some(guard) = original_guard {
            ExecutionRepository::update(
                &mut *tx,
                guard,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Failed),
                    result: Some(serde_json::json!({})),
                    ..Default::default()
                },
            )
            .await?;
        } else {
            sqlx::query("UPDATE inquiry SET timeout_at = NOW() - INTERVAL '1 second' WHERE id=$1")
                .bind(original.id)
                .execute(&mut *tx)
                .await?;
            assert_eq!(
                InquiryRepository::timeout_expired_pending(&mut *tx)
                    .await?
                    .len(),
                1
            );
            let target = wait.target()?;
            let resolution = ExecutionScheduler::resolve_task_wait_target(
                &mut tx,
                fixture.parent.id,
                fixture.workflow_execution_id,
                target,
                "deploy",
            )
            .await?;
            let TargetResolution::TimedOut(snapshot) = resolution else {
                anyhow::bail!("expected the inquiry to time out");
            };
            WorkflowTaskWaitRepository::transition_waiting(
                &mut *tx,
                wait.id,
                WorkflowTaskWaitState::TimedOut,
                Some(snapshot),
            )
            .await?;
            ExecutionScheduler::advance_resolved_task_wait_with_conn(
                &mut tx,
                &counter,
                Some(&key),
                &fixture.parent,
                fixture.workflow_execution_id,
                "deploy",
                None,
            )
            .await?;
        }
        tx.commit().await?;
        if !cancelled {
            if let Some(guard) = original_guard {
                let attempt = ExecutionRepository::find_by_id(pool, guard).await?.unwrap();
                apply_recovery_fixture_completion(pool, &attempt, &counter, &key).await?;
            }
        }
        assert!(InquiryRepository::respond_pending(
            pool,
            original.id,
            serde_json::json!({"approved":true}),
            fixture.identity_id,
            None
        )
        .await?
        .is_none());
        assert_eq!(
            ExecutionRepository::find_by_parent(pool, fixture.parent.id)
                .await?
                .len(),
            1 + usize::from(released)
        );
        if released && !signed {
            let mut tx = pool.begin().await?;
            let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
                .await?
                .unwrap();
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let proof =
                WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some("first"))
                    .await
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let mut expected = vec![first];
            if claimed {
                expected.push(original_guard.unwrap());
            }
            assert_eq!(proof.required_acknowledgements(), expected);
            assert!(WorkflowRecoveryRepository::admit(
                &mut tx,
                &proof,
                fixture.identity_id,
                uuid::Uuid::new_v4(),
                "missing-approval-ack",
                &[],
            )
            .await
            .is_err());

            sqlx::query("UPDATE workflow_task_wait SET result=jsonb_set(result, '{response,approved}', 'true') WHERE id=$1")
                .bind(wait.id).execute(&mut *tx).await?;
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove(&mut tx, source, evidence, Some("first")).await,
                Err(RecoveryProofError::Unavailable(
                    RecoveryUnavailable::IncompleteAttempts
                )),
            ));
            tx.rollback().await?;
        }
        let recovery = if let Some(claim) = claim.filter(|_| signed) {
            let guard = original_guard.unwrap();
            let mut tx = pool.begin().await?;
            let source = ExecutionRepository::find_by_id_for_update(&mut tx, fixture.parent.id)
                .await?
                .unwrap();
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some("first"))
                    .await,
                Err(RecoveryProofError::Unavailable(RecoveryUnavailable::AttemptStillUnsettled)),
            ));
            tx.rollback().await?;

            let mut tx = pool.begin().await?;
            assert!(DelegatedExecutionRepository::record_worker_settlement(&mut tx, guard, worker, claim).await?);
            tx.commit().await?;
            let mut tx = pool.begin().await?;
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let draft = WorkflowRecoveryRepository::prove(&mut tx, source.clone(), evidence, Some("first"))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let [challenge] = draft.required_reconciliation.as_slice() else {
                anyhow::bail!("expected a challenge for the original guarded action")
            };
            assert_eq!(challenge.execution_id, guard);
            assert_eq!(challenge.operation, "guarded-deploy");
            assert!(draft.uncertain.iter().any(|attempt| attempt.execution_id == guard && attempt.will_retry_task));
            let issued_at = chrono::Utc::now().timestamp();
            let signed_outcome = |outcome: JsonValue| -> Result<String> {
                let statement = serde_json::to_vec(&serde_json::json!({
                    "challenge": challenge.challenge, "account": challenge.account, "operation": challenge.operation,
                    "issued_at": issued_at, "expires_at": issued_at + 300, "outcome": outcome,
                }))?;
                let mut message = b"attune:workflow-recovery:outcome:v1\0".to_vec();
                message.extend(&statement);
                Ok(format!("{}.{}", URL_SAFE_NO_PAD.encode(statement), URL_SAFE_NO_PAD.encode(signer.sign(&message).as_ref())))
            };
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let applied = signed_outcome(serde_json::json!({"status":"succeeded", "data":{"confirmation":"applied"}}))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove_reconciled(&mut tx, source.clone(), evidence, Some("first"), &[applied]).await,
                Err(RecoveryProofError::Unavailable(RecoveryUnavailable::InvalidReconciliation)),
            ));
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let no_effect = signed_outcome(serde_json::json!({"status":"not_applied"}))?;
            let proof = WorkflowRecoveryRepository::prove_reconciled(&mut tx, source, evidence, Some("first"), &[no_effect])
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(proof.required_acknowledgements(), vec![first]);
            let recovery = WorkflowRecoveryRepository::admit(
                &mut tx, &proof, fixture.identity_id, uuid::Uuid::new_v4(), "guard-confirm", &[first],
            ).await?;
            tx.commit().await?;
            recovery
        } else {
            admit_recovery_fixture(pool, fixture.parent.id, "first").await?
        };
        let requester = start_recovery_fixture_suffix(
            &fixture,
            &recovery,
            &counter,
            &key,
            "first",
            fixture.parent.config.clone().unwrap(),
        )
        .await?;
        let workflow = WorkflowExecutionRepository::find_by_execution(pool, recovery.id)
            .await?
            .unwrap();
        let mut tx = pool.begin().await?;
        let renewed = InquiryRepository::create_workflow_inquiry_idempotent(
            &mut tx,
            create_request(requester),
        )
        .await?;
        tx.commit().await?;
        assert_ne!(renewed.id, original.id);
        assert_eq!(renewed.workflow_execution, Some(workflow.id));
        advance_recovery_fixture_child(
            pool,
            worker,
            requester,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({"inquiry_id":renewed.id}),
        )
        .await?;
        let wait = WorkflowTaskWaitRepository::find_by_workflow_task(pool, workflow.id, "deploy")
            .await?
            .unwrap();
        assert_eq!(wait.target()?, WorkflowTaskWaitTarget::Inquiry(renewed.id));
        assert_eq!(wait.state, WorkflowTaskWaitState::Waiting);
        assert_eq!(
            ExecutionRepository::find_by_parent(pool, recovery.id)
                .await?
                .len(),
            1
        );
        assert!(InquiryRepository::respond_pending(
            pool,
            renewed.id,
            serde_json::json!({"approved":true}),
            fixture.identity_id,
            None
        )
        .await?
        .is_some());
        let context = WorkflowContext::rebuild(
            fixture.parent.config.clone().unwrap(),
            &serde_json::json!({}),
            HashMap::from([(
                "first".to_owned(),
                serde_json::json!({"inquiry_id":renewed.id}),
            )]),
        );
        let parent = ExecutionRepository::find_by_id(pool, recovery.id)
            .await?
            .unwrap();
        for _ in 0..2 {
            let mut tx = pool.begin().await?;
            let mut requested = WorkflowPublications::default();
            let mut completed = Vec::new();
            ExecutionScheduler::activate_workflow_task_with_input_plan(
                &mut tx,
                &counter,
                &parent,
                &workflow.id,
                &fixture.graph.nodes["deploy"],
                &context,
                Some(&key),
                Some("first"),
                &mut requested,
                &mut completed,
                None,
            )
            .await?;
            let prepared =
                PreparedWorkflowInputPublications::prepare(&mut tx, &requested, Some(&key)).await?;
            prepared.ensure_fresh_on(&mut tx).await?;
            tx.commit().await?;
        }
        let children = ExecutionRepository::find_by_parent(pool, recovery.id).await?;
        assert_eq!(children.len(), 2);
        let deploy = children
            .iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == "deploy")
            .unwrap();
        assert_eq!(deploy.config.as_ref().unwrap()["approved"], true);
        advance_recovery_fixture_child(
            pool,
            worker,
            deploy.id,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({}),
        )
        .await?;
        let notify = ExecutionRepository::find_by_parent(pool, recovery.id)
            .await?
            .into_iter()
            .find(|child| child.workflow_task.as_ref().unwrap().task_name == "notify")
            .unwrap();
        advance_recovery_fixture_child(
            pool,
            worker,
            notify.id,
            &counter,
            &key,
            ExecutionStatus::Failed,
            serde_json::json!({}),
        )
        .await?;
        if cancelled {
            use attune_common::repositories::workflow_recovery::{
                RecoveryProofError, RecoveryUnavailable,
            };
            let mut tx = pool.begin().await?;
            sqlx::query("UPDATE workflow_task_wait SET result=jsonb_set(result,'{response,approved}','false') WHERE id=$1")
                .bind(wait.id).execute(&mut *tx).await?;
            let source = ExecutionRepository::find_by_id_for_update(&mut tx, recovery.id)
                .await?
                .unwrap();
            let evidence = WorkflowRecoveryRepository::evidence(&mut tx, &source)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert!(matches!(
                WorkflowRecoveryRepository::prove(&mut tx, source, evidence, None).await,
                Err(RecoveryProofError::Unavailable(
                    RecoveryUnavailable::IncompleteAttempts
                ))
            ));
            tx.rollback().await?;
        }
        let continued = admit_recovery_fixture(pool, recovery.id, "notify").await?;
        let child = start_recovery_fixture_suffix(
            &fixture,
            &continued,
            &counter,
            &key,
            "notify",
            serde_json::json!({"approved":true}),
        )
        .await?;
        advance_recovery_fixture_child(
            pool,
            worker,
            child,
            &counter,
            &key,
            ExecutionStatus::Completed,
            serde_json::json!({}),
        )
        .await?;
        let completed = ExecutionRepository::find_by_id(pool, continued.id)
            .await?
            .unwrap();
        assert_eq!(completed.status, ExecutionStatus::Completed);
        assert_eq!(completed.result.unwrap()["approved"], true);
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovery_retries_one_fork_branch_and_joins_with_the_late_siblings_publication(
) -> Result<()> {
    let fixture = Box::pin(WorkflowDelegationFixture::create_with_source(
        false,
        false,
        r#"
version: "1.0.0"
vars:
  sibling: null
tasks:
  - name: first
    action: adhoc_workflow_delegation_it.consume
    next:
      - do: [left, right]
  - name: left
    action: adhoc_workflow_delegation_it.consume
    input:
      original: "{{ result().gate }}"
    next:
      - when: "{{ succeeded() }}"
        do: [finish]
  - name: right
    action: adhoc_workflow_delegation_it.consume
    next:
      - when: "{{ succeeded() }}"
        publish: [{sibling: "{{ result().record }}"}]
        do: [finish]
  - name: finish
    action: adhoc_workflow_delegation_it.consume
    join: 2
    input:
      sibling: "{{ workflow.sibling }}"
      receipt: "{{ result().receipt }}"
"#,
    ))
    .await?;
    let counter = AtomicUsize::new(0);
    let key = "bd".repeat(32);
    let pool = fixture.database.pool();
    let (worker, first) = start_publish_fixture(&fixture, &counter, &key).await?;
    advance_recovery_fixture_child(
        pool,
        worker,
        first,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({"gate":"entry"}),
    )
    .await?;
    let children = ExecutionRepository::find_by_parent(pool, fixture.parent.id).await?;
    let left = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "left")
        .unwrap();
    let right = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "right")
        .unwrap();
    let failure = finish_recovery_fixture_child(
        pool,
        worker,
        left.id,
        ExecutionStatus::Failed,
        serde_json::json!({"error":"left failed"}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, fixture.parent.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Running
    );
    let sibling = finish_recovery_fixture_child(
        pool,
        worker,
        right.id,
        ExecutionStatus::Completed,
        serde_json::json!({"record":"late-success"}),
    )
    .await?;
    let outcome = apply_recovery_fixture_completion(pool, &sibling, &counter, &key).await?;
    assert!(outcome.execution_requests.is_empty());
    let workflow = WorkflowExecutionRepository::find_by_execution(pool, fixture.parent.id)
        .await?
        .unwrap();
    assert_eq!(workflow.status, ExecutionStatus::Running);
    assert!(workflow.current_tasks.iter().any(|task| task == "left"));
    assert!(!workflow.failed_tasks.iter().any(|task| task == "left"));
    apply_recovery_fixture_completion(pool, &failure, &counter, &key).await?;
    let recovered = admit_recovery_fixture(pool, fixture.parent.id, "left").await?;
    let retried = start_recovery_fixture_suffix(
        &fixture,
        &recovered,
        &counter,
        &key,
        "left",
        serde_json::json!({"original":"entry"}),
    )
    .await?;
    let result = finish_recovery_fixture_child(
        pool,
        worker,
        retried,
        ExecutionStatus::Completed,
        serde_json::json!({"receipt":"retry-receipt"}),
    )
    .await?;
    apply_recovery_fixture_completion(pool, &result, &counter, &key).await?;
    apply_recovery_fixture_completion(pool, &result, &counter, &key).await?;
    let children = ExecutionRepository::find_by_parent(pool, recovered.id).await?;
    assert_eq!(children.len(), 2);
    let join = children
        .iter()
        .find(|child| child.workflow_task.as_ref().unwrap().task_name == "finish")
        .unwrap();
    assert_eq!(
        join.config,
        Some(serde_json::json!({"sibling":"late-success","receipt":"retry-receipt"}))
    );
    advance_recovery_fixture_child(
        pool,
        worker,
        join.id,
        &counter,
        &key,
        ExecutionStatus::Completed,
        serde_json::json!({}),
    )
    .await?;
    assert_eq!(
        ExecutionRepository::find_by_id(pool, recovered.id)
            .await?
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    fixture.cleanup().await
}
