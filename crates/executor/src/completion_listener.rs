//! Completion Listener - Handles execution completion notifications
//!
//! This module is responsible for:
//! - Listening for ExecutionCompleted messages from workers
//! - Releasing queue slots via QueueManager
//! - Updating execution status in database (if needed)
//! - Detecting inquiry requests in execution results
//! - Creating inquiries for human-in-the-loop workflows
//! - Enabling FIFO execution ordering by notifying waiting executions
//! - Advancing workflow orchestration when child task executions complete

use anyhow::Result;
use attune_common::{
    models::{
        enums::ExecutionStatus, workflow::WorkflowTaskWaitTarget, Execution, WorkQueueAck,
        WorkQueueAckItem, WorkQueueDispatch, WorkQueueDispatchStatus, WorkQueueItem,
        WorkQueueItemStatus,
    },
    mq::{
        Consumer, ExecutionCompletedPayload, ExecutionRequestedPayload, MessageEnvelope,
        MessageType, MqError, Publisher,
    },
    repositories::{
        execution::{ExecutionRepository, UpdateExecutionInput},
        manager_assignment::{
            ManagerAssignmentRepository, ManagerCompletionReceipt, MANAGER_COMPLETION_SOURCE,
        },
        recorded_consumer_observations::RecordedConsumerIdentity,
        work_queue::{
            UpdateWorkQueueDispatchInput, UpdateWorkQueueItemInput, WorkQueueDispatchRepository,
            WorkQueueItemRepository, WorkQueueItemSearchFilters, WorkQueueRepository,
        },
        work_queue_output::{AcceptedQueueCompletion, WorkQueueOutputRepository as QueueOutput},
        FindById, Patch, Update,
    },
};
use serde_json::{json, Value as JsonValue};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::{
    num::NonZeroUsize,
    sync::{atomic::AtomicUsize, Arc},
};
use tracing::{debug, error, info, warn};

use crate::{
    queue_manager::ExecutionQueueManager,
    scheduler::{ExecutionScheduler, SchedulerMetadataCaches},
    work_queue_events,
};

type QueueAckValidation = std::result::Result<WorkQueueAck, (&'static str, String)>;
const MAX_CONCURRENT_COMPLETIONS: usize = 4;

/// Completion listener that handles execution completion messages
pub struct CompletionListener {
    pool: PgPool,
    consumer: Arc<Consumer>,
    publisher: Arc<Publisher>,
    queue_manager: Arc<ExecutionQueueManager>,
    /// Round-robin counter shared with the scheduler for dispatching workflow
    /// successor tasks to workers.
    round_robin_counter: Arc<AtomicUsize>,
    /// Root directory for file-backed artifacts (workflow logs).
    artifacts_dir: Arc<String>,
    workflow_log_transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
    workflow_log_segment_max_bytes: usize,
    workflow_log_flush_interval_ms: u64,
    encryption_key: Option<String>,
    recorded_identity: Option<Arc<RecordedConsumerIdentity>>,
    metadata_caches: Arc<SchedulerMetadataCaches>,
}

struct QueueDispatchCompletionFailure {
    recorded: Option<AcceptedQueueCompletion>,
    retry_limit: u32,
    error_code: &'static str,
    error_message: String,
}

impl CompletionListener {
    fn retryable_mq_error(error: &MqError) -> Option<MqError> {
        Some(match error {
            MqError::Connection(msg) => MqError::Connection(msg.clone()),
            MqError::Channel(msg) => MqError::Channel(msg.clone()),
            MqError::Publish(msg) => MqError::Publish(msg.clone()),
            MqError::Timeout(msg) => MqError::Timeout(msg.clone()),
            MqError::Pool(msg) => MqError::Pool(msg.clone()),
            MqError::Lapin(err) => MqError::Connection(err.to_string()),
            _ => return None,
        })
    }

    fn retryable_completion_error(error: &anyhow::Error, keyed: bool) -> Option<MqError> {
        if let Some(error) = error.chain().find_map(|cause| {
            cause
                .downcast_ref::<MqError>()
                .and_then(Self::retryable_mq_error)
        }) {
            return Some(error);
        }
        if !keyed {
            return None;
        }
        if let Some(error) =
            error
                .chain()
                .find_map(|cause| match cause.downcast_ref::<attune_common::Error>() {
                    Some(attune_common::Error::Timeout(message)) => {
                        Some(MqError::Timeout(message.clone()))
                    }
                    Some(attune_common::Error::ExecutionContention(message)) => {
                        Some(MqError::Pool(message.clone()))
                    }
                    Some(attune_common::Error::MessageQueue(error)) => {
                        Self::retryable_mq_error(error)
                    }
                    _ => None,
                })
        {
            return Some(error);
        }
        let database_error = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<sqlx::Error>())?;
        let transient = match database_error {
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::WorkerCrashed => true,
            sqlx::Error::Database(error) => error.code().is_some_and(|code| {
                code.starts_with("08")
                    || matches!(
                        code.as_ref(),
                        "40001"
                            | "40P01"
                            | "55P03"
                            | "57014"
                            | "57P01"
                            | "57P02"
                            | "57P03"
                            | "53300"
                    )
            }),
            _ => false,
        };
        transient.then(|| MqError::Pool(database_error.to_string()))
    }

    /// Create a new completion listener
    #[allow(clippy::too_many_arguments)] // Explicit service dependencies keep listener ownership clear.
    pub(crate) fn new(
        pool: PgPool,
        consumer: Arc<Consumer>,
        publisher: Arc<Publisher>,
        queue_manager: Arc<ExecutionQueueManager>,
        artifacts_dir: impl Into<String>,
        encryption_key: Option<String>,
        metadata_caches: Arc<SchedulerMetadataCaches>,
        workflow_log_segment_max_bytes: usize,
        workflow_log_flush_interval_ms: u64,
    ) -> Self {
        let artifacts_dir = artifacts_dir.into();
        let workflow_log_transport = Arc::new(
            attune_common::artifact_transport::VolumeTransport::new(&artifacts_dir),
        );
        Self {
            pool,
            consumer,
            publisher,
            queue_manager,
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
            artifacts_dir: Arc::new(artifacts_dir),
            workflow_log_transport,
            workflow_log_segment_max_bytes,
            workflow_log_flush_interval_ms,
            encryption_key,
            recorded_identity: None,
            metadata_caches,
        }
    }

    pub(crate) fn with_workflow_log_transport(
        mut self,
        workflow_log_transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
    ) -> Self {
        self.workflow_log_transport = workflow_log_transport;
        self
    }

    pub(crate) fn with_recorded_identity(
        mut self,
        identity: Option<Arc<RecordedConsumerIdentity>>,
    ) -> Self {
        self.recorded_identity = identity;
        self
    }

    /// Start processing execution completed messages
    pub async fn start(&self, requested_parallelism: NonZeroUsize) -> Result<()> {
        // A manager receipt holds one session while the handler works on
        // another. Reserve pool capacity for routing and the other consumers.
        let pool_budget = self.pool.options().get_max_connections().saturating_sub(2) / 2;
        let parallelism = NonZeroUsize::new(
            (pool_budget as usize)
                .min(MAX_CONCURRENT_COMPLETIONS)
                .min(requested_parallelism.get()),
        )
        .unwrap_or(NonZeroUsize::MIN);
        let keyed = parallelism > NonZeroUsize::MIN;
        info!(
            completion_concurrency = parallelism.get(),
            "Starting completion listener"
        );

        let pool = self.pool.clone();
        let publisher = self.publisher.clone();
        let queue_manager = self.queue_manager.clone();
        let round_robin_counter = self.round_robin_counter.clone();
        let artifacts_dir = self.artifacts_dir.clone();
        let encryption_key = self.encryption_key.clone();
        let recorded_identity = self.recorded_identity.clone();
        let metadata_caches = self.metadata_caches.clone();
        let workflow_log_transport = self.workflow_log_transport.clone();
        let workflow_log_segment_max_bytes = self.workflow_log_segment_max_bytes;
        let workflow_log_flush_interval_ms = self.workflow_log_flush_interval_ms;

        let handle = move |envelope: MessageEnvelope<ExecutionCompletedPayload>| {
            let pool = pool.clone();
            let publisher = publisher.clone();
            let queue_manager = queue_manager.clone();
            let round_robin_counter = round_robin_counter.clone();
            let artifacts_dir = artifacts_dir.clone();
            let encryption_key = encryption_key.clone();
            let recorded_identity = recorded_identity.clone();
            let metadata_caches = metadata_caches.clone();
            let workflow_log_transport = workflow_log_transport.clone();

            async move {
                let receipt = if envelope.headers.source_service.as_deref()
                    == Some(MANAGER_COMPLETION_SOURCE)
                {
                    match ManagerAssignmentRepository::begin_completion_processing(
                        &pool,
                        envelope.message_id,
                        &envelope.payload,
                    )
                    .await
                    {
                        Ok(ManagerCompletionReceipt::Process(receipt)) => Some(receipt),
                        Ok(ManagerCompletionReceipt::AlreadyProcessed) => return Ok(()),
                        Ok(ManagerCompletionReceipt::Busy) if keyed => {
                            return Err(MqError::Pool("Manager completion receipt is busy".into()));
                        }
                        Ok(ManagerCompletionReceipt::Busy) => return Ok(()),
                        Err(attune_common::Error::PermissionDenied(_)) => {
                            return Err(MqError::InvalidMessage(
                                "Manager completion does not match its outbox event".into(),
                            ));
                        }
                        Err(error) => return Err(MqError::Pool(error.to_string())),
                    }
                } else {
                    None
                };
                let result = Box::pin(Self::process_execution_completed(
                    &pool,
                    &publisher,
                    &queue_manager,
                    &round_robin_counter,
                    artifacts_dir.as_str(),
                    &workflow_log_transport,
                    workflow_log_segment_max_bytes,
                    workflow_log_flush_interval_ms,
                    encryption_key.as_deref(),
                    recorded_identity.as_deref(),
                    &metadata_caches,
                    keyed,
                    &envelope,
                ))
                .await;
                if let Some(receipt) = receipt {
                    receipt
                        .release(result.is_ok())
                        .await
                        .map_err(|error| MqError::Pool(error.to_string()))?;
                    if let Err(error) = result {
                        if keyed {
                            if let Some(error) = Self::retryable_completion_error(&error, keyed) {
                                return Err(error);
                            }
                        }
                        // The API retries the durable event until the executor
                        // records its receipt. Avoid hot broker requeue here.
                        warn!(%error, "Manager completion deferred");
                    }
                    return Ok(());
                }
                if let Err(e) = result {
                    error!("Error processing execution completion: {}", e);
                    if let Some(mq_err) = Self::retryable_completion_error(&e, keyed) {
                        return Err(mq_err);
                    }
                    return Err(format!("Failed to process execution completion: {}", e).into());
                }
                Ok(())
            }
        };

        if !keyed {
            self.consumer.consume_with_handler(handle).await?;
        } else {
            let pool = self.pool.clone();
            self.consumer
                .consume_with_keyed_handler(
                    parallelism,
                    move |envelope: &MessageEnvelope<ExecutionCompletedPayload>| {
                        let pool = pool.clone();
                        let execution = envelope.payload.execution_id;
                        async move {
                            ExecutionRepository::completion_workflow_key(&pool, execution)
                                .await
                                .map_err(|error| MqError::Pool(error.to_string()))
                        }
                    },
                    handle,
                )
                .await?;
        }

        Ok(())
    }

    /// Process an execution completed message
    #[allow(clippy::too_many_arguments)] // Explicit service dependencies keep handler ownership clear.
    fn process_execution_completed<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        queue_manager: &'a ExecutionQueueManager,
        round_robin_counter: &'a AtomicUsize,
        artifacts_dir: &'a str,
        workflow_log_transport: &'a Arc<
            dyn attune_common::artifact_transport::ArtifactFileTransport,
        >,
        workflow_log_segment_max_bytes: usize,
        workflow_log_flush_interval_ms: u64,
        encryption_key: Option<&'a str>,
        recorded_identity: Option<&'a RecordedConsumerIdentity>,
        metadata_caches: &'a SchedulerMetadataCaches,
        keyed: bool,
        envelope: &'a MessageEnvelope<ExecutionCompletedPayload>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            debug!(
            "Processing MQ message (type: {:?}, message_id: {}, correlation_id: {}, execution_id: {}, action_id: {})",
            envelope.message_type,
            envelope.message_id,
            envelope.correlation_id,
            envelope.payload.execution_id,
            envelope.payload.action_id,
        );

            let execution_id = envelope.payload.execution_id;
            let action_id = envelope.payload.action_id;

            info!(
                "Processing completion for execution: {} (action: {})",
                execution_id, action_id
            );

            // Verify execution exists in database
            let mut execution = ExecutionRepository::find_by_id(pool, execution_id).await?;

            if let Some(ref exec) = execution.clone() {
                execution = Some(
                    Self::handle_queue_dispatch_completion(pool, publisher, exec, encryption_key)
                        .await?,
                );
            }

            if let Some(ref exec) = execution {
                debug!(
                    "Execution {} found with status: {:?}",
                    execution_id, exec.status
                );

                Box::pin(ExecutionScheduler::release_target_waits(
                    pool,
                    publisher,
                    WorkflowTaskWaitTarget::Execution(exec.id),
                    encryption_key,
                ))
                .await?;

                // Check if this execution is a workflow child task and advance the
                // workflow orchestration (schedule successor tasks or complete the
                // workflow).
                if exec.workflow_task.is_some() {
                    info!(
                        "Execution {} is a workflow task, advancing workflow",
                        execution_id
                    );
                    match ExecutionScheduler::maybe_retry_workflow_task(
                        pool,
                        publisher,
                        exec,
                        encryption_key,
                        recorded_identity,
                    )
                    .await
                    {
                        Ok(true) => {
                            info!(
                            "Execution {} scheduled a workflow retry; delaying workflow advancement",
                            execution_id
                        );
                            return Ok(());
                        }
                        Ok(false) => {}
                        Err(e) => {
                            error!(
                                "Failed to schedule workflow retry for execution {}: {}",
                                execution_id, e
                            );
                            // A refused/contended retry must not become ordinary
                            // workflow advancement. Let the listener handle the error.
                            return Err(e);
                        }
                    }
                    if let Err(e) = ExecutionScheduler::advance_workflow(
                        pool,
                        publisher,
                        round_robin_counter,
                        artifacts_dir,
                        workflow_log_transport,
                        workflow_log_segment_max_bytes,
                        workflow_log_flush_interval_ms,
                        encryption_key,
                        exec,
                        metadata_caches,
                    )
                    .await
                    {
                        error!(
                            "Failed to advance workflow for execution {}: {}",
                            execution_id, e
                        );
                        if let Some(mq_err) = Self::retryable_completion_error(&e, keyed) {
                            return Err(mq_err.into());
                        }
                        if envelope.headers.source_service.as_deref()
                            == Some(MANAGER_COMPLETION_SOURCE)
                        {
                            return Err(e);
                        }
                        // Non-retryable workflow advancement errors are logged but
                        // do not fail the entire completion processing path.
                    }
                }
            } else {
                warn!(
                    "Execution {} not found in database, but still releasing queue slot",
                    execution_id
                );
            }

            // Release queue slot for this action
            info!(
                "Releasing queue slot for action {} (execution {} completed)",
                action_id, execution_id
            );

            match queue_manager.release_active_slot(execution_id).await {
                Ok(release) => {
                    if let Some(release) = release {
                        if let Some(next_execution_id) = release.next_execution_id {
                            info!(
                                "Queue slot released for action {}, next execution {} can proceed",
                                action_id, next_execution_id
                            );
                            if let Err(republish_err) = Self::publish_execution_requested(
                                pool,
                                publisher,
                                action_id,
                                next_execution_id,
                                encryption_key,
                            )
                            .await
                            {
                                queue_manager
                                    .restore_active_slot(execution_id, &release)
                                    .await?;
                                return Err(republish_err);
                            }
                        } else {
                            debug!(
                                "Queue slot released for action {}, no executions waiting",
                                action_id
                            );
                        }
                    } else {
                        debug!(
                            "Execution {} had no active queue slot to release",
                            execution_id
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "Failed to release queue slot for action {}: {}",
                        action_id, e
                    );
                    return Err(e);
                }
            }

            // Get queue statistics for logging only when they will be used.
            if tracing::enabled!(tracing::Level::DEBUG) {
                if let Some(stats) = queue_manager.get_queue_stats(action_id).await {
                    debug!(
                        "Queue stats for action {}: {} active, {} queued, {} total completed",
                        action_id, stats.active_count, stats.queue_length, stats.total_completed
                    );
                }
            }

            info!(
                "Successfully processed completion for execution: {} (action: {})",
                execution_id, action_id
            );

            Ok(())
        })
    }

    async fn handle_queue_dispatch_completion(
        pool: &PgPool,
        publisher: &Publisher,
        execution: &Execution,
        encryption_key: Option<&str>,
    ) -> Result<Execution> {
        let Some(dispatch) =
            WorkQueueDispatchRepository::find_by_execution(pool, execution.id).await?
        else {
            return Ok(execution.clone());
        };

        if Self::is_terminal_dispatch_status(dispatch.status) {
            return Ok(execution.clone());
        }

        let leased_items = WorkQueueItemRepository::search(
            pool,
            &WorkQueueItemSearchFilters {
                leased_execution: Some(execution.id),
                statuses: Some(vec![WorkQueueItemStatus::Leased]),
                limit: dispatch.leased_item_count.max(1) as u32,
                ..Default::default()
            },
        )
        .await?
        .rows;

        let mut tx = pool.begin().await?;
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        let queue = WorkQueueRepository::find_by_id_for_share(&mut tx, dispatch.queue).await?;
        let locked_items =
            Self::lock_queue_completion_items(&mut tx, execution.id, &leased_items).await;
        let Some(dispatch) =
            WorkQueueDispatchRepository::find_by_execution_for_update(&mut tx, execution.id)
                .await?
        else {
            return Ok(execution.clone());
        };
        if Self::is_terminal_dispatch_status(dispatch.status) {
            return Ok(execution.clone());
        }
        locked_items?;
        let recorded = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut tx, execution.id).await?;
        let accepted_completion = if recorded {
            let queue = queue
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Recorded queue completion is missing its queue"))?;
            Some(
                QueueOutput::accepted_completion_config(&mut tx, queue, execution, &leased_items)
                    .await?,
            )
        } else {
            None
        };
        use attune_common::repositories::work_queue_bulk::WorkQueueBulkRepository;
        let api_retry_limit =
            WorkQueueBulkRepository::api_retry_limit(&mut tx, dispatch.id).await?;
        let api_delivery = api_retry_limit.is_some();
        let (expected_ack_version, retry_limit) = match (&accepted_completion, queue.as_ref()) {
            (Some(binding), _) => (binding.ack_version(), binding.retry_limit()),
            (None, Some(queue)) => (
                Self::expected_ack_version_from_queue_config(&queue.config),
                Self::retry_limit_from_queue_config(&queue.config),
            ),
            (None, None) => {
                warn!(
                    "Queue dispatch {} references missing queue {}",
                    dispatch.id, dispatch.queue
                );
                (1, 0)
            }
        };

        let retry_limit = api_retry_limit.flatten().unwrap_or(retry_limit);
        if !api_delivery {
            if let Err(message) = Self::validate_execution_queue_metadata(
                execution,
                &dispatch,
                &leased_items,
                expected_ack_version,
            ) {
                return Self::fail_queue_dispatch_completion(
                    tx,
                    pool,
                    execution,
                    &dispatch,
                    &leased_items,
                    QueueDispatchCompletionFailure {
                        recorded: accepted_completion,
                        retry_limit,
                        error_code: "queue_dispatch_metadata_mismatch",
                        error_message: message,
                    },
                    publisher,
                )
                .await;
            }
        }

        if leased_items.is_empty() {
            return Self::fail_queue_dispatch_completion(
                tx,
                pool,
                execution,
                &dispatch,
                &leased_items,
                QueueDispatchCompletionFailure {
                    recorded: accepted_completion,
                    retry_limit,
                    error_code: "queue_dispatch_items_missing",
                    error_message: format!(
                        "queue dispatch {} for execution {} had no leased items to finalize",
                        dispatch.id, execution.id
                    ),
                },
                publisher,
            )
            .await;
        }

        let expected_item_ids: Vec<_> = leased_items.iter().map(|item| item.id).collect();
        let (validation, recorded_origins) = if api_delivery {
            let current = ExecutionRepository::find_by_id_for_update(&mut tx, execution.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Bulk dispatch execution is missing"))?;
            if !matches!(
                current.status,
                ExecutionStatus::Completed
                    | ExecutionStatus::Failed
                    | ExecutionStatus::Cancelled
                    | ExecutionStatus::Timeout
                    | ExecutionStatus::Abandoned
            ) {
                return Ok(current);
            }
            if let Some(accepted) = &accepted_completion {
                QueueOutput::require_closed_recorded_producer(&mut tx, accepted).await?;
            }
            let ack = WorkQueueBulkRepository::completion_ack(
                &mut tx,
                dispatch.id,
                &expected_item_ids,
                expected_ack_version,
            )
            .await?;
            (Ok(ack), None)
        } else if let Some(accepted) = &accepted_completion {
            use attune_common::repositories::delegated_execution::ProtectedQueueAck;
            let (ack, origins) =
                QueueOutput::recorded_ack_controls(&mut tx, accepted, encryption_key).await?;
            let validation = match ack {
                ProtectedQueueAck::Controls(ack) => Ok(ack),
                _ => Err((
                    "queue_ack_invalid",
                    "Recorded queue acknowledgement is missing or invalid".into(),
                )),
            };
            (validation, Some(origins))
        } else {
            (
                Self::queue_ack_for_completion(
                    &mut tx,
                    execution,
                    &expected_item_ids,
                    expected_ack_version,
                    encryption_key,
                )
                .await?,
                None,
            )
        };
        let queue_ack = match validation {
            Ok(queue_ack) => queue_ack,
            Err((error_code, message)) => {
                return Self::fail_queue_dispatch_completion(
                    tx,
                    pool,
                    execution,
                    &dispatch,
                    &leased_items,
                    QueueDispatchCompletionFailure {
                        recorded: accepted_completion,
                        retry_limit,
                        error_code,
                        error_message: message,
                    },
                    publisher,
                )
                .await;
            }
        };

        for leased_item in &leased_items {
            let ack_item = queue_ack
                .item_for(leased_item.id)
                .expect("validated queue acknowledgement must include every leased item");
            let requested_status = Self::ack_status_to_item_status(ack_item);
            let new_status =
                Self::apply_retry_limit(requested_status, leased_item.attempt_count, retry_limit);
            let ack_summary = Self::ack_summary_json(ack_item, new_status);
            let last_error = Self::ack_item_error_json(ack_item, new_status, retry_limit);
            let ack_index = queue_ack
                .items
                .iter()
                .position(|item| item.id == leased_item.id)
                .expect("validated acknowledgement index is present");
            let protected_output = if api_delivery {
                QueueOutput::status_only_item_metadata(new_status, ack_summary, last_error)
            } else {
                QueueOutput::prepare_item_metadata(
                    &mut tx,
                    execution.id,
                    ack_index,
                    new_status,
                    ack_summary,
                    last_error,
                    encryption_key,
                )
                .await?
            };
            let ack_summary = protected_output.summary.clone();
            let last_error = protected_output.error.clone();

            let updated_item = WorkQueueItemRepository::update_if_statuses(
                &mut *tx,
                leased_item.id,
                &[WorkQueueItemStatus::Leased],
                UpdateWorkQueueItemInput {
                    status: Some(new_status),
                    leased_execution: Some(Patch::Clear),
                    lease_token: Some(Patch::Clear),
                    lease_expires_at: Some(Patch::Clear),
                    last_error: Some(match last_error {
                        Some(last_error) => Patch::Set(last_error),
                        None => Patch::Clear,
                    }),
                    ack_summary: Some(Patch::Set(ack_summary)),
                    ..Default::default()
                },
            )
            .await?;

            if updated_item.is_none() {
                return Err(anyhow::anyhow!(
                    "leased queue item {} disappeared while finalizing dispatch {}",
                    leased_item.id,
                    dispatch.id
                ));
            }
            attune_common::repositories::work_queue_output::WorkQueueOutputRepository::persist_item_metadata(
                &mut tx,leased_item.id,&protected_output,
            ).await?;
        }

        WorkQueueDispatchRepository::update(
            &mut *tx,
            dispatch.id,
            UpdateWorkQueueDispatchInput {
                status: Some(WorkQueueDispatchStatus::Completed),
                ..Default::default()
            },
        )
        .await?;
        if let Some(accepted) = &accepted_completion {
            accepted.ensure_fresh_on(&mut tx).await?;
        }
        if let Some(origins) = &recorded_origins {
            origins.ensure_fresh_on(&mut tx).await?;
        }
        tx.commit().await?;

        for item in &leased_items {
            if let Err(error) = Box::pin(ExecutionScheduler::release_target_waits(
                pool,
                publisher,
                WorkflowTaskWaitTarget::WorkQueueItem(item.id),
                encryption_key,
            ))
            .await
            {
                warn!(
                    "Failed to reconcile workflow waits for queue item {}: {}",
                    item.id, error
                );
            }
        }

        info!(
            "Finalized queue dispatch {} for execution {} with {} leased item(s)",
            dispatch.id,
            execution.id,
            leased_items.len()
        );

        if let Some(queue) = queue.as_ref() {
            if let Err(error) = work_queue_events::maybe_emit_queue_empty(
                pool,
                publisher,
                queue,
                &dispatch,
                execution,
                leased_items.len(),
                WorkQueueDispatchStatus::Completed,
            )
            .await
            {
                warn!(
                    "Failed to emit queue_empty event for queue '{}' dispatch {}: {}",
                    queue.r#ref, dispatch.id, error
                );
            }
        }

        Ok(execution.clone())
    }

    async fn fail_queue_dispatch_completion(
        mut tx: Transaction<'_, Postgres>,
        pool: &PgPool,
        execution: &Execution,
        dispatch: &WorkQueueDispatch,
        leased_items: &[WorkQueueItem],
        failure: QueueDispatchCompletionFailure,
        publisher: &Publisher,
    ) -> Result<Execution> {
        if let Some(accepted) = &failure.recorded {
            QueueOutput::require_closed_recorded_producer(&mut tx, accepted).await?;
        } else {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::require_closed_output(&mut tx, execution.id).await?;
        }
        let retry_error = json!({
            "code": failure.error_code,
            "message": failure.error_message,
            "execution_id": execution.id,
            "dispatch_id": dispatch.id,
        });

        for leased_item in leased_items {
            let new_status = Self::apply_retry_limit(
                WorkQueueItemStatus::Retry,
                leased_item.attempt_count,
                failure.retry_limit,
            );
            let updated_item = WorkQueueItemRepository::update_if_statuses(
                &mut *tx,
                leased_item.id,
                &[WorkQueueItemStatus::Leased],
                UpdateWorkQueueItemInput {
                    status: Some(new_status),
                    leased_execution: Some(Patch::Clear),
                    lease_token: Some(Patch::Clear),
                    lease_expires_at: Some(Patch::Clear),
                    last_error: Some(Patch::Set(retry_error.clone())),
                    ack_summary: Some(Patch::Set(json!({
                        "status": "retry",
                        "effective_status": new_status,
                    }))),
                    ..Default::default()
                },
            )
            .await?;

            if updated_item.is_none() {
                return Err(anyhow::anyhow!(
                    "leased queue item {} disappeared while failing dispatch {}",
                    leased_item.id,
                    dispatch.id
                ));
            }
        }

        let dispatch_status = Self::dispatch_status_for_execution(execution.status);
        WorkQueueDispatchRepository::update(
            &mut *tx,
            dispatch.id,
            UpdateWorkQueueDispatchInput {
                status: Some(dispatch_status),
                ..Default::default()
            },
        )
        .await?;

        let updated_execution = if execution.status == ExecutionStatus::Completed {
            ExecutionRepository::update(
                &mut *tx,
                execution.id,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Failed),
                    result: Some(Self::queue_ack_failure_result(
                        execution.result.clone(),
                        failure.error_code,
                        retry_error["message"]
                            .as_str()
                            .unwrap_or("queue acknowledgement failed"),
                    )),
                    ..Default::default()
                },
            )
            .await?
        } else {
            execution.clone()
        };

        if let Some(accepted) = &failure.recorded {
            accepted.ensure_fresh_on(&mut tx).await?;
        }
        tx.commit().await?;

        warn!(
            "Queue dispatch {} for execution {} failed queue acknowledgement validation: {}",
            dispatch.id,
            execution.id,
            retry_error["message"]
                .as_str()
                .unwrap_or("queue acknowledgement failed")
        );

        if let Some(queue) = WorkQueueRepository::find_by_id(pool, dispatch.queue).await? {
            if let Err(error) = work_queue_events::maybe_emit_queue_empty(
                pool,
                publisher,
                &queue,
                dispatch,
                &updated_execution,
                leased_items.len(),
                dispatch_status,
            )
            .await
            {
                warn!(
                    "Failed to emit queue_empty event for queue '{}' dispatch {}: {}",
                    queue.r#ref, dispatch.id, error
                );
            }
        }

        Ok(updated_execution)
    }

    fn expected_ack_version_from_queue_config(queue: &serde_json::Value) -> i32 {
        serde_json::from_value::<attune_common::models::WorkQueueConfig>(queue.clone())
            .ok()
            .and_then(|config| config.ack_contract.map(|ack| ack.version))
            .filter(|version| *version >= 1)
            .unwrap_or(1)
    }

    fn retry_limit_from_queue_config(queue: &serde_json::Value) -> u32 {
        serde_json::from_value::<attune_common::models::WorkQueueConfig>(queue.clone())
            .ok()
            .and_then(|config| config.dispatch.and_then(|dispatch| dispatch.retry_limit))
            .unwrap_or(0)
    }

    async fn lock_queue_completion_items(
        conn: &mut PgConnection,
        execution: i64,
        items: &[WorkQueueItem],
    ) -> Result<()> {
        let mut ordered = items.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|item| item.id);
        for expected in ordered {
            let current = WorkQueueItemRepository::find_by_id_for_update(conn, expected.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Queue completion lease is unavailable"))?;
            if current.status != WorkQueueItemStatus::Leased
                || current.leased_execution != Some(execution)
                || current.lease_token.is_none()
                || current.lease_token != expected.lease_token
                || current.attempt_count != expected.attempt_count
                || current.queue != expected.queue
            {
                anyhow::bail!("Queue completion lease changed");
            }
        }
        Ok(())
    }

    async fn queue_ack_for_completion(
        conn: &mut PgConnection,
        execution: &Execution,
        expected_item_ids: &[i64],
        expected_ack_version: i32,
        encryption_key: Option<&str>,
    ) -> Result<QueueAckValidation> {
        use attune_common::repositories::delegated_execution::{
            DelegatedExecutionRepository, ProtectedQueueAck,
        };
        Ok(
            match DelegatedExecutionRepository::protected_queue_ack_controls(
                conn,
                execution.id,
                expected_item_ids,
                expected_ack_version,
                encryption_key,
            )
            .await?
            {
                ProtectedQueueAck::Unprotected => Self::validated_queue_ack_for_execution(
                    execution,
                    expected_item_ids,
                    expected_ack_version,
                ),
                ProtectedQueueAck::Controls(ack) => Ok(ack),
                ProtectedQueueAck::Invalid => Err((
                    "queue_ack_invalid",
                    "Protected queue acknowledgement is invalid".into(),
                )),
            },
        )
    }

    fn validated_queue_ack_for_execution(
        execution: &Execution,
        expected_item_ids: &[i64],
        expected_ack_version: i32,
    ) -> QueueAckValidation {
        if !Self::can_honor_queue_ack_for_status(execution.status) {
            return Err((
                "queue_dispatch_execution_failed",
                format!(
                    "queue dispatch execution {} completed with status {:?} before acknowledging leased items",
                    execution.id, execution.status
                ),
            ));
        }

        let queue_ack = match execution.result.as_ref() {
            Some(result) => match WorkQueueAck::from_execution_result(result) {
                Ok(Some(queue_ack)) => queue_ack,
                Ok(None) => {
                    return Err(match execution.status {
                        ExecutionStatus::Completed => (
                            "queue_ack_missing",
                            format!(
                                "queue dispatch execution {} completed without execution.result.queue_ack",
                                execution.id
                            ),
                        ),
                        _ => (
                            "queue_dispatch_execution_failed",
                            format!(
                                "queue dispatch execution {} completed with status {:?} before acknowledging leased items",
                                execution.id, execution.status
                            ),
                        ),
                    });
                }
                Err(message) => return Err(("queue_ack_malformed", message)),
            },
            None => {
                return Err(match execution.status {
                    ExecutionStatus::Completed => (
                        "queue_ack_missing",
                        format!(
                            "queue dispatch execution {} completed without an execution result",
                            execution.id
                        ),
                    ),
                    _ => (
                        "queue_dispatch_execution_failed",
                        format!(
                            "queue dispatch execution {} completed with status {:?} before acknowledging leased items",
                            execution.id, execution.status
                        ),
                    ),
                });
            }
        };

        queue_ack
            .validate_for_items(expected_item_ids, expected_ack_version)
            .map_err(|message| ("queue_ack_invalid", message))?;

        Ok(queue_ack)
    }

    fn can_honor_queue_ack_for_status(status: ExecutionStatus) -> bool {
        matches!(
            status,
            ExecutionStatus::Completed
                | ExecutionStatus::Failed
                | ExecutionStatus::Cancelled
                | ExecutionStatus::Canceling
                | ExecutionStatus::Timeout
                | ExecutionStatus::Abandoned
        )
    }

    fn validate_execution_queue_metadata(
        execution: &Execution,
        dispatch: &WorkQueueDispatch,
        leased_items: &[WorkQueueItem],
        expected_ack_version: i32,
    ) -> std::result::Result<(), String> {
        let Some(config) = execution.config.as_ref() else {
            return Ok(());
        };
        let Some(queue_metadata) = config.get("queue") else {
            return Ok(());
        };
        let queue_metadata = queue_metadata
            .as_object()
            .ok_or_else(|| "execution.config.queue must be an object when present".to_string())?;

        if let Some(queue_id) = queue_metadata.get("id") {
            let queue_id = queue_id
                .as_i64()
                .ok_or_else(|| "execution.config.queue.id must be an integer".to_string())?;
            if queue_id != dispatch.queue {
                return Err(format!(
                    "execution.config.queue.id {} does not match dispatch queue {}",
                    queue_id, dispatch.queue
                ));
            }
        }

        if let Some(queue_ref) = queue_metadata.get("ref") {
            let queue_ref = queue_ref
                .as_str()
                .ok_or_else(|| "execution.config.queue.ref must be a string".to_string())?;
            if queue_ref != dispatch.queue_ref {
                return Err(format!(
                    "execution.config.queue.ref '{}' does not match dispatch queue_ref '{}'",
                    queue_ref, dispatch.queue_ref
                ));
            }
        }

        if let Some(leased_item_count) = queue_metadata.get("leased_item_count") {
            let leased_item_count = leased_item_count.as_u64().ok_or_else(|| {
                "execution.config.queue.leased_item_count must be a positive integer".to_string()
            })?;
            if leased_item_count != leased_items.len() as u64 {
                return Err(format!(
                    "execution.config.queue.leased_item_count {} does not match {} leased item(s)",
                    leased_item_count,
                    leased_items.len()
                ));
            }
        }

        if let Some(ack_contract_version) = queue_metadata.get("ack_contract_version") {
            let ack_contract_version = ack_contract_version.as_i64().ok_or_else(|| {
                "execution.config.queue.ack_contract_version must be an integer".to_string()
            })?;
            if ack_contract_version != i64::from(expected_ack_version) {
                return Err(format!(
                    "execution.config.queue.ack_contract_version {} does not match expected version {}",
                    ack_contract_version, expected_ack_version
                ));
            }
        }

        if let Some(items) = queue_metadata.get("items") {
            let items = items
                .as_array()
                .ok_or_else(|| "execution.config.queue.items must be an array".to_string())?;
            let metadata_ids = items
                .iter()
                .map(|item| {
                    item.get("id").and_then(|id| id.as_i64()).ok_or_else(|| {
                        "execution.config.queue.items[*].id must be an integer".to_string()
                    })
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let leased_ids: Vec<_> = leased_items.iter().map(|item| item.id).collect();
            if metadata_ids != leased_ids {
                return Err(format!(
                    "execution.config.queue.items ids {:?} do not match leased item ids {:?}",
                    metadata_ids, leased_ids
                ));
            }
        }

        Ok(())
    }

    fn is_terminal_dispatch_status(status: WorkQueueDispatchStatus) -> bool {
        matches!(
            status,
            WorkQueueDispatchStatus::Completed
                | WorkQueueDispatchStatus::Failed
                | WorkQueueDispatchStatus::Released
                | WorkQueueDispatchStatus::Cancelled
        )
    }

    fn dispatch_status_for_execution(status: ExecutionStatus) -> WorkQueueDispatchStatus {
        match status {
            ExecutionStatus::Cancelled
            | ExecutionStatus::Canceling
            | ExecutionStatus::Abandoned => WorkQueueDispatchStatus::Cancelled,
            _ => WorkQueueDispatchStatus::Failed,
        }
    }

    fn ack_status_to_item_status(ack_item: &WorkQueueAckItem) -> WorkQueueItemStatus {
        match ack_item.status {
            attune_common::models::WorkQueueAckItemStatus::Completed => {
                WorkQueueItemStatus::Completed
            }
            attune_common::models::WorkQueueAckItemStatus::Retry => WorkQueueItemStatus::Retry,
            attune_common::models::WorkQueueAckItemStatus::Failed => WorkQueueItemStatus::Failed,
            attune_common::models::WorkQueueAckItemStatus::Skipped => WorkQueueItemStatus::Skipped,
        }
    }

    fn apply_retry_limit(
        status: WorkQueueItemStatus,
        attempt_count: i32,
        retry_limit: u32,
    ) -> WorkQueueItemStatus {
        if status == WorkQueueItemStatus::Retry && i64::from(attempt_count) > i64::from(retry_limit)
        {
            return WorkQueueItemStatus::Failed;
        }
        status
    }

    fn ack_summary_json(
        ack_item: &WorkQueueAckItem,
        effective_status: WorkQueueItemStatus,
    ) -> JsonValue {
        let mut summary = json!({
            "status": ack_item.status,
        });

        if effective_status != Self::ack_status_to_item_status(ack_item) {
            summary["effective_status"] = json!(effective_status);
        }

        if let Some(value) = &ack_item.summary {
            summary["summary"] = value.clone();
        }
        if let Some(value) = &ack_item.error {
            summary["error"] = value.clone();
        }

        summary
    }

    fn ack_item_error_json(
        ack_item: &WorkQueueAckItem,
        effective_status: WorkQueueItemStatus,
        retry_limit: u32,
    ) -> Option<JsonValue> {
        match effective_status {
            WorkQueueItemStatus::Retry => Some(ack_item.error.clone().unwrap_or_else(|| {
                json!({
                    "code": "queue_dispatch_retry",
                    "message": "queue dispatch requested retry without error details",
                })
            })),
            WorkQueueItemStatus::Failed
                if Self::ack_status_to_item_status(ack_item) == WorkQueueItemStatus::Retry =>
            {
                Some(json!({
                    "code": "queue_dispatch_retry_limit_exhausted",
                    "message": format!(
                        "queue item exhausted retry limit after {} attempt(s); configured retry_limit={}",
                        u64::from(retry_limit) + 1,
                        retry_limit
                    ),
                    "retry_error": ack_item.error.clone(),
                }))
            }
            WorkQueueItemStatus::Failed => Some(ack_item.error.clone().unwrap_or_else(|| {
                json!({
                    "code": "queue_dispatch_failed",
                    "message": "queue dispatch reported failure without error details",
                })
            })),
            _ => None,
        }
    }

    fn queue_ack_failure_result(
        existing_result: Option<JsonValue>,
        error_code: &str,
        error_message: &str,
    ) -> JsonValue {
        let mut result = match existing_result {
            Some(JsonValue::Object(object)) => JsonValue::Object(object),
            Some(other) => json!({ "data": other }),
            None => json!({}),
        };

        result["succeeded"] = json!(false);
        result["error"] = json!(error_message);
        result["queue_ack_error"] = json!({
            "code": error_code,
            "message": error_message,
        });
        result
    }

    async fn publish_execution_requested(
        pool: &PgPool,
        publisher: &Publisher,
        action_id: i64,
        execution_id: i64,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        use attune_common::repositories::requested_execution_publication::RequestedExecutionPublicationRepository as Requested;
        let mut publication = pool.begin().await?;
        let execution = ExecutionRepository::find_by_id(&mut *publication, execution_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Execution {} not found", execution_id))?;
        if execution.action != Some(action_id) {
            return Err(anyhow::anyhow!(
                "Policy queue release target action differs from its actual owner"
            ));
        }
        let key = encryption_key
            .ok_or_else(|| anyhow::anyhow!("Requested input encryption unavailable"))?;
        let prepared = Requested::prepare(&mut publication, &execution, key)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Requested policy queue target is not currently eligible")
            })?;
        prepared.lock_target(&mut publication).await?;

        let payload = ExecutionRequestedPayload {
            execution_id,
            action_id: Some(action_id),
            action_ref: execution.action_ref.clone(),
            parent_id: execution.parent,
            enforcement_id: execution.enforcement,
            config: execution.config.clone(),
            release_id: execution.pack_release,
            release_digest: execution.pack_release_digest.clone(),
        };

        let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
            .with_source("executor-completion-listener");

        if let Err(error) = prepared
            .publish_bounded(&mut publication, publisher.publish_envelope(&envelope))
            .await
        {
            publication.rollback().await?;
            return Err(error.into());
        }
        publication.commit().await?;

        debug!(
            "Republished deferred ExecutionRequested for execution {}",
            execution_id
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_manager::ExecutionQueueManager;
    use chrono::Utc;

    async fn wait_for_queue_state(
        manager: &ExecutionQueueManager,
        action_id: i64,
        active_count: u32,
        queue_length: usize,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if manager
                    .get_queue_stats(action_id)
                    .await
                    .is_some_and(|stats| {
                        stats.active_count == active_count && stats.queue_length == queue_length
                    })
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queue state did not converge before the deadline");
    }

    #[test]
    fn keyed_completion_retries_contended_and_unconfirmed_workflow_retries() {
        use attune_common::Error;

        let contention = Error::ExecutionContention("workflow 1".into());
        assert!(matches!(
            CompletionListener::retryable_completion_error(&contention.into(), true),
            Some(MqError::Pool(_))
        ));
        let publication = Error::MessageQueue(Box::new(MqError::Publish("fixture".into())));
        assert!(matches!(
            CompletionListener::retryable_completion_error(&publication.into(), true),
            Some(MqError::Publish(_))
        ));
        let timeout = Error::Timeout("fixture unknown confirmation".into());
        assert!(matches!(
            CompletionListener::retryable_completion_error(&timeout.into(), true),
            Some(MqError::Timeout(_))
        ));
        let forbidden = Error::PermissionDenied("fixture invalid grant".into());
        assert!(CompletionListener::retryable_completion_error(&forbidden.into(), true).is_none());
    }

    #[test]
    fn retry_limit_defaults_to_zero() {
        assert_eq!(
            CompletionListener::retry_limit_from_queue_config(&json!({})),
            0
        );
    }

    #[test]
    fn retry_limit_is_exhausted_after_configured_retries() {
        assert_eq!(
            CompletionListener::apply_retry_limit(WorkQueueItemStatus::Retry, 1, 0),
            WorkQueueItemStatus::Failed
        );
        assert_eq!(
            CompletionListener::apply_retry_limit(WorkQueueItemStatus::Retry, 1, 1),
            WorkQueueItemStatus::Retry
        );
        assert_eq!(
            CompletionListener::apply_retry_limit(WorkQueueItemStatus::Retry, 2, 1),
            WorkQueueItemStatus::Failed
        );
        assert_eq!(
            CompletionListener::apply_retry_limit(WorkQueueItemStatus::Retry, 1, u32::MAX),
            WorkQueueItemStatus::Retry
        );
    }

    fn queue_dispatch_execution(status: ExecutionStatus, result: Option<JsonValue>) -> Execution {
        Execution {
            id: 42,
            action: None,
            action_ref: "core.queue_dispatch".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            config: None,
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status,
            trace_tag: None,
            result,
            retry_count: 0,
            max_retries: None,
            retry_reason: None,
            original_execution: None,
            started_at: None,
            timeout_seconds: None,
            stdout_log_inline_max_bytes: 0,
            workflow_task: None,
            created: Utc::now(),
            updated: Utc::now(),
        }
    }

    #[tokio::test]
    async fn test_release_active_slot_releases_slot() {
        let queue_manager = Arc::new(ExecutionQueueManager::with_defaults());
        let action_id = 1;

        // Simulate acquiring a slot
        queue_manager
            .enqueue_and_wait(action_id, 100, 1, None)
            .await
            .unwrap();

        // Verify slot is active
        let stats = queue_manager.get_queue_stats(action_id).await.unwrap();
        assert_eq!(stats.active_count, 1);
        assert_eq!(stats.queue_length, 0);

        // Simulate completion notification
        let release = queue_manager.release_active_slot(100).await.unwrap();
        assert!(release.is_some());
        assert_eq!(release.unwrap().next_execution_id, None);

        // Verify slot is released
        let stats = queue_manager.get_queue_stats(action_id).await.unwrap();
        assert_eq!(stats.active_count, 0);
    }

    #[tokio::test]
    async fn test_release_active_slot_wakes_waiting() {
        let queue_manager = Arc::new(ExecutionQueueManager::with_defaults());
        let action_id = 1;

        // Fill capacity
        queue_manager
            .enqueue_and_wait(action_id, 100, 1, None)
            .await
            .unwrap();

        // Queue another execution
        let queue_manager_clone = queue_manager.clone();
        let handle = tokio::spawn(async move {
            queue_manager_clone
                .enqueue_and_wait(action_id, 101, 1, None)
                .await
                .unwrap();
        });

        wait_for_queue_state(&queue_manager, action_id, 1, 1).await;

        // Verify one is queued
        let stats = queue_manager.get_queue_stats(action_id).await.unwrap();
        assert_eq!(stats.active_count, 1);
        assert_eq!(stats.queue_length, 1);

        // Notify completion
        let release = queue_manager.release_active_slot(100).await.unwrap();
        assert_eq!(release.unwrap().next_execution_id, Some(101));

        // Wait for queued execution to proceed
        handle.await.unwrap();

        // Verify stats
        let stats = queue_manager.get_queue_stats(action_id).await.unwrap();
        assert_eq!(stats.active_count, 1); // Second execution now active
        assert_eq!(stats.queue_length, 0);
        assert_eq!(stats.total_completed, 1);
    }

    #[tokio::test]
    async fn test_multiple_completions_fifo_order() {
        let queue_manager = Arc::new(ExecutionQueueManager::with_defaults());
        let action_id = 1;

        // Fill capacity
        queue_manager
            .enqueue_and_wait(action_id, 100, 1, None)
            .await
            .unwrap();

        // Queue multiple executions
        let execution_order = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let mut handles = vec![];
        let (admitted_tx, mut admitted_rx) = tokio::sync::mpsc::unbounded_channel();

        for exec_id in 101..=103 {
            let task_queue_manager = queue_manager.clone();
            let order = execution_order.clone();
            let admitted_tx = admitted_tx.clone();

            let handle = tokio::spawn(async move {
                task_queue_manager
                    .enqueue_and_wait(action_id, exec_id, 1, None)
                    .await
                    .unwrap();
                order.lock().await.push(exec_id);
                admitted_tx.send(exec_id).unwrap();
            });

            handles.push(handle);
            wait_for_queue_state(&queue_manager, action_id, 1, (exec_id - 100) as usize).await;
        }
        drop(admitted_tx);

        // Release them one by one
        let release = queue_manager.release_active_slot(100).await.unwrap();
        assert!(release.is_some());
        while let Some(execution_id) = admitted_rx.recv().await {
            let release = queue_manager
                .release_active_slot(execution_id)
                .await
                .unwrap();
            assert!(release.is_some());
        }

        // Wait for all to complete
        for handle in handles {
            handle.await.unwrap();
        }

        // Verify FIFO order
        let order = execution_order.lock().await;
        assert_eq!(*order, vec![101, 102, 103]);
    }

    #[tokio::test]
    async fn test_completion_with_no_queue() {
        let queue_manager = Arc::new(ExecutionQueueManager::with_defaults());
        let execution_id = 999; // Non-existent execution

        // Should succeed but not notify anyone
        let result = queue_manager.release_active_slot(execution_id).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn queue_completion_retains_lease_lock_and_denies_reassigned_generation() -> Result<()> {
        use attune_common::{
            config::Config,
            models::{ActionReferenceVisibility, WorkQueueBatchMode, WorkQueueUpdateStrategy},
            repositories::{
                work_queue::{CreateWorkQueueInput, CreateWorkQueueItemInput},
                Create,
            },
            test_database::TestDatabase,
        };
        let config = Config::load_from_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config.test.yaml"
        ))?;
        let db = TestDatabase::create(&config.database).await?;
        let queue = WorkQueueRepository::create(
            db.pool(),
            CreateWorkQueueInput {
                r#ref: "fixture.completion".into(),
                pack: None,
                pack_ref: None,
                is_adhoc: true,
                label: "Completion fence".into(),
                description: None,
                enabled: true,
                accepting_new_items: true,
                dispatch_action: None,
                dispatch_action_ref: "fixture.run".into(),
                default_priority: 0,
                allow_pending_update: false,
                update_strategy: WorkQueueUpdateStrategy::MergePatch,
                batch_mode: WorkQueueBatchMode::Single,
                item_schema: json!({}),
                action_params: json!({}),
                trace_tag_template: None,
                permission_set_refs: Some(vec![]),
                config: json!({}),
                reference_visibility: ActionReferenceVisibility::Public,
                reference_allowed_pack_refs: vec![],
            },
        )
        .await?;
        let token = uuid::Uuid::new_v4();
        let item = WorkQueueItemRepository::create(
            db.pool(),
            CreateWorkQueueItemInput {
                queue: queue.id,
                queue_ref: queue.r#ref,
                item_key: None,
                priority: 0,
                status: WorkQueueItemStatus::Leased,
                payload: json!({}),
                metadata: json!({}),
                trace_tag: None,
                enqueue_source: "fixture".into(),
                requested_by_identity: None,
                requested_by_execution: None,
                requested_by_enforcement: None,
                leased_execution: Some(42),
                lease_token: Some(token),
                lease_expires_at: Some(Utc::now() + chrono::Duration::minutes(5)),
                attempt_count: 1,
                last_error: None,
                ack_summary: None,
            },
        )
        .await?;
        let mut held = db.begin().await?;
        CompletionListener::lock_queue_completion_items(&mut held, 42, std::slice::from_ref(&item))
            .await?;
        let mut writer_connection = db.pool().acquire().await?;
        let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer_connection)
            .await?;
        let next_token = uuid::Uuid::new_v4();
        let item_id = item.id;
        let writer = tokio::spawn(async move {
            WorkQueueItemRepository::update_if_statuses(
                &mut *writer_connection,
                item_id,
                &[WorkQueueItemStatus::Leased],
                UpdateWorkQueueItemInput {
                    leased_execution: Some(Patch::Set(42)),
                    lease_token: Some(Patch::Set(next_token)),
                    attempt_count: Some(2),
                    ..Default::default()
                },
            )
            .await
        });
        let blocked = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let blocked: bool =
                    sqlx::query_scalar("SELECT cardinality(pg_blocking_pids($1)) > 0")
                        .bind(writer_pid)
                        .fetch_one(db.pool())
                        .await?;
                if blocked {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        held.commit().await?;
        let renewed = writer
            .await??
            .ok_or_else(|| anyhow::anyhow!("renewed lease missing"))?;
        blocked??;
        let mut stale = db.begin().await?;
        assert!(
            CompletionListener::lock_queue_completion_items(
                &mut stale,
                42,
                std::slice::from_ref(&item)
            )
            .await
            .is_err(),
            "same execution ID cannot reuse a prior lease generation"
        );
        stale.rollback().await?;
        let mut current = db.begin().await?;
        CompletionListener::lock_queue_completion_items(
            &mut current,
            42,
            std::slice::from_ref(&renewed),
        )
        .await?;
        assert!(
            CompletionListener::lock_queue_completion_items(
                &mut current,
                43,
                std::slice::from_ref(&renewed)
            )
            .await
            .is_err(),
            "another execution cannot acknowledge this lease"
        );
        current.rollback().await?;
        db.cleanup().await?;
        Ok(())
    }

    #[test]
    fn test_valid_queue_ack_is_accepted_for_failed_execution() {
        let execution = queue_dispatch_execution(
            ExecutionStatus::Failed,
            Some(json!({
                "queue_ack": {
                    "version": 1,
                    "items": [
                        { "id": 10, "status": "completed" },
                        { "id": 11, "status": "failed", "error": { "message": "bad item" } }
                    ]
                }
            })),
        );

        let queue_ack =
            CompletionListener::validated_queue_ack_for_execution(&execution, &[10, 11], 1)
                .expect("failed execution should still honor a valid queue_ack");

        assert_eq!(queue_ack.items.len(), 2);
        assert_eq!(
            queue_ack.item_for(10).unwrap().status,
            attune_common::models::WorkQueueAckItemStatus::Completed
        );
        assert_eq!(
            queue_ack.item_for(11).unwrap().status,
            attune_common::models::WorkQueueAckItemStatus::Failed
        );
    }

    #[test]
    fn test_missing_queue_ack_for_failed_execution_stays_conservative() {
        let execution = queue_dispatch_execution(
            ExecutionStatus::Cancelled,
            Some(json!({
                "error": "worker cancelled execution"
            })),
        );

        let error = CompletionListener::validated_queue_ack_for_execution(&execution, &[10], 1)
            .unwrap_err();

        assert_eq!(error.0, "queue_dispatch_execution_failed");
        assert!(error.1.contains("before acknowledging leased items"));
    }

    #[test]
    fn test_non_terminal_execution_status_cannot_apply_queue_ack() {
        let execution = queue_dispatch_execution(
            ExecutionStatus::Running,
            Some(json!({
                "queue_ack": {
                    "version": 1,
                    "items": [
                        { "id": 10, "status": "completed" }
                    ]
                }
            })),
        );

        let error = CompletionListener::validated_queue_ack_for_execution(&execution, &[10], 1)
            .unwrap_err();

        assert_eq!(error.0, "queue_dispatch_execution_failed");
        assert!(error.1.contains("status Running"));
    }

    #[test]
    fn test_queue_ack_version_mismatch_is_rejected() {
        let execution = queue_dispatch_execution(
            ExecutionStatus::Completed,
            Some(json!({
                "queue_ack": {
                    "version": 2,
                    "items": [
                        { "id": 10, "status": "completed" }
                    ]
                }
            })),
        );

        let error = CompletionListener::validated_queue_ack_for_execution(&execution, &[10], 1)
            .unwrap_err();

        assert_eq!(error.0, "queue_ack_invalid");
        assert!(error.1.contains("queue_ack.version must be 1"));
    }

    #[test]
    fn test_queue_ack_metadata_validation_detects_item_id_mismatch() {
        let execution = Execution {
            id: 52,
            action: None,
            action_ref: "core.queue_dispatch".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            config: Some(json!({
                "queue": {
                    "id": 7,
                    "ref": "core.inbox",
                    "leased_item_count": 1,
                    "ack_contract_version": 1,
                    "items": [
                        { "id": 999 }
                    ]
                }
            })),
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Completed,
            trace_tag: None,
            result: None,
            retry_count: 0,
            max_retries: None,
            retry_reason: None,
            original_execution: None,
            started_at: None,
            timeout_seconds: None,
            stdout_log_inline_max_bytes: 0,
            workflow_task: None,
            created: Utc::now(),
            updated: Utc::now(),
        };
        let dispatch = WorkQueueDispatch {
            id: 8,
            queue: 7,
            queue_ref: "core.inbox".to_string(),
            execution: execution.id,
            status: WorkQueueDispatchStatus::Leased,
            leased_item_count: 1,
            created: Utc::now(),
            updated: Utc::now(),
        };
        let leased_items = vec![WorkQueueItem {
            id: 10,
            queue: 7,
            queue_ref: "core.inbox".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            item_key: Some("order-1".to_string()),
            priority: 1,
            status: WorkQueueItemStatus::Leased,
            payload: json!({"order": 1}),
            schema_binding: None,
            metadata: json!({}),
            enqueue_source: "test".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            trace_tag: None,
            leased_execution: Some(execution.id),
            lease_token: Some(uuid::Uuid::new_v4()),
            lease_expires_at: Some(Utc::now()),
            attempt_count: 1,
            last_error: None,
            ack_summary: None,
            created: Utc::now(),
            updated: Utc::now(),
        }];

        let error = CompletionListener::validate_execution_queue_metadata(
            &execution,
            &dispatch,
            &leased_items,
            1,
        )
        .unwrap_err();

        assert!(error.contains("do not match leased item ids"));
    }

    #[test]
    fn test_queue_ack_failure_result_preserves_existing_payload() {
        let result = CompletionListener::queue_ack_failure_result(
            Some(json!({
                "data": {
                    "foo": "bar"
                }
            })),
            "queue_ack_missing",
            "missing queue ack",
        );

        assert_eq!(result["succeeded"], false);
        assert_eq!(result["error"], "missing queue ack");
        assert_eq!(result["data"]["foo"], "bar");
        assert_eq!(result["queue_ack_error"]["code"], "queue_ack_missing");
    }
}
