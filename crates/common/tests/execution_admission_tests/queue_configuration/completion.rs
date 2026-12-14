use super::*;
use attune_common::{
    models::{
        enums::{WorkerStatus, WorkerType},
        Execution, WorkQueueBatchMode, WorkQueueDispatchStatus, WorkQueueItemStatus,
    },
    repositories::{
        accepted_batch_dependency::AcceptedBatchDependencyRepository as Batch,
        accepted_input::AcceptedInputRepository as Accepted,
        declared_input_materialization::DeclaredInputMaterializationRepository as Inputs,
        delegated_execution::ProtectedQueueAck,
        execution::{UpdateExecutionInput, WorkerExecutionAssignment},
        maintenance::MaintenanceRepository,
        recorded_input_authority::RecordedInputAuthorityRepository as Contributors,
        runtime::{CreateWorkerInput, WorkerRepository},
        schema_contract::{BindingOwner, SchemaContractRepository},
        work_queue::{
            CreateWorkQueueDispatchInput, LeaseWorkQueueItemsInput, UpdateWorkQueueItemInput,
            WorkQueueDispatchRepository as Dispatch, WorkQueueItemRepository,
        },
        work_queue_output::WorkQueueOutputRepository as Output,
        worker_delivery::{DeliveryContext, WorkerDeliveryRepository as Delivery},
        workflow_recovery::{
            RecoveryProofError, RecoveryUnavailable, WorkflowRecoveryRepository as Recovery,
        },
        Patch,
    },
};
use chrono::{Duration, Utc};
use std::time::Duration as WaitDuration;
use uuid::Uuid;

#[tokio::test]
async fn managed_queue_recovery_hands_off_only_the_current_lease() {
    Box::pin(exercise_managed_queue_handoff(
        WorkQueueBatchMode::Single,
        1,
        QueueEntry::Unstarted,
    ))
    .await;
}

#[tokio::test]
async fn managed_queue_recovery_rebinds_an_entire_batch() {
    Box::pin(exercise_managed_queue_handoff(
        WorkQueueBatchMode::Batch,
        2,
        QueueEntry::Unstarted,
    ))
    .await;
}

#[tokio::test]
async fn managed_queue_recovery_restarts_a_cancelled_unclaimed_entry() {
    Box::pin(exercise_managed_queue_handoff(
        WorkQueueBatchMode::Batch,
        2,
        QueueEntry::Unclaimed,
    ))
    .await;
}

#[tokio::test]
async fn managed_queue_recovery_waits_for_the_exact_claimed_entry_to_stop() {
    for boundary in [
        QueueEntry::ClaimedBeforeDelivery,
        QueueEntry::Prepared,
        QueueEntry::Claimed {
            could_have_acted: false,
        },
        QueueEntry::Claimed {
            could_have_acted: true,
        },
        QueueEntry::ManagerClaim,
    ] {
        Box::pin(exercise_managed_queue_handoff(
            WorkQueueBatchMode::Batch,
            2,
            boundary,
        ))
        .await;
    }
}

#[derive(Clone, Copy)]
enum QueueEntry {
    Unstarted,
    Unclaimed,
    ClaimedBeforeDelivery,
    Prepared,
    Claimed { could_have_acted: bool },
    ManagerClaim,
}

async fn cancel_queue_entry(
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source: i64,
    snapshot: &ExecutionExecutableSnapshot,
    boundary: QueueEntry,
) -> (Execution, Option<DeliveryContext>) {
    use attune_common::{
        models::execution::WorkflowTaskMetadata,
        repositories::{
            runtime_read::RuntimeReadRepository,
            workflow::{CreateWorkflowExecutionInput, WorkflowExecutionRepository},
        },
        workflow::{graph::TaskGraph, WorkflowDefinition},
    };
    let definition = snapshot.executable.workflow_definition.as_ref().unwrap();
    let graph = TaskGraph::from_workflow(
        &serde_json::from_value::<WorkflowDefinition>(definition.definition.clone()).unwrap(),
    )
    .unwrap();
    let workflow = WorkflowExecutionRepository::create(
        &mut **conn,
        CreateWorkflowExecutionInput {
            execution: source,
            workflow_def: definition.id,
            task_graph: serde_json::to_value(&graph).unwrap(),
            variables: json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await
    .unwrap();
    ExecutionRepository::update(
        &mut **conn,
        source,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Running),
            started_at: Some(Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let task = graph.nodes.get("next").unwrap();
    let action_ref = task.action.as_ref().unwrap();
    let pinned = Admission::resolve_workflow_snapshot(conn, source, "next", action_ref)
        .await
        .unwrap();
    let child = Admission::create_workflow_task_if_absent_pinned_with_conn(
        conn,
        CreateExecutionInput {
            action: Some(pinned.executable.action.id),
            action_ref: action_ref.clone(),
            parent: Some(source),
            status: ExecutionStatus::Requested,
            workflow_task: Some(WorkflowTaskMetadata {
                workflow_execution: workflow.id,
                task_name: "next".into(),
                triggered_by: None,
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
        &pinned,
        workflow.id,
        "next",
        None,
    )
    .await
    .unwrap()
    .execution;
    let binding = Admission::workflow_schema(conn, source, &pinned)
        .await
        .unwrap();
    SchemaContractRepository::attach(conn, BindingOwner::Execution, child.id, &binding)
        .await
        .unwrap();
    let delivery = if matches!(
        boundary,
        QueueEntry::ClaimedBeforeDelivery
            | QueueEntry::Prepared
            | QueueEntry::Claimed { .. }
            | QueueEntry::ManagerClaim
    ) {
        let instance = Uuid::new_v4();
        let delivery_instance = Uuid::new_v4();
        let worker = WorkerRepository::create(
            &mut **conn,
            CreateWorkerInput {
                name: "recorded-queue-recovery".into(),
                worker_type: WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: Some(WorkerStatus::Active),
                capabilities: Some(json!({"log_delivery_instance":delivery_instance})),
                meta: Some(json!({"registration_incarnation":instance})),
            },
        )
        .await
        .unwrap();
        let scheduled = ExecutionRepository::update(
            &mut **conn,
            child.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Scheduled),
                worker: Some(worker.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let assignment = WorkerExecutionAssignment {
            instance,
            scheduled_at: scheduled.updated,
            pack_release: scheduled.pack_release,
            pack_release_digest: scheduled.pack_release_digest,
            recorded: true,
        };
        if matches!(boundary, QueueEntry::ManagerClaim) {
            ExecutionRepository::claim_worker_execution(
                conn,
                child.id,
                worker.id,
                Some(&assignment),
            )
            .await
            .unwrap();
        } else {
            let claimed = ExecutionRepository::claim_worker_execution_with_attempt(
                conn,
                child.id,
                worker.id,
                Some(&assignment),
            )
            .await
            .unwrap();
            assert!(claimed.recorded_queue_claim);
        }
        if matches!(boundary, QueueEntry::Prepared | QueueEntry::Claimed { .. }) {
            let delivery = Delivery::register(
                conn,
                child.id,
                worker.id,
                delivery_instance,
                Utc::now() + Duration::minutes(5),
            )
            .await
            .unwrap();
            if matches!(boundary, QueueEntry::Claimed { .. }) {
                assert!(Delivery::authorize_queue_recovery_launch(conn, &delivery)
                    .await
                    .unwrap());
                assert!(!Delivery::authorize_queue_recovery_launch(conn, &delivery)
                    .await
                    .unwrap());
            }
            Some(delivery)
        } else {
            None
        }
    } else {
        None
    };
    let launched = matches!(boundary, QueueEntry::Claimed { .. });
    let child = ExecutionRepository::update(
        &mut **conn,
        child.id,
        UpdateExecutionInput {
            status: Some(if launched {
                ExecutionStatus::Canceling
            } else {
                ExecutionStatus::Cancelled
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    if !launched {
        RuntimeReadRepository::close_execution(conn, child.id)
            .await
            .unwrap();
    }
    RuntimeReadRepository::close_execution(conn, source)
        .await
        .unwrap();
    WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
        conn,
        workflow.id,
        "operator cancelled the queue workflow",
        Some((ExecutionStatus::Cancelled, None)),
    )
    .await
    .unwrap();
    (child, delivery)
}

async fn exercise_managed_queue_handoff(
    mode: WorkQueueBatchMode,
    count: usize,
    boundary: QueueEntry,
) {
    let db = create_test_pool().await.unwrap();
    let (db, snapshot, policy, human) =
        fixture_with_queue_shape(db, false, false, None, false, false, None).await;
    let mut setup = db.begin().await.unwrap();
    let queue =
        WorkQueueRepository::find_by_ref(&mut *setup, &format!("{}.inbox", policy.owner.pack_ref))
            .await
            .unwrap()
            .unwrap();
    WorkQueueRepository::update(
        &mut *setup,
        queue.id,
        UpdateWorkQueueInput {
            batch_mode: Some(mode),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let dispatch_id = if mode == WorkQueueBatchMode::Batch {
        Some(
            sqlx::query_scalar::<_, i64>(
                "SELECT nextval(pg_get_serial_sequence('work_queue_dispatch', 'id'))",
            )
            .fetch_one(&mut *setup)
            .await
            .unwrap(),
        )
    } else {
        None
    };
    let (queue, source, mut items) =
        admit_and_lease_group(&mut setup, &snapshot, &policy, human, count, dispatch_id).await;
    items.sort_by_key(|item| item.id);
    let original = &items[0];
    let original_admission = Admission::require(&mut setup, RuntimeOwner::Execution(source.id))
        .await
        .unwrap();
    ExecutionRepository::initialize_config_with_conn(
        &mut setup,
        source.id,
        Some(original_admission.id),
        &snapshot,
        Some(if mode == WorkQueueBatchMode::Batch {
            json!({"items":items.iter().map(|item| &item.payload).collect::<Vec<_>>()})
        } else {
            json!({})
        }),
        &[],
    )
    .await
    .unwrap();
    Inputs::seal_execution_inputs(&mut setup, source.id, QUEUE_KEY)
        .await
        .unwrap();
    Dispatch::create(
        &mut *setup,
        CreateWorkQueueDispatchInput {
            id: dispatch_id,
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            execution: source.id,
            status: WorkQueueDispatchStatus::Dispatched,
            leased_item_count: count as i32,
        },
    )
    .await
    .unwrap();
    let (child, delivery) = if !matches!(boundary, QueueEntry::Unstarted) {
        let (entry, delivery) =
            cancel_queue_entry(&mut setup, source.id, &snapshot, boundary).await;
        (Some(entry), delivery)
    } else {
        ExecutionRepository::update(
            &mut *setup,
            source.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (None, None)
    };
    setup.commit().await.unwrap();
    if matches!(boundary, QueueEntry::ManagerClaim) {
        let mut tx = db.begin().await.unwrap();
        let source = Recovery::find_source_for_update(&mut tx, source.id)
            .await
            .unwrap()
            .unwrap();
        let evidence = Recovery::evidence(&mut tx, &source).await.unwrap();
        assert!(matches!(
            Recovery::prove_with_input_key(
                &mut tx,
                source,
                evidence,
                Some("next"),
                &[],
                Some(QUEUE_KEY)
            )
            .await,
            Err(RecoveryProofError::Unavailable(
                RecoveryUnavailable::AttemptStillUnsettled
            ))
        ));
        tx.rollback().await.unwrap();
        db.cleanup().await.unwrap();
        return;
    }
    if let Some(child) = child
        .as_ref()
        .filter(|child| child.status == ExecutionStatus::Canceling)
    {
        ExecutionRepository::reconcile_legacy_execution(
            db.pool(),
            child.id,
            ExecutionStatus::Canceling,
            child.updated,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    }
    let entry = child.map(|child| child.id);

    let mut confirm = db.begin().await.unwrap();
    WorkQueueRepository::find_by_id_for_share(&mut confirm, queue.id)
        .await
        .unwrap()
        .unwrap();
    WorkQueueItemRepository::find_by_id_for_update(&mut confirm, original.id)
        .await
        .unwrap()
        .unwrap();
    let confirmation_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *confirm)
        .await
        .unwrap();
    let supervisor_pool = db.pool().clone();
    let supervisor = tokio::spawn(async move {
        MaintenanceRepository::remediate_work_queue_state(&supervisor_pool, 3600).await
    });
    tokio::time::timeout(WaitDuration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE query LIKE '%WITH active_dispatch AS (%'
                   AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(confirmation_pid)
            .fetch_one(db.pool())
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("supervisor should wait for the original item lease");
    let source = Recovery::find_source_for_update(&mut confirm, source.id)
        .await
        .unwrap()
        .unwrap();
    if let Some(delivery) = delivery {
        assert!(
            !Delivery::authorize_queue_recovery_launch(&mut confirm, &delivery)
                .await
                .unwrap()
        );
        if let QueueEntry::Claimed { could_have_acted } = boundary {
            let mut stale = delivery.clone();
            stale.worker_instance = Uuid::new_v4();
            assert!(
                !Delivery::record_recovery_exit(&mut confirm, &stale, could_have_acted)
                    .await
                    .unwrap()
            );
            let evidence = Recovery::evidence(&mut confirm, &source).await.unwrap();
            assert!(matches!(
                Recovery::prove_with_input_key(
                    &mut confirm,
                    source.clone(),
                    evidence,
                    Some("next"),
                    &[],
                    Some(QUEUE_KEY)
                )
                .await,
                Err(RecoveryProofError::Unavailable(
                    RecoveryUnavailable::AttemptStillUnsettled
                ))
            ));
            assert!(
                Delivery::record_recovery_exit(&mut confirm, &delivery, could_have_acted)
                    .await
                    .unwrap()
            );
        }
    }
    let evidence = Recovery::evidence(&mut confirm, &source).await.unwrap();
    let candidate = Recovery::prove_with_input_key(
        &mut confirm,
        source.clone(),
        evidence,
        Some("next"),
        &[],
        Some(QUEUE_KEY),
    )
    .await
    .unwrap();
    assert_eq!(candidate.selected_attempt, entry);
    let acknowledgements = candidate.required_acknowledgements();
    if matches!(
        boundary,
        QueueEntry::Claimed {
            could_have_acted: true
        }
    ) {
        assert_eq!(acknowledgements, vec![entry.unwrap()]);
        assert!(Recovery::admit_with_input_key(
            &mut confirm,
            &candidate,
            human,
            Uuid::new_v4(),
            "missing acknowledgement",
            &[],
            Some(QUEUE_KEY),
        )
        .await
        .is_err());
    } else {
        assert!(acknowledgements.is_empty());
    }
    let replacement = Recovery::admit_with_input_key(
        &mut confirm,
        &candidate,
        human,
        Uuid::new_v4(),
        "handoff",
        &acknowledgements,
        Some(QUEUE_KEY),
    )
    .await
    .unwrap();
    assert_eq!(replacement.executor, None);
    assert_eq!(replacement.config, source.config);
    let task = &candidate.tasks[0];
    let pinned = Admission::resolve_workflow_snapshot(
        &mut confirm,
        replacement.id,
        &task.task,
        &task.action_ref,
    )
    .await
    .unwrap();
    assert_eq!(pinned.release.id, task.release_id);
    assert_eq!(pinned.release.digest, task.release_digest);
    Accepted::revalidate_execution(&mut confirm, replacement.id, QUEUE_KEY)
        .await
        .unwrap();
    assert!(Recovery::queue_start_allowed(&mut confirm, replacement.id)
        .await
        .unwrap());
    confirm.commit().await.unwrap();
    let maintenance = supervisor.await.unwrap().unwrap();
    assert_eq!(maintenance.dispatches_corrected, 0);
    assert_eq!(maintenance.items_corrected, 0);

    let mut inspect = db.begin().await.unwrap();
    let retired = Dispatch::find_by_execution(&mut *inspect, source.id)
        .await
        .unwrap()
        .unwrap();
    let successor = Dispatch::find_by_execution(&mut *inspect, replacement.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retired.status, WorkQueueDispatchStatus::Released);
    assert_eq!(successor.status, WorkQueueDispatchStatus::Leased);
    assert_eq!(successor.leased_item_count, count as i32);
    let mut retained = Vec::with_capacity(items.len());
    for original in &items {
        let item = WorkQueueItemRepository::find_by_id_for_update(&mut inspect, original.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.leased_execution, Some(replacement.id));
        assert_ne!(item.lease_token, original.lease_token);
        assert_eq!(item.attempt_count, original.attempt_count);
        assert_eq!(item.lease_expires_at, original.lease_expires_at);
        retained.push(item);
    }
    if let Some(dispatch_id) = dispatch_id {
        let target_admission =
            Admission::require(&mut inspect, RuntimeOwner::Execution(replacement.id))
                .await
                .unwrap();
        for (admission, dispatch) in [
            (original_admission.id, dispatch_id),
            (target_admission.id, successor.id),
        ] {
            let archived: Vec<Option<i64>> = sqlx::query_scalar(
                "SELECT (proof->'queue_payload'->>'dispatch')::BIGINT
                 FROM runtime_accepted_batch_item WHERE admission=$1 ORDER BY item",
            )
            .bind(admission)
            .fetch_all(&mut *inspect)
            .await
            .unwrap();
            assert_eq!(archived, vec![Some(dispatch); count]);
        }
    }
    assert!(
        Output::accepted_completion_config(&mut inspect, &queue, &source, &items)
            .await
            .is_err()
    );
    Output::accepted_completion_config(&mut inspect, &queue, &replacement, &retained)
        .await
        .unwrap();
    let evidence = Recovery::evidence(&mut inspect, &source).await.unwrap();
    assert!(matches!(
        Recovery::prove_with_input_key(&mut inspect, source, evidence, None, &[], Some(QUEUE_KEY))
            .await,
        Err(RecoveryProofError::Unavailable(
            RecoveryUnavailable::QueueLeaseUnavailable
        ))
    ));
    let lost = items.last().unwrap().id;
    WorkQueueItemRepository::update(
        &mut *inspect,
        lost,
        UpdateWorkQueueItemInput {
            status: Some(WorkQueueItemStatus::Retry),
            leased_execution: Some(Patch::Clear),
            lease_token: Some(Patch::Clear),
            lease_expires_at: Some(Patch::Clear),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!Recovery::queue_start_allowed(&mut inspect, replacement.id)
        .await
        .unwrap());
    Recovery::release_queue_after_failed_start(&mut inspect, replacement.id)
        .await
        .unwrap();
    for original in &items {
        let item = WorkQueueItemRepository::find_by_id_for_update(&mut inspect, original.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.status, WorkQueueItemStatus::Retry);
        assert_eq!(item.leased_execution, None);
        if item.id == lost {
            assert!(item.last_error.is_none());
        }
    }
    inspect.rollback().await.unwrap();
    if mode == WorkQueueBatchMode::Batch {
        let mut failed_start = db.begin().await.unwrap();
        assert!(
            Recovery::queue_start_allowed(&mut failed_start, replacement.id)
                .await
                .unwrap()
        );
        Recovery::release_queue_after_failed_start(&mut failed_start, replacement.id)
            .await
            .unwrap();
        for (original, expected) in items
            .iter()
            .zip([WorkQueueItemStatus::Retry, WorkQueueItemStatus::Failed])
        {
            let item =
                WorkQueueItemRepository::find_by_id_for_update(&mut failed_start, original.id)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(item.status, expected);
            assert_eq!(item.leased_execution, None);
        }
        failed_start.rollback().await.unwrap();
        repeat_managed_queue_handoff(db.pool(), replacement.id, human, &items).await;
    }
    db.cleanup().await.unwrap();
}

async fn repeat_managed_queue_handoff(
    pool: &sqlx::PgPool,
    execution: i64,
    human: i64,
    items: &[attune_common::models::WorkQueueItem],
) {
    use sqlx::Acquire;
    let mut tx = pool.begin().await.unwrap();
    let stopped = ExecutionRepository::update(
        &mut *tx,
        execution,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut replaced_token = tx.begin().await.unwrap();
    let token = Uuid::new_v4();
    for item in items {
        WorkQueueItemRepository::update(
            &mut *replaced_token,
            item.id,
            UpdateWorkQueueItemInput {
                lease_token: Some(Patch::Set(token)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let evidence = Recovery::evidence(&mut replaced_token, &stopped)
        .await
        .unwrap();
    assert!(matches!(
        Recovery::prove_with_input_key(
            &mut replaced_token,
            stopped.clone(),
            evidence,
            Some("next"),
            &[],
            Some(QUEUE_KEY)
        )
        .await,
        Err(RecoveryProofError::Unavailable(
            RecoveryUnavailable::QueueLeaseUnavailable
        )),
    ));
    replaced_token.rollback().await.unwrap();

    let evidence = Recovery::evidence(&mut tx, &stopped).await.unwrap();
    let candidate = Recovery::prove_with_input_key(
        &mut tx,
        stopped,
        evidence,
        Some("next"),
        &[],
        Some(QUEUE_KEY),
    )
    .await
    .unwrap();
    let successor = Recovery::admit_with_input_key(
        &mut tx,
        &candidate,
        human,
        Uuid::new_v4(),
        "second-handoff",
        &candidate.required_acknowledgements(),
        Some(QUEUE_KEY),
    )
    .await
    .unwrap();
    assert!(!Recovery::queue_start_allowed(&mut tx, execution)
        .await
        .unwrap());
    assert!(Recovery::queue_start_allowed(&mut tx, successor.id)
        .await
        .unwrap());
    Accepted::revalidate_execution(&mut tx, successor.id, QUEUE_KEY)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn recorded_queue_completion_uses_the_closed_worker_and_accepted_settings() {
    let db = create_test_pool().await.unwrap();
    let (db, snapshot, policy, human) = fixture_with_queue_shape(
        db,
        false,
        false,
        None,
        false,
        false,
        Some(json!({"queue_ack":{"type":"object","secret":true}})),
    )
    .await;
    let mut tx = db.begin().await.unwrap();
    let (queue, execution, items) = admit_and_lease(&mut tx, &snapshot, &policy, human).await;
    let worker = WorkerRepository::create(
        &mut *tx,
        CreateWorkerInput {
            name: "recorded-queue-completion".into(),
            worker_type: WorkerType::Local,
            runtime: None,
            host: None,
            port: None,
            status: Some(WorkerStatus::Active),
            capabilities: None,
            meta: None,
        },
    )
    .await
    .unwrap();
    let running = ExecutionRepository::update(
        &mut *tx,
        execution.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Running),
            worker: Some(worker.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let delivery = Delivery::register(
        &mut tx,
        execution.id,
        worker.id,
        Uuid::new_v4(),
        Utc::now() + Duration::minutes(5),
    )
    .await
    .unwrap();

    let mut changed = queue.clone();
    changed.config = json!({"ack_contract":{"version":9},"dispatch":{"retry_limit":1}});
    let accepted = Output::accepted_completion_config(&mut tx, &changed, &running, &items)
        .await
        .unwrap();
    assert_eq!((accepted.ack_version(), accepted.retry_limit()), (2, 3));
    assert!(
        Output::accepted_completion_config(&mut tx, &queue, &running, &[])
            .await
            .is_err()
    );
    let mut other_lease = items.clone();
    other_lease[0].lease_token = Some(Uuid::new_v4());
    assert!(
        Output::accepted_completion_config(&mut tx, &queue, &running, &other_lease)
            .await
            .is_err()
    );
    assert!(
        Output::recorded_ack_controls(&mut tx, &accepted, Some(QUEUE_KEY))
            .await
            .is_err()
    );
    let ack = json!({"version":2,"items":[{"id":items[0].id,"status":"completed","summary":{"token":"dummy-ack-secret"}}]});
    let result = json!({"data":{"queue_ack":ack},"queue_ack":ack});
    let mut mismatched = delivery.clone();
    mismatched.worker_instance = Uuid::new_v4();
    assert!(Delivery::complete_result(
        &mut tx,
        &mismatched,
        ExecutionStatus::Completed,
        result.clone(),
        QUEUE_KEY
    )
    .await
    .is_err());
    assert_eq!(
        ExecutionRepository::find_by_id(&mut *tx, execution.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Running
    );
    let completed = Delivery::complete_result(
        &mut tx,
        &delivery,
        ExecutionStatus::Completed,
        result.clone(),
        QUEUE_KEY,
    )
    .await
    .unwrap();
    assert_eq!(completed.execution.status, ExecutionStatus::Completed);
    assert!(!completed
        .execution
        .result
        .unwrap()
        .to_string()
        .contains("dummy-ack-secret"));
    let (control, origins) = Output::recorded_ack_controls(&mut tx, &accepted, Some(QUEUE_KEY))
        .await
        .unwrap();
    let ProtectedQueueAck::Controls(control) = control else {
        panic!("typed recorded acknowledgement expected")
    };
    assert_eq!(
        control.items[0].summary.as_ref().unwrap()["token"],
        "dummy-ack-secret"
    );
    origins.ensure_fresh_on(&mut tx).await.unwrap();
    assert!(Delivery::complete_result(
        &mut tx,
        &delivery,
        ExecutionStatus::Completed,
        result,
        QUEUE_KEY
    )
    .await
    .is_err());
    tx.commit().await.unwrap();

    let mut next = db.begin().await.unwrap();
    assert!(
        Output::recorded_ack_controls(&mut next, &accepted, Some(QUEUE_KEY))
            .await
            .is_err()
    );
    let protected = Output::accepted_completion_config(&mut next, &queue, &running, &items)
        .await
        .unwrap();
    let (control, origins) = Output::recorded_ack_controls(&mut next, &protected, Some(QUEUE_KEY))
        .await
        .unwrap();
    let ProtectedQueueAck::Controls(control) = control else {
        panic!("persisted recorded acknowledgement expected")
    };
    let metadata = Output::prepare_item_metadata(
        &mut next,
        execution.id,
        0,
        WorkQueueItemStatus::Completed,
        json!({"status":"completed","summary":control.items[0].summary}),
        None,
        Some(QUEUE_KEY),
    )
    .await
    .unwrap();
    assert!(attune_common::secret_values::is_redaction_marker(
        &metadata.summary["summary"]
    ));
    let item = WorkQueueItemRepository::update_if_statuses(
        &mut *next,
        items[0].id,
        &[WorkQueueItemStatus::Leased],
        UpdateWorkQueueItemInput {
            status: Some(WorkQueueItemStatus::Completed),
            leased_execution: Some(Patch::Clear),
            lease_token: Some(Patch::Clear),
            lease_expires_at: Some(Patch::Clear),
            ack_summary: Some(Patch::Set(metadata.summary.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    Output::persist_item_metadata(&mut next, item.id, &metadata)
        .await
        .unwrap();
    protected.ensure_fresh_on(&mut next).await.unwrap();
    origins.ensure_fresh_on(&mut next).await.unwrap();
    next.commit().await.unwrap();
    let mut terminal = db.begin().await.unwrap();
    assert!(
        Output::accepted_completion_config(&mut terminal, &queue, &running, &items)
            .await
            .is_err()
    );
    assert_eq!(item.status, WorkQueueItemStatus::Completed);
    assert!(!item
        .ack_summary
        .unwrap()
        .to_string()
        .contains("dummy-ack-secret"));
    terminal.rollback().await.unwrap();
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn recorded_queue_workflow_requires_its_closed_native_producer() {
    use attune_common::repositories::{
        runtime_read::RuntimeReadRepository,
        workflow::{
            CreateWorkflowExecutionInput, UpdateWorkflowExecutionInput, WorkflowExecutionRepository,
        },
    };
    let db = create_test_pool().await.unwrap();
    let (db, snapshot, policy, human) =
        fixture_with_queue_shape(db, false, false, None, false, false, None).await;
    let definition = snapshot.executable.workflow_definition.as_ref().unwrap();
    let mut tx = db.begin().await.unwrap();
    let (queue, execution, items) = admit_and_lease(&mut tx, &snapshot, &policy, human).await;
    let workflow = WorkflowExecutionRepository::create(
        &mut *tx,
        CreateWorkflowExecutionInput {
            execution: execution.id,
            workflow_def: definition.id,
            task_graph: definition.definition.clone(),
            variables: json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await
    .unwrap();
    let accepted = Output::accepted_completion_config(&mut tx, &queue, &execution, &items)
        .await
        .unwrap();
    assert!(Output::require_closed_recorded_producer(&mut tx, &accepted)
        .await
        .is_err());
    let result =
        json!({"queue_ack":{"version":2,"items":[{"id":items[0].id,"status":"completed"}]}});
    RuntimeReadRepository::close_execution(&mut tx, execution.id)
        .await
        .unwrap();
    ExecutionRepository::update(
        &mut *tx,
        execution.id,
        UpdateExecutionInput {
            status: Some(ExecutionStatus::Completed),
            result: Some(result),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(Output::require_closed_recorded_producer(&mut tx, &accepted)
        .await
        .is_err());
    WorkflowExecutionRepository::update(
        &mut *tx,
        workflow.id,
        UpdateWorkflowExecutionInput {
            status: Some(ExecutionStatus::Completed),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (ack, frontier) = Output::recorded_ack_controls(&mut tx, &accepted, None)
        .await
        .unwrap();
    let ProtectedQueueAck::Controls(ack) = ack else {
        panic!("native acknowledgement expected")
    };
    assert_eq!(ack.items[0].id, items[0].id);
    frontier.ensure_fresh_on(&mut tx).await.unwrap();
    tx.rollback().await.unwrap();
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn recorded_workflow_log_claim_is_exact_and_single_use() {
    use attune_common::{
        log_delivery::WorkflowCredential,
        models::{
            ArtifactClassification, ArtifactType, ArtifactVisibility, OwnerType,
            RetentionPolicyType,
        },
        repositories::{
            artifact::{ArtifactRepository, ArtifactVersionRepository, CreateArtifactInput},
            runtime_authority::RuntimeAuthorityRepository as Authority,
            workflow::{CreateWorkflowExecutionInput, WorkflowExecutionRepository},
            workflow_log_outbox::{WorkflowLogClaim, WorkflowLogOutboxRepository as Logs},
        },
    };
    let db = create_test_pool().await.unwrap();
    let (db, snapshot, policy, human) =
        fixture_with_queue_shape(db, false, false, None, false, false, None).await;
    let definition = snapshot.executable.workflow_definition.as_ref().unwrap();
    let mut tx = db.begin().await.unwrap();
    let (_, execution, _) = admit_and_lease(&mut tx, &snapshot, &policy, human).await;
    let workflow = WorkflowExecutionRepository::create(
        &mut *tx,
        CreateWorkflowExecutionInput {
            execution: execution.id,
            workflow_def: definition.id,
            task_graph: definition.definition.clone(),
            variables: json!({}),
            status: ExecutionStatus::Running,
        },
    )
    .await
    .unwrap();
    let artifact = ArtifactRepository::create_or_get(
        &mut tx,
        CreateArtifactInput {
            r#ref: format!("{}.workflow.log", execution.action_ref),
            scope: OwnerType::Action,
            owner: execution.action_ref.clone(),
            r#type: ArtifactType::FileText,
            visibility: ArtifactVisibility::Public,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 1,
            name: None,
            description: None,
            content_type: Some("text/plain".into()),
            data: None,
        },
    )
    .await
    .unwrap();
    let version = ArtifactVersionRepository::create_workflow_log_pending(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        "text/plain".into(),
        execution.id,
        json!({"kind":"workflow_log"}),
    )
    .await
    .unwrap();
    Logs::enqueue_append(&mut tx, workflow.id, b"abc")
        .await
        .unwrap();
    Logs::enqueue_seal(&mut tx, workflow.id).await.unwrap();
    tx.commit().await.unwrap();

    let claimant = Uuid::new_v4();
    let lease = std::time::Duration::from_secs(30);
    let WorkflowLogClaim::Claimed(append) = Logs::claim_next_with_state(db.pool(), claimant, lease)
        .await
        .unwrap()
    else {
        panic!("prepared workflow log append was unavailable");
    };
    Logs::assign_delivery_sequence(db.pool(), append.id, claimant, 0)
        .await
        .unwrap();
    let mut claim = WorkflowCredential {
        outbox: append.id,
        version: version.id,
        claim: claimant,
        attempt: append.attempt_count,
    };
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let mut tx = db.begin().await.unwrap();
    for wrong in [
        WorkflowCredential {
            attempt: claim.attempt + 1,
            ..claim.clone()
        },
        WorkflowCredential {
            version: claim.version + 1,
            ..claim.clone()
        },
        WorkflowCredential {
            claim: Uuid::new_v4(),
            ..claim.clone()
        },
    ] {
        assert!(
            Logs::require_recorded_delivery(&mut tx, &wrong, execution.id)
                .await
                .is_err()
        );
    }
    let proof = Logs::require_recorded_delivery(&mut tx, &claim, execution.id)
        .await
        .unwrap();
    assert!(
        Logs::require_published_recorded_delivery(&mut tx, &version)
            .await
            .is_err(),
        "workflow log metadata without a published native close is not read proof"
    );
    proof.require_append(0, 3, abc).unwrap();
    assert!(proof.require_append(1, 3, abc).is_err());
    assert!(proof.require_append(0, 3, &"0".repeat(64)).is_err());
    assert!(proof.require_seal(false).is_err());
    tx.rollback().await.unwrap();
    assert!(Logs::mark_delivered(db.pool(), append.id, claimant)
        .await
        .unwrap());

    let WorkflowLogClaim::Claimed(seal) = Logs::claim_next_with_state(db.pool(), claimant, lease)
        .await
        .unwrap()
    else {
        panic!("prepared workflow log seal was unavailable");
    };
    let mut tx = db.begin().await.unwrap();
    assert!(
        Logs::require_recorded_delivery(&mut tx, &claim, execution.id)
            .await
            .is_err()
    );
    claim.outbox = seal.id;
    claim.attempt = seal.attempt_count;
    let proof = Logs::require_recorded_delivery(&mut tx, &claim, execution.id)
        .await
        .unwrap();
    proof.require_seal(false).unwrap();
    assert!(proof.require_seal(true).is_err());
    assert!(proof.require_append(0, 3, abc).is_err());
    Authority::revoke_admission(&mut tx, proof.producer.admission)
        .await
        .unwrap();
    assert!(
        Logs::require_recorded_delivery(&mut tx, &claim, execution.id)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    db.cleanup().await.unwrap();
}

async fn admit_and_lease(
    conn: &mut sqlx::PgConnection,
    snapshot: &ExecutionExecutableSnapshot,
    policy: &RuntimePolicy,
    human: i64,
) -> (
    attune_common::models::WorkQueue,
    attune_common::models::Execution,
    Vec<attune_common::models::WorkQueueItem>,
) {
    admit_and_lease_group(conn, snapshot, policy, human, 1, None).await
}

async fn admit_and_lease_group(
    conn: &mut sqlx::PgConnection,
    snapshot: &ExecutionExecutableSnapshot,
    policy: &RuntimePolicy,
    human: i64,
    count: usize,
    dispatch_id: Option<i64>,
) -> (
    attune_common::models::WorkQueue,
    attune_common::models::Execution,
    Vec<attune_common::models::WorkQueueItem>,
) {
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(conn)
        .await
        .unwrap();
    let queue =
        WorkQueueRepository::find_by_ref(&mut *conn, &format!("{}.inbox", policy.owner.pack_ref))
            .await
            .unwrap()
            .unwrap();
    let queue = WorkQueueRepository::update(
        &mut *conn,
        queue.id,
        UpdateWorkQueueInput {
            config: Some(json!({"ack_contract":{"version":2},"dispatch":{"retry_limit":3}})),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let revision = Authority::capture_policy(conn, policy).await.unwrap();
    Authority::activate_policy(conn, revision.id).await.unwrap();
    let mut accepted = Vec::with_capacity(count);
    for index in 0..count {
        let item = accepted_record(conn, &queue, snapshot, human, json!({})).await;
        if count > 1 {
            WorkQueueItemRepository::update(
                &mut *conn,
                item.id,
                UpdateWorkQueueItemInput {
                    status: Some(WorkQueueItemStatus::Retry),
                    attempt_count: Some(2 + index as i32),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        accepted.push(item);
    }
    let admission = Admission::queue_batch(conn, &queue, &accepted, snapshot)
        .await
        .unwrap();
    let execution = ExecutionRepository::create_pinned(
        &mut *conn,
        CreateExecutionInput {
            action: Some(snapshot.executable.action.id),
            action_ref: snapshot.executable.action.r#ref.clone(),
            permission_set_refs: admission.authority().selected_refs.clone(),
            status: ExecutionStatus::Requested,
            ..Default::default()
        },
        snapshot,
    )
    .await
    .unwrap();
    let record = admission
        .attach(conn, RuntimeOwner::Execution(execution.id))
        .await
        .unwrap();
    let binding = SchemaContractRepository::materialize_action_pair(conn, snapshot)
        .await
        .unwrap();
    SchemaContractRepository::attach(conn, BindingOwner::Execution, execution.id, &binding)
        .await
        .unwrap();
    let items = WorkQueueItemRepository::lease_next_batch(
        &mut *conn,
        LeaseWorkQueueItemsInput {
            queue: queue.id,
            ready_statuses: vec![WorkQueueItemStatus::Queued, WorkQueueItemStatus::Retry],
            limit: count as i64,
            separate_requesters: false,
            batch_coalescing: None,
            leased_execution: Some(execution.id),
            lease_token: Uuid::new_v4(),
            lease_expires_at: Utc::now() + Duration::minutes(5),
        },
    )
    .await
    .unwrap();
    let ids = items.iter().map(|item| item.id).collect::<Vec<_>>();
    Contributors::capture_queue_execution(conn, execution.id, &ids)
        .await
        .unwrap();
    Batch::capture_managed(conn, record.id, &queue, &items, dispatch_id, QUEUE_KEY)
        .await
        .unwrap();
    (queue, execution, items)
}
