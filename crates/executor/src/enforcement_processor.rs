//! Enforcement Processor - Handles enforcement creation and processing
//!
//! This module is responsible for:
//! - Listening for EnforcementCreated messages
//! - Evaluating rule conditions and context
//! - Determining whether to create executions
//! - Creating execution records
//! - Publishing ExecutionRequested messages

use anyhow::{bail, Result};
use attune_common::{
    execution_authority::consumer_contract::ConsumerRole,
    models::{Enforcement, EnforcementStatus, Event, Rule},
    mq::{
        Consumer, EnforcementCreatedPayload, ExecutionRequestedPayload, MessageEnvelope, Publisher,
    },
    repositories::{
        event::{EnforcementRepository, UpdateEnforcementInput},
        execution::{CreateExecutionInput, ExecutionRepository},
        execution_secret_value::ExecutionSecretValueRepository,
        recorded_consumer_observations::RecordedConsumerIdentity,
        rule::RuleRepository,
        FindById,
    },
    secret_values::{ENTITY_ENFORCEMENT_CONFIG, ENTITY_EXECUTION_CONFIG},
    template_resolver::{resolve_templates, TemplateContext},
    trace_tag::normalize_trace_tag,
};

use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// Enforcement processor that handles enforcement messages
pub struct EnforcementProcessor {
    pool: PgPool,
    publisher: Arc<Publisher>,
    consumer: Arc<Consumer>,
    encryption_key: Option<String>,
    recorded_identity: Option<Arc<RecordedConsumerIdentity>>,
}

fn log_enforcement_message_metadata(envelope: &MessageEnvelope<EnforcementCreatedPayload>) {
    debug!(
        "Processing MQ message (type: {:?}, message_id: {}, correlation_id: {}, enforcement_id: {}, rule_id: {:?}, event_id: {:?})",
        envelope.message_type,
        envelope.message_id,
        envelope.correlation_id,
        envelope.payload.enforcement_id,
        envelope.payload.rule_id,
        envelope.payload.event_id,
    );
}

impl EnforcementProcessor {
    /// Create a new enforcement processor
    pub fn new(
        pool: PgPool,
        publisher: Arc<Publisher>,
        consumer: Arc<Consumer>,
        encryption_key: Option<String>,
        recorded_identity: Option<Arc<RecordedConsumerIdentity>>,
    ) -> Self {
        Self {
            pool,
            publisher,
            consumer,
            encryption_key,
            recorded_identity,
        }
    }

    /// Start processing enforcement messages
    pub async fn start(&self) -> Result<()> {
        info!("Starting enforcement processor");

        let pool = self.pool.clone();
        let publisher = self.publisher.clone();
        let encryption_key = self.encryption_key.clone();
        let recorded_identity = self.recorded_identity.clone();

        // Use the handler pattern to consume messages
        self.consumer
            .consume_with_handler(
                move |envelope: MessageEnvelope<EnforcementCreatedPayload>| {
                    let pool = pool.clone();
                    let publisher = publisher.clone();
                    let encryption_key = encryption_key.clone();
                    let recorded_identity = recorded_identity.clone();

                    async move {
                        if let Err(e) = Self::process_enforcement_created(
                            &pool,
                            &publisher,
                            &envelope,
                            encryption_key.as_deref(),
                            recorded_identity.as_deref(),
                        )
                        .await
                        {
                            error!("Error processing enforcement: {}", e);
                            // Return error to trigger nack with requeue
                            return Err(format!("Failed to process enforcement: {}", e).into());
                        }
                        Ok(())
                    }
                },
            )
            .await?;

        Ok(())
    }

    async fn resolve_trace_tag_for_enforcement(
        pool: &PgPool,
        rule: &Rule,
        enforcement: &Enforcement,
    ) -> Result<Option<String>> {
        let event = EnforcementRepository::source_event(pool, enforcement).await?;

        Self::resolve_trace_tag_for_enforcement_with_event(rule, enforcement, event.as_ref())
    }

    fn resolve_trace_tag_for_enforcement_with_event(
        rule: &Rule,
        enforcement: &Enforcement,
        event: Option<&Event>,
    ) -> Result<Option<String>> {
        if let Some(event_trace_tag) =
            event.and_then(|source_event| source_event.trace_tag.as_deref())
        {
            return Ok(Some(normalize_trace_tag(event_trace_tag)?));
        }

        if let Some(template) = &rule.trace_tag_template {
            let event_payload = event
                .and_then(|e| e.payload.clone())
                .unwrap_or(serde_json::Value::Null);
            let mut context =
                TemplateContext::new(event_payload, serde_json::json!({}), serde_json::json!({}))
                    .with_event_trigger(&enforcement.trigger_ref);
            if let Some(event_id) = enforcement.event {
                context = context.with_event_id(event_id);
            }
            if let Some(created) = event.map(|e| e.created.to_rfc3339()) {
                context = context.with_event_created(&created);
            }

            let rendered = resolve_templates(&serde_json::json!(template), &context)?;
            let rendered_string = match rendered {
                serde_json::Value::Null => String::new(),
                serde_json::Value::String(value) => value,
                other => other.to_string(),
            };
            // A configured template that renders to an empty/whitespace value
            // should not block enforcement; fall back to the default trace tag
            // (same as when no template is configured), rather than returning None.
            if !rendered_string.trim().is_empty() {
                return Ok(Some(normalize_trace_tag(&rendered_string)?));
            }
        }

        let source_event_id = enforcement.event.unwrap_or(enforcement.id);
        Ok(Some(normalize_trace_tag(&format!(
            "{}.{}",
            enforcement.trigger_ref, source_event_id
        ))?))
    }

    /// Process an enforcement created message
    async fn process_enforcement_created(
        pool: &PgPool,
        publisher: &Publisher,
        envelope: &MessageEnvelope<EnforcementCreatedPayload>,
        encryption_key: Option<&str>,
        recorded_identity: Option<&RecordedConsumerIdentity>,
    ) -> Result<()> {
        log_enforcement_message_metadata(envelope);

        let enforcement_id = envelope.payload.enforcement_id;
        info!("Processing enforcement: {}", enforcement_id);

        // Fetch enforcement from database
        let enforcement = EnforcementRepository::find_by_id(pool, enforcement_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Enforcement not found: {}", enforcement_id))?;

        if enforcement.status != EnforcementStatus::Created {
            debug!(
                "Enforcement {} already left Created state ({:?}), skipping duplicate processing",
                enforcement_id, enforcement.status
            );
            return Ok(());
        }

        // Fetch associated rule
        let rule = RuleRepository::find_by_id(
            pool,
            enforcement.rule.ok_or_else(|| {
                anyhow::anyhow!("Enforcement {} has no associated rule", enforcement_id)
            })?,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("Rule not found for enforcement: {}", enforcement_id))?;

        // Fetch associated event if present
        let event = EnforcementRepository::source_event(pool, &enforcement).await?;

        // Evaluate whether to create execution
        if Self::should_create_execution(&enforcement, &rule, event.as_ref())? {
            let execution_created = Self::create_execution(
                pool,
                publisher,
                &enforcement,
                &rule,
                encryption_key,
                recorded_identity,
            )
            .await?;

            let updated = EnforcementRepository::update_loaded_if_status(
                pool,
                &enforcement,
                EnforcementStatus::Created,
                UpdateEnforcementInput {
                    status: Some(EnforcementStatus::Processed),
                    payload: None,
                    resolved_at: Some(chrono::Utc::now()),
                },
            )
            .await?;

            if updated.is_some() {
                debug!(
                    "Updated enforcement {} status to Processed after {} execution path",
                    enforcement_id,
                    if execution_created {
                        "new"
                    } else {
                        "idempotent"
                    }
                );
            }
        } else {
            info!(
                "Skipping execution creation for enforcement: {}",
                enforcement_id
            );

            let updated = EnforcementRepository::update_loaded_if_status(
                pool,
                &enforcement,
                EnforcementStatus::Created,
                UpdateEnforcementInput {
                    status: Some(EnforcementStatus::Disabled),
                    payload: None,
                    resolved_at: Some(chrono::Utc::now()),
                },
            )
            .await?;

            if updated.is_some() {
                debug!(
                    "Updated enforcement {} status to Disabled (skipped)",
                    enforcement_id
                );
            }
        }

        Ok(())
    }

    /// Determine if an execution should be created for this enforcement
    fn should_create_execution(
        enforcement: &Enforcement,
        rule: &Rule,
        _event: Option<&Event>,
    ) -> Result<bool> {
        // Check if rule is enabled
        if !rule.enabled {
            warn!("Rule {} is disabled, skipping execution", rule.id);
            return Ok(false);
        }

        // Check if the rule's action still exists (may have been deleted with its pack)
        if rule.action.is_none() {
            warn!(
                "Rule {} references a deleted action (action_ref: {}), skipping execution",
                rule.id, rule.action_ref
            );
            return Ok(false);
        }

        // Check if the rule's trigger still exists
        if rule.trigger.is_none() {
            warn!(
                "Rule {} references a deleted trigger (trigger_ref: {}), skipping execution",
                rule.id, rule.trigger_ref
            );
            return Ok(false);
        }

        // TODO: Evaluate rule conditions against event payload
        // For now, we'll create executions for all valid enforcements

        debug!(
            "Enforcement {} passed validation, will create execution",
            enforcement.id
        );

        Ok(true)
    }

    /// Create an execution record for the enforcement
    async fn create_execution(
        pool: &PgPool,
        publisher: &Publisher,
        enforcement: &Enforcement,
        rule: &Rule,
        encryption_key: Option<&str>,
        recorded_identity: Option<&RecordedConsumerIdentity>,
    ) -> Result<bool> {
        let mut tx = pool.begin().await?;
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        if ExecutionRepository::find_top_level_by_enforcement(&mut *tx, enforcement.id)
            .await?
            .is_some()
        {
            tx.commit().await?;
            return Ok(false);
        }
        let rule = RuleRepository::find_by_id_for_share(&mut tx, rule.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Enforcement rule is no longer active"))?;
        let input_snapshot =
            attune_common::repositories::rule_authority::RuleAuthorityRepository::runtime(
                &mut tx,
                "enforcement",
                enforcement.id,
            )
            .await?;
        let retained = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::enforcement_is_recorded(&mut tx, enforcement.id).await?;
        let recorded_identity = if !rule.is_adhoc || retained {
            let identity = recorded_identity.ok_or_else(|| {
                anyhow::anyhow!("Recorded enforcement requires coordinated runtime readiness")
            })?;
            identity
                .require_current(&mut tx, ConsumerRole::Executor)
                .await?;
            Some(identity)
        } else {
            None
        };
        let delegated = if rule.is_adhoc && !retained {
            Some(attune_common::repositories::delegated_execution::DelegatedExecutionRepository::enforcement_selection(&mut tx, enforcement).await?)
        } else {
            None
        };
        let executor_identity = match &input_snapshot {
            Some(snapshot) => {
                snapshot.input_authority(&mut tx).await?;
                snapshot.identity_id
            }
            None => {
                if !rule.is_adhoc {
                    bail!("Deployed enforcement input authority is unavailable");
                }
                delegated
                    .as_ref()
                    .map(|selection| selection.0)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Enforcement requires its match-time delegated authority selection"
                        )
                    })?
            }
        };
        let snapshot: attune_common::models::ExecutionExecutableSnapshot =
            match enforcement.executable_snapshot.clone() {
                Some(snapshot) => serde_json::from_value(snapshot)?,
                None => bail!("Enforcement is missing its immutable executable snapshot"),
            };
        let action_id = snapshot.executable.action.id;

        info!(
            "Creating execution for enforcement: {}, rule: {}, action: {}",
            enforcement.id, rule.id, action_id
        );

        let action_ref = &snapshot.executable.action.r#ref;
        let action = Some(snapshot.executable.action.clone());
        let mut permission_set_refs = input_snapshot
            .as_ref()
            .map(|snapshot| snapshot.execution_permission_set_refs.clone())
            .or_else(|| delegated.as_ref().map(|selection| selection.1.clone()))
            .ok_or_else(|| anyhow::anyhow!("Enforcement permission selection unavailable"))?;
        let admission = if !rule.is_adhoc || retained {
            Some(attune_common::repositories::execution_admission::ExecutionAdmissionRepository::inherit(
                &mut tx, attune_common::repositories::runtime_authority::RuntimeOwner::Enforcement(enforcement.id), &snapshot,
            ).await?)
        } else {
            attune_common::delegation::require_execution_refs_for_share(
                &mut tx,
                Some(executor_identity),
                &permission_set_refs,
            )
            .await?;
            None
        };
        if let Some(admission) = &admission {
            permission_set_refs = admission.authority().selected_refs.clone();
        }
        let artifact_retention_policy = action
            .as_ref()
            .and_then(|action| action.artifact_retention_policy);
        let artifact_retention_limit = action
            .as_ref()
            .and_then(|action| action.artifact_retention_limit);
        let timeout_seconds = Some(
            action
                .as_ref()
                .and_then(|action| action.timeout_seconds)
                .unwrap_or(attune_common::config::app_default_execution_timeout_seconds() as i32),
        );
        let trace_tag = Self::resolve_trace_tag_for_enforcement(pool, &rule, enforcement).await?;

        // Create the execution row first; scheduler-side policy enforcement
        // now handles both rule-triggered and manual executions uniformly.
        //
        let execution_input = CreateExecutionInput {
            action: Some(action_id),
            action_ref: action_ref.clone(),
            config: enforcement.config.clone(),
            env_vars: None, // No custom env vars for rule-triggered executions
            parent: None,   // TODO: Handle workflow parent-child relationships
            enforcement: Some(enforcement.id),
            executor: Some(executor_identity),
            permission_set_refs,
            artifact_retention_policy,
            artifact_retention_limit,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: attune_common::models::enums::ExecutionStatus::Requested,
            trace_tag,
            timeout_seconds,
            result: None,
            workflow_task: None, // Non-workflow execution
        };

        let execution_result = ExecutionRepository::create_top_level_for_enforcement_if_absent(
            &mut tx,
            execution_input,
            enforcement.id,
            &snapshot,
        )
        .await?;
        let execution = execution_result.execution;
        let mut input_receipts = Vec::new();
        if execution_result.created {
            if let Some(input_authority) = &input_snapshot {
                attune_common::repositories::rule_authority::RuleAuthorityRepository::attach_runtime(&mut tx, "execution", execution.id, input_authority).await?;
            } else if rule.is_adhoc && admission.is_some() {
                // An ad-hoc rule has no deployment-owned input snapshot. Capture
                // its active owner's read/decrypt ceiling in this creation
                // transaction before sealing, just as for a manual invocation.
                // Runtime API grants still come only from the inherited admission.
                attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::capture_human(
                    &mut tx, "execution", execution.id, executor_identity,
                ).await?;
            }
            if let Some(admission) = &admission {
                admission
                    .attach(
                        &mut tx,
                        attune_common::repositories::runtime_authority::RuntimeOwner::Execution(
                            execution.id,
                        ),
                    )
                    .await?;
            }
            let inherited = attune_common::repositories::schema_contract::SchemaContractRepository::inherit_enforcement(
                &mut tx, enforcement.id, execution.id,
            ).await?;
            if !inherited {
                bail!("Enforcement is missing its immutable schema binding");
            }
            if admission.is_none() {
                attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(&mut tx,execution.id,None).await?;
                attune_common::repositories::workflow_recovery::WorkflowRecoveryRepository::record_delegated_rule_source(
                    &mut tx, &execution, enforcement, &rule,
                ).await?;
            }
            ExecutionSecretValueRepository::copy_entity(
                &mut *tx,
                ENTITY_ENFORCEMENT_CONFIG,
                enforcement.id,
                ENTITY_EXECUTION_CONFIG,
                execution.id,
            )
            .await?;
            if admission.is_some() {
                input_receipts = attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::seal_execution_inputs(
                    &mut tx, execution.id,
                    encryption_key.ok_or_else(|| anyhow::anyhow!("Accepted input receipt encryption is unavailable"))?,
                ).await?;
            }
        }
        if let Some(admission) = &admission {
            admission.ensure_fresh_on(&mut tx).await?;
        }
        for receipt in &input_receipts {
            receipt.ensure_fresh_on(&mut tx).await?;
        }
        if let Some(identity) = recorded_identity {
            identity
                .require_current(&mut tx, ConsumerRole::Executor)
                .await?;
        }
        tx.commit().await?;
        for receipt in &input_receipts {
            receipt.ensure_fresh()?;
        }
        if let Some(admission) = &admission {
            admission.effect_fence().ensure_fresh()?;
        }

        if execution_result.created {
            info!(
                "Created execution: {} for enforcement: {}",
                execution.id, enforcement.id
            );
        } else {
            info!(
                "Reusing execution: {} for enforcement: {}",
                execution.id, enforcement.id
            );
        }

        if execution_result.created
            || execution.status == attune_common::models::enums::ExecutionStatus::Requested
        {
            let payload = ExecutionRequestedPayload {
                execution_id: execution.id,
                action_id: Some(action_id),
                action_ref: action_ref.clone(),
                parent_id: None,
                enforcement_id: Some(enforcement.id),
                config: execution.config.clone(),
                release_id: execution.pack_release,
                release_digest: execution.pack_release_digest.clone(),
            };

            let envelope =
                MessageEnvelope::new(attune_common::mq::MessageType::ExecutionRequested, payload)
                    .with_source("executor");

            // Publish to execution requests queue with routing key
            let routing_key = "execution.requested";
            let exchange = "attune.executions";

            publisher
                .publish_envelope_with_routing(&envelope, exchange, routing_key)
                .await?;

            info!(
                "Published execution.requested message for execution: {} (enforcement: {}, action: {})",
                execution.id, enforcement.id, action_id
            );
        }

        // NOTE: Queue slot will be released when worker publishes execution.completed
        // and CompletionListener calls queue_manager.notify_completion(action_id)

        for receipt in &input_receipts {
            receipt.ensure_fresh()?;
        }
        if let Some(admission) = &admission {
            admission.effect_fence().ensure_fresh()?;
        }
        Ok(execution_result.created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct TestLogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_debug_log(log: impl FnOnce()) -> String {
        let writer = TestLogWriter::default();
        let buffer = writer.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(writer)
            .finish();

        tracing::subscriber::with_default(subscriber, log);

        let bytes = buffer.lock().expect("log buffer lock").clone();
        String::from_utf8(bytes).expect("debug log should be UTF-8")
    }

    #[test]
    fn enforcement_message_log_excludes_payload() {
        let envelope = MessageEnvelope::new(
            attune_common::mq::MessageType::EnforcementCreated,
            EnforcementCreatedPayload {
                enforcement_id: 41,
                rule_id: Some(42),
                rule_ref: "test.rule".to_string(),
                event_id: Some(43),
                trigger_ref: "test.trigger".to_string(),
                payload: serde_json::json!({ "token": "credential-value" }),
                release_id: None,
                release_digest: None,
            },
        );

        let log = capture_debug_log(|| log_enforcement_message_metadata(&envelope));

        assert!(log.contains("enforcement_id: 41"));
        assert!(log.contains("rule_id: Some(42)"));
        assert!(log.contains("event_id: Some(43)"));
        assert!(!log.contains("token"));
        assert!(!log.contains("credential-value"));
        assert!(!log.contains("test.rule"));
        assert!(!log.contains("test.trigger"));
    }

    #[test]
    fn test_should_create_execution_disabled_rule() {
        use serde_json::json;

        let enforcement = Enforcement {
            id: 1,
            rule: Some(1),
            rule_ref: "test.rule".to_string(),
            trigger_ref: "test.trigger".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            event: Some(1),
            config: None,
            status: attune_common::models::enums::EnforcementStatus::Processed,
            payload: json!({}),
            condition: attune_common::models::enums::EnforcementCondition::Any,
            conditions: json!({}),
            created: chrono::Utc::now(),
            resolved_at: Some(chrono::Utc::now()),
        };

        let mut rule = Rule {
            id: 1,
            r#ref: "test.rule".to_string(),
            pack: 1,
            pack_ref: "test".to_string(),
            label: "Test Rule".to_string(),
            description: Some("Test rule description".to_string()),
            trigger_ref: "test.trigger".to_string(),
            trigger: Some(1),
            action_ref: "test.action".to_string(),
            action: Some(1),
            enabled: false, // Disabled
            enabled_override: None,
            conditions: json!({}),
            action_params: json!({}),
            trigger_params: json!({}),
            sensor_worker_selector: json!({}),
            sensor_worker_tolerations: json!([]),
            sensor_worker_affinity: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            is_adhoc: false,
            owner_identity: None,
            retired_at: None,
            created: chrono::Utc::now(),
            updated: chrono::Utc::now(),
        };

        let result = EnforcementProcessor::should_create_execution(&enforcement, &rule, None);
        assert!(result.is_ok());
        assert!(!result.unwrap()); // Should not create execution

        // Test with enabled rule
        rule.enabled = true;
        let result = EnforcementProcessor::should_create_execution(&enforcement, &rule, None);
        assert!(result.is_ok());
        assert!(result.unwrap()); // Should create execution
    }

    fn sample_enforcement(event: Option<i64>) -> Enforcement {
        use serde_json::json;

        Enforcement {
            id: 5,
            rule: Some(1),
            rule_ref: "test.rule".to_string(),
            trigger_ref: "test.trigger".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            event,
            config: None,
            status: attune_common::models::enums::EnforcementStatus::Created,
            payload: json!({}),
            condition: attune_common::models::enums::EnforcementCondition::Any,
            conditions: json!({}),
            created: chrono::Utc::now(),
            resolved_at: None,
        }
    }

    fn sample_rule(trace_tag_template: Option<String>) -> Rule {
        use serde_json::json;

        Rule {
            id: 1,
            r#ref: "test.rule".to_string(),
            pack: 1,
            pack_ref: "test".to_string(),
            label: "Test Rule".to_string(),
            description: None,
            trigger_ref: "test.trigger".to_string(),
            trigger: Some(1),
            action_ref: "test.action".to_string(),
            action: Some(1),
            enabled: true,
            enabled_override: None,
            conditions: json!({}),
            action_params: json!({}),
            trigger_params: json!({}),
            sensor_worker_selector: json!({}),
            sensor_worker_tolerations: json!([]),
            sensor_worker_affinity: json!({}),
            trace_tag_template,
            permission_set_refs: None,
            is_adhoc: false,
            owner_identity: None,
            retired_at: None,
            created: chrono::Utc::now(),
            updated: chrono::Utc::now(),
        }
    }

    #[test]
    fn resolve_trace_tag_for_enforcement_falls_back_to_default_when_template_renders_empty() {
        let rule = sample_rule(Some("{{ event.payload.missing }}".to_string()));
        let enforcement = sample_enforcement(Some(42));

        let trace_tag = EnforcementProcessor::resolve_trace_tag_for_enforcement_with_event(
            &rule,
            &enforcement,
            None,
        )
        .expect("trace tag should resolve");

        // Empty render falls back to the default <trigger_ref>.<event_id> tag,
        // not None.
        assert_eq!(trace_tag, Some("test.trigger.42".to_string()));
    }

    #[test]
    fn resolve_trace_tag_for_enforcement_falls_back_to_default_when_template_is_whitespace() {
        let rule = sample_rule(Some("   ".to_string()));
        let enforcement = sample_enforcement(Some(7));

        let trace_tag = EnforcementProcessor::resolve_trace_tag_for_enforcement_with_event(
            &rule,
            &enforcement,
            None,
        )
        .expect("trace tag should resolve");

        assert_eq!(trace_tag, Some("test.trigger.7".to_string()));
    }

    #[test]
    fn resolve_trace_tag_for_enforcement_treats_null_render_as_empty() {
        use attune_common::models::Event;

        // A pure expression resolving to a JSON null should be treated as empty
        // (mapped to "") and fall back to the default tag, not the literal
        // string "null".
        let rule = sample_rule(Some("{{ event.payload.maybe }}".to_string()));
        let enforcement = sample_enforcement(Some(99));
        let event = Event {
            id: 99,
            trigger: Some(1),
            trigger_ref: "test.trigger".to_string(),
            config: None,
            payload: Some(serde_json::json!({ "maybe": null })),
            source: None,
            source_ref: None,
            trace_tag: None,
            created: chrono::Utc::now(),
            rule: None,
            rule_ref: None,
        };

        let trace_tag = EnforcementProcessor::resolve_trace_tag_for_enforcement_with_event(
            &rule,
            &enforcement,
            Some(&event),
        )
        .expect("trace tag should resolve");

        assert_eq!(trace_tag, Some("test.trigger.99".to_string()));
    }

    #[test]
    fn resolve_trace_tag_for_enforcement_uses_rendered_template_when_non_empty_without_event_trace()
    {
        use attune_common::models::Event;

        let rule = sample_rule(Some("trace.{{ event.payload.name }}".to_string()));
        let enforcement = sample_enforcement(Some(11));
        let event = Event {
            id: 11,
            trigger: Some(1),
            trigger_ref: "test.trigger".to_string(),
            config: None,
            payload: Some(serde_json::json!({ "name": "alice" })),
            source: None,
            source_ref: None,
            trace_tag: None,
            created: chrono::Utc::now(),
            rule: None,
            rule_ref: None,
        };

        let trace_tag = EnforcementProcessor::resolve_trace_tag_for_enforcement_with_event(
            &rule,
            &enforcement,
            Some(&event),
        )
        .expect("trace tag should resolve");

        assert_eq!(trace_tag, Some("trace.alice".to_string()));
    }

    #[test]
    fn resolve_trace_tag_for_enforcement_prefers_event_trace_tag_over_template() {
        use attune_common::models::Event;

        let rule = sample_rule(Some("trace.{{ event.payload.name }}".to_string()));
        let enforcement = sample_enforcement(Some(15));
        let event = Event {
            id: 15,
            trigger: Some(1),
            trigger_ref: "test.trigger".to_string(),
            config: None,
            payload: Some(serde_json::json!({ "name": "ignored" })),
            source: None,
            source_ref: None,
            trace_tag: Some("event.source.trace".to_string()),
            created: chrono::Utc::now(),
            rule: None,
            rule_ref: None,
        };

        let trace_tag = EnforcementProcessor::resolve_trace_tag_for_enforcement_with_event(
            &rule,
            &enforcement,
            Some(&event),
        )
        .expect("trace tag should resolve from source event");

        assert_eq!(trace_tag, Some("event.source.trace".to_string()));
    }
}
