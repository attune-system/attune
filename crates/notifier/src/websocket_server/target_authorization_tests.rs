//! Real repository targets exercised through subscription, dispatch and dequeue.
use super::*;
use attune_common::{
    models::{
        ActionReferenceVisibility, ExecutionStatus, InquiryStatus, WorkQueueBatchMode,
        WorkQueueItemStatus, WorkQueueUpdateStrategy,
    },
    repositories::{
        execution::CreateExecutionInput,
        identity::{
            CreateIdentityInput, CreatePermissionAssignmentInput, CreatePermissionSetInput,
            PermissionAssignmentRepository,
        },
        inquiry::CreateInquiryInput,
        work_queue::{CreateWorkQueueInput, CreateWorkQueueItemInput, WorkQueueItemRepository},
        Create, Delete,
    },
    test_database::TestDatabase,
};
use serde_json::json;

fn notification(kind: &str, id: i64) -> Notification {
    Notification {
        notification_type: format!("{kind}_created"),
        entity_type: kind.into(),
        entity_id: id,
        payload: json!({}),
        user_id: None,
        timestamp: chrono::Utc::now(),
    }
}
fn scoped(resource: Resource, reference: &str) -> Grant {
    Grant {
        resource,
        actions: vec![Action::Read],
        constraints: Some(GrantConstraints {
            refs: Some(vec![reference.into()]),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn notifier_targets_scope_unknown_and_revocation() -> Result<()> {
    let config = Config::load_from_file(&format!(
        "{}/../../config.test.yaml",
        env!("CARGO_MANIFEST_DIR")
    ))?;
    let db = TestDatabase::create(&config.database)
        .await?
        .with_cleanup_on_drop();
    let one_slot = db
        .pool()
        .options()
        .clone()
        .min_connections(0)
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(2))
        .connect_with(db.pool().connect_options().as_ref().clone())
        .await?;
    let pool = &one_slot;
    let owner = IdentityRepository::create(
        pool,
        CreateIdentityInput {
            login: "notifier_target_owner".into(),
            display_name: None,
            password_hash: None,
            attributes: json!({}),
        },
    )
    .await?;
    let neighbor = IdentityRepository::create(
        pool,
        CreateIdentityInput {
            login: "notifier_neighbor".into(),
            display_name: None,
            password_hash: None,
            attributes: json!({}),
        },
    )
    .await?;
    let queue = WorkQueueRepository::create(
        pool,
        CreateWorkQueueInput {
            r#ref: "targets.inbox".into(),
            pack: None,
            pack_ref: None,
            is_adhoc: true,
            label: "Inbox".into(),
            description: None,
            enabled: true,
            accepting_new_items: true,
            dispatch_action: None,
            dispatch_action_ref: "targets.run".into(),
            default_priority: 0,
            allow_pending_update: false,
            update_strategy: WorkQueueUpdateStrategy::MergePatch,
            batch_mode: WorkQueueBatchMode::Batch,
            item_schema: json!({}),
            action_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({}),
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: vec![],
        },
    )
    .await?;
    let item = WorkQueueItemRepository::create(
        pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: "targets.old_inbox".into(),
            item_key: None,
            priority: 0,
            status: WorkQueueItemStatus::Queued,
            payload: json!({}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "test".into(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await?;
    let execution = ExecutionRepository::create(
        pool,
        CreateExecutionInput {
            action_ref: "targets.run".into(),
            executor: Some(owner.id),
            status: ExecutionStatus::Running,
            ..Default::default()
        },
    )
    .await?;
    let inquiry = InquiryRepository::create(
        pool,
        CreateInquiryInput {
            created_by_execution: execution.id,
            prompt: "test".into(),
            response_schema: None,
            response_options: vec![attune_common::models::inquiry::InquiryResponseOption {
                r#ref: "continue".into(),
                label: "Continue".into(),
                style: attune_common::models::inquiry::InquiryResponseOptionStyle::Default,
                response: json!({}),
            }],
            assigned_to: None,
            status: InquiryStatus::Pending,
            response: None,
            timeout_at: None,
        },
    )
    .await?;
    for (kind, id, resource, reference) in [
        (
            "work_queue",
            queue.id,
            Resource::Queues,
            queue.r#ref.clone(),
        ),
        (
            "work_queue_item",
            item.id,
            Resource::QueueItems,
            queue.r#ref.clone(),
        ),
        (
            "inquiry",
            inquiry.id,
            Resource::Inquiries,
            format!("inquiry:{}", inquiry.id),
        ),
    ] {
        let n = notification(kind, id);
        let permitted = WebSocketAuthContext::test_context(
            owner.id,
            TokenType::Access,
            vec![scoped(resource, &reference)],
        );
        let denied = WebSocketAuthContext::test_context(
            neighbor.id,
            TokenType::Access,
            vec![scoped(resource, "neighbor.other")],
        );
        for filter in [
            SubscriptionFilter::Entity {
                entity_type: kind.into(),
                entity_id: id,
            },
            SubscriptionFilter::EntityType(kind.into()),
            SubscriptionFilter::NotificationType(n.notification_type.clone()),
        ] {
            assert!(
                filter_allowed_for_identity(
                    &filter,
                    AuthorizationContext::new(owner.id),
                    &TokenType::Access,
                    &[],
                    &[],
                    &permitted.grants,
                    pool
                )
                .await
            );
        }
        assert!(
            notification_allowed_for_identity(&n, &permitted, pool).await,
            "authorized {kind}"
        );
        assert!(
            !notification_allowed_for_identity(&n, &denied, pool).await,
            "neighbor {kind}"
        );
        assert!(
            !notification_allowed_for_identity(
                &n,
                &WebSocketAuthContext::test_context(neighbor.id, TokenType::Access, vec![]),
                pool
            )
            .await
        );
        // All/user filters cannot bypass the production dispatch authorization.
        let manager = SubscriberManager::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        manager.register("denied".into(), Arc::new(denied), tx);
        manager.subscribe(&"denied".into(), SubscriptionFilter::All);
        dispatch_notification(&manager, pool, n.clone()).await;
        assert!(rx.try_recv().is_err());
    }
    // Persisted inquiry participants need no ambient inquiry read grant.
    let participant = WebSocketAuthContext::test_context(owner.id, TokenType::Access, vec![]);
    assert!(
        notification_allowed_for_identity(&notification("inquiry", inquiry.id), &participant, pool)
            .await
    );
    assert!(
        human_delivery::allowed(
            pool,
            &participant,
            &ClientMessage::Notification(notification("inquiry", inquiry.id))
        )
        .await
    );
    let mut mismatched = notification("work_queue", queue.id);
    mismatched.notification_type = "inquiry_created".into();
    let global = WebSocketAuthContext::test_context(
        owner.id,
        TokenType::Access,
        vec![Grant {
            resource: Resource::Queues,
            actions: vec![Action::Read],
            constraints: None,
        }],
    );
    assert!(!notification_allowed_for_identity(&mismatched, &global, pool).await);
    assert!(
        !notification_allowed_for_identity(&notification("future", queue.id), &global, pool).await
    );
    let grant = scoped(Resource::Queues, &queue.r#ref);
    let set = PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: "targets.observe".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::to_value(vec![grant.clone()])?,
        },
    )
    .await?;
    let assignment = PermissionAssignmentRepository::create(
        pool,
        CreatePermissionAssignmentInput {
            identity: owner.id,
            permset: set.id,
        },
    )
    .await?;
    let auth = WebSocketAuthContext::test_context(owner.id, TokenType::Access, vec![grant]);
    let message = ClientMessage::Notification(notification("work_queue", queue.id));
    assert!(human_delivery::allowed(pool, &auth, &message).await);
    check_cancelled_delivery_releases_locks(db.pool(), pool, queue.id, &auth, &message).await?;
    check_revocation_waits_for_delivery(db.pool(), pool, queue.id, assignment.id, &auth, &message)
        .await?;
    assert!(
        !human_delivery::allowed(pool, &auth, &message).await,
        "queued frame after revocation"
    );
    let unknown = notification("future_execution", queue.id);
    assert!(!notification_allowed_for_identity(&unknown, &auth, pool).await);
    assert!(!human_delivery::allowed(pool, &auth, &ClientMessage::Notification(unknown)).await);
    for filter in [
        SubscriptionFilter::EntityType("future".into()),
        SubscriptionFilter::Entity {
            entity_type: "future".into(),
            entity_id: queue.id,
        },
        SubscriptionFilter::NotificationType("future_execution_created".into()),
    ] {
        assert!(
            !filter_allowed_for_identity(
                &filter,
                AuthorizationContext::new(owner.id),
                &TokenType::Access,
                &[],
                &["admin".into()],
                &[],
                pool
            )
            .await
        );
    }
    // Private queue discovery requires management, not just ambient read.
    use attune_common::repositories::{work_queue::UpdateWorkQueueInput, Update};
    WorkQueueRepository::update(
        pool,
        queue.id,
        UpdateWorkQueueInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    assert!(
        !notification_allowed_for_identity(&notification("work_queue", queue.id), &global, pool)
            .await
    );
    assert!(
        !filter_allowed_for_identity(
            &SubscriptionFilter::Entity {
                entity_type: "work_queue".into(),
                entity_id: queue.id
            },
            AuthorizationContext::new(owner.id),
            &TokenType::Access,
            &[],
            &[],
            &global.grants,
            pool
        )
        .await
    );
    let mut manager = global.clone();
    manager.grants[0].actions.push(Action::Update);
    manager.grants.push(Grant {
        resource: Resource::QueueItems,
        actions: vec![Action::Read],
        constraints: None,
    });
    assert!(
        notification_allowed_for_identity(&notification("work_queue", queue.id), &manager, pool)
            .await
    );
    assert!(
        notification_allowed_for_identity(
            &notification("work_queue_item", item.id),
            &manager,
            pool
        )
        .await
    );
    let only_items = WebSocketAuthContext::test_context(
        owner.id,
        TokenType::Access,
        vec![Grant {
            resource: Resource::QueueItems,
            actions: vec![Action::Read],
            constraints: None,
        }],
    );
    assert!(
        !notification_allowed_for_identity(
            &notification("work_queue_item", item.id),
            &only_items,
            pool
        )
        .await
    );
    use attune_common::repositories::inquiry::UpdateInquiryInput;
    InquiryRepository::update(
        pool,
        inquiry.id,
        UpdateInquiryInput {
            assigned_to: Some(neighbor.id),
            ..Default::default()
        },
    )
    .await?;
    let assignee = WebSocketAuthContext::test_context(neighbor.id, TokenType::Access, vec![]);
    assert!(
        notification_allowed_for_identity(&notification("inquiry", inquiry.id), &assignee, pool)
            .await
    );
    assert!(
        filter_allowed_for_identity(
            &SubscriptionFilter::Entity {
                entity_type: "inquiry".into(),
                entity_id: inquiry.id
            },
            AuthorizationContext::new(neighbor.id),
            &TokenType::Access,
            &[],
            &[],
            &[],
            pool
        )
        .await
    );
    // Structural pack ownership and current declared-role membership.
    use attune_common::repositories::{
        identity::{
            CreateIdentityRoleAssignmentInput, CreatePermissionSetRoleAssignmentInput,
            PermissionSetRoleAssignmentRepository, UpdateIdentityInput,
        },
        pack::{CreatePackInput, PackRepository},
        Patch,
    };
    let pack = PackRepository::create(
        pool,
        CreatePackInput {
            r#ref: "targets".into(),
            label: "Targets".into(),
            description: None,
            version: "1.0.0".into(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: vec![],
            runtime_deps: vec![],
            dependencies: vec![],
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    PackRepository::set_installed_by(pool, pack.id, owner.id).await?;
    WorkQueueRepository::update(
        pool,
        queue.id,
        UpdateWorkQueueInput {
            pack: Some(Patch::Set(pack.id)),
            pack_ref: Some(Patch::Set(pack.r#ref.clone())),
            ..Default::default()
        },
    )
    .await?;
    let owner_grant: Grant = serde_json::from_value(
        json!({"resource":"queues", "actions":["read","update"], "constraints":{"pack_owner":"self"}}),
    )?;
    let owned =
        WebSocketAuthContext::test_context(owner.id, TokenType::Access, vec![owner_grant.clone()]);
    let member = WebSocketAuthContext::test_context(
        neighbor.id,
        TokenType::Access,
        vec![owner_grant.clone()],
    );
    let queue_notification = notification("work_queue", queue.id);
    assert!(
        !notification_allowed_for_identity(&queue_notification, &owned, pool).await,
        "pack association does not establish management of an ad hoc queue"
    );
    WorkQueueRepository::update(
        pool,
        queue.id,
        UpdateWorkQueueInput {
            is_adhoc: Some(false),
            ..Default::default()
        },
    )
    .await?;
    assert!(notification_allowed_for_identity(&queue_notification, &owned, pool).await);
    assert!(!notification_allowed_for_identity(&queue_notification, &member, pool).await);
    let mut connection = pool.acquire().await?;
    PackRepository::set_owner_roles(&mut connection, pack.id, vec!["target-maintainers".into()])
        .await?;
    drop(connection);
    let membership = IdentityRoleAssignmentRepository::create(
        pool,
        CreateIdentityRoleAssignmentInput {
            identity: neighbor.id,
            role: "target-maintainers".into(),
            source: "local".into(),
            managed: false,
        },
    )
    .await?;
    let member_set = PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: "targets.owner".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::to_value(vec![owner_grant])?,
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        pool,
        CreatePermissionAssignmentInput {
            identity: neighbor.id,
            permset: member_set.id,
        },
    )
    .await?;
    assert!(notification_allowed_for_identity(&queue_notification, &member, pool).await);
    assert!(
        human_delivery::allowed(
            pool,
            &member,
            &ClientMessage::Notification(queue_notification.clone())
        )
        .await
    );
    IdentityRoleAssignmentRepository::delete(pool, membership.id).await?;
    assert!(
        !human_delivery::allowed(
            pool,
            &member,
            &ClientMessage::Notification(queue_notification.clone())
        )
        .await
    );

    let scoped_item_grant = scoped(Resource::QueueItems, &queue.r#ref);
    let item_set = PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: "targets.item_read".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::to_value(vec![scoped_item_grant.clone()])?,
        },
    )
    .await?;
    IdentityRoleAssignmentRepository::create(
        pool,
        CreateIdentityRoleAssignmentInput {
            identity: owner.id,
            role: "target-item-readers".into(),
            source: "local".into(),
            managed: false,
        },
    )
    .await?;
    let item_role = PermissionSetRoleAssignmentRepository::create(
        pool,
        CreatePermissionSetRoleAssignmentInput {
            permset: item_set.id,
            role: "target-item-readers".into(),
        },
    )
    .await?;
    let item_auth =
        WebSocketAuthContext::test_context(owner.id, TokenType::Access, vec![scoped_item_grant]);
    let item_message = ClientMessage::Notification(notification("work_queue_item", item.id));
    assert!(human_delivery::allowed(pool, &item_auth, &item_message).await);
    IdentityRepository::update(
        pool,
        owner.id,
        UpdateIdentityInput {
            frozen: Some(true),
            ..Default::default()
        },
    )
    .await?;
    assert!(!human_delivery::allowed(pool, &item_auth, &item_message).await);
    IdentityRepository::update(
        pool,
        owner.id,
        UpdateIdentityInput {
            frozen: Some(false),
            ..Default::default()
        },
    )
    .await?;
    assert!(human_delivery::allowed(pool, &item_auth, &item_message).await);
    PermissionSetRoleAssignmentRepository::delete(pool, item_role.id).await?;
    assert!(!human_delivery::allowed(pool, &item_auth, &item_message).await);
    check_non_queue_visibility(pool, owner.id, &pack).await?;
    one_slot.close().await;
    db.cleanup().await?;
    Ok(())
}

async fn wait_for_blocker(pool: &PgPool, waiter: i32, blocker: i32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let blocked = sqlx::query_scalar("SELECT $2 = ANY(pg_blocking_pids($1))")
                .bind(waiter)
                .bind(blocker)
                .fetch_one(pool)
                .await?;
            if blocked {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("backend {waiter} did not wait for {blocker}"))??;
    Ok(())
}

async fn check_revocation_waits_for_delivery(
    fixture_pool: &PgPool,
    delivery_pool: &PgPool,
    queue_id: i64,
    assignment_id: i64,
    auth: &WebSocketAuthContext,
    message: &ClientMessage,
) -> Result<()> {
    let delivery_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(delivery_pool)
        .await?;
    let mut holder = fixture_pool.begin().await?;
    let holder_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    WorkQueueRepository::find_by_id_for_update(&mut holder, queue_id)
        .await?
        .context("queue unavailable for delivery fence test")?;
    let mut revoker = fixture_pool.begin().await?;
    let revoker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *revoker)
        .await?;
    // A target-row wait means delivery has already retained the IAM rows.
    let revoke = async {
        wait_for_blocker(fixture_pool, delivery_pid, holder_pid).await?;
        anyhow::ensure!(
            PermissionAssignmentRepository::delete(&mut *revoker, assignment_id).await?,
            "assignment disappeared before revocation"
        );
        revoker.commit().await?;
        Ok::<(), anyhow::Error>(())
    };
    let unlock = async {
        wait_for_blocker(fixture_pool, revoker_pid, delivery_pid).await?;
        holder.rollback().await?;
        Ok::<(), anyhow::Error>(())
    };
    let deliver = async {
        anyhow::ensure!(
            human_delivery::allowed(delivery_pool, auth, message).await,
            "delivery that already fenced the direct grant was denied"
        );
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(6), async {
        tokio::try_join!(deliver, revoke, unlock)
    })
    .await
    .context("delivery and revocation did not finish after releasing the target")??;
    Ok(())
}

async fn check_cancelled_delivery_releases_locks(
    fixture_pool: &PgPool,
    delivery_pool: &PgPool,
    queue_id: i64,
    auth: &WebSocketAuthContext,
    message: &ClientMessage,
) -> Result<()> {
    use attune_common::repositories::schema_type::SchemaTypeRepository;

    let delivery_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(delivery_pool)
        .await?;
    let mut holder = fixture_pool.begin().await?;
    let holder_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    WorkQueueRepository::find_by_id_for_update(&mut holder, queue_id)
        .await?
        .context("queue unavailable for cancellation test")?;
    {
        let delivery = human_delivery::allowed(delivery_pool, auth, message);
        tokio::pin!(delivery);
        tokio::select! {
            _ = &mut delivery => anyhow::bail!("delivery did not wait on the queue"),
            result = wait_for_blocker(fixture_pool, delivery_pid, holder_pid) => result?,
        }
    }
    let mut writer = fixture_pool.begin().await?;
    // Keep the external row lock held throughout both probes. Release of
    // graph admission depends on disposing the cancelled delivery.
    tokio::time::timeout(
        Duration::from_secs(8),
        SchemaTypeRepository::lock_reclamation(&mut writer),
    )
    .await
    .context("cancelled delivery retained graph admission")??;
    let control = ClientMessage::Error {
        message: "invalid filter".into(),
    };
    anyhow::ensure!(
        tokio::time::timeout(
            Duration::from_secs(2),
            human_delivery::allowed(delivery_pool, auth, &control)
        )
        .await
        .context("control frame waited on graph admission")?,
        "control frame did not reuse the working pool"
    );
    writer.rollback().await?;
    holder.rollback().await?;
    Ok(())
}

async fn check_non_queue_visibility(
    pool: &PgPool,
    identity_id: i64,
    pack: &attune_common::models::Pack,
) -> Result<()> {
    use attune_common::{
        models::{
            ArtifactClassification, ArtifactType, ArtifactVisibility, EnforcementCondition,
            EnforcementStatus, OwnerType, RetentionPolicyType,
        },
        repositories::{
            action::CreateActionInput,
            artifact::CreateArtifactInput,
            event::{CreateEnforcementInput, CreateEventInput},
            rule::CreateRuleInput,
            trigger::{CreateTriggerInput, TriggerRepository},
        },
    };
    let action = ActionRepository::create(
        pool,
        CreateActionInput {
            r#ref: "targets.visibility".into(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Visibility".into(),
            description: None,
            entrypoint: Some("run.py".into()),
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            runtime: None,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: json!({}),
            worker_selector: json!({}),
            worker_tolerations: json!([]),
            worker_affinity: json!({}),
            param_schema: None,
            out_schema: None,
            output_policy: Default::default(),
            output_format: Default::default(),
            is_adhoc: false,
            accesses_mcp: false,
            default_execution_permission_set_refs: vec![],
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: vec![],
            log_retention_policy: None,
            log_retention_limit: None,
            stdout_log_inline_max_bytes: None,
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            timeout_seconds: None,
        },
    )
    .await?;
    let trigger = TriggerRepository::create(
        pool,
        CreateTriggerInput {
            r#ref: "targets.trigger".into(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: "Trigger".into(),
            description: None,
            enabled: true,
            param_schema: None,
            out_schema: None,
            event_config_schema: None,
            sensor: None,
            sensor_ref: None,
            is_adhoc: false,
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: vec![],
        },
    )
    .await?;
    let rule = RuleRepository::create(
        pool,
        CreateRuleInput {
            r#ref: "targets.rule".into(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Rule".into(),
            description: None,
            action: action.id,
            action_ref: action.r#ref.clone(),
            trigger: trigger.id,
            trigger_ref: trigger.r#ref.clone(),
            conditions: json!({}),
            action_params: json!({}),
            trigger_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            enabled: true,
            is_adhoc: false,
            owner_identity: None,
        },
    )
    .await?;
    let event = EventRepository::create(
        pool,
        CreateEventInput {
            trigger: Some(trigger.id),
            trigger_ref: trigger.r#ref.clone(),
            config: None,
            payload: None,
            trace_tag: None,
            source: None,
            source_ref: None,
            rule: None,
            rule_ref: None,
        },
    )
    .await?;
    let enforcement = EnforcementRepository::create(
        pool,
        CreateEnforcementInput {
            rule: Some(rule.id),
            rule_ref: rule.r#ref.clone(),
            trigger_ref: trigger.r#ref.clone(),
            config: None,
            event: Some(event.id),
            status: EnforcementStatus::Created,
            payload: json!({}),
            condition: EnforcementCondition::All,
            conditions: json!([]),
        },
    )
    .await?;
    let artifact = ArtifactRepository::create(
        pool,
        CreateArtifactInput {
            r#ref: "targets.visibility.artifact".into(),
            scope: OwnerType::Action,
            owner: action.r#ref.clone(),
            r#type: ArtifactType::Progress,
            visibility: ArtifactVisibility::Private,
            classification: ArtifactClassification::General,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 10,
            name: None,
            description: None,
            content_type: None,
            data: None,
        },
    )
    .await?;
    let root = ExecutionRepository::create(
        pool,
        CreateExecutionInput {
            action: Some(action.id),
            action_ref: action.r#ref.clone(),
            executor: Some(identity_id),
            ..Default::default()
        },
    )
    .await?;
    let child = ExecutionRepository::create(
        pool,
        CreateExecutionInput {
            action_ref: "targets.child".into(),
            parent: Some(root.id),
            enforcement: Some(enforcement.id),
            trace_tag: Some("stored.trace".into()),
            config: Some(json!({"private": "configuration"})),
            ..Default::default()
        },
    )
    .await?;
    let orphan = ExecutionRepository::create(
        pool,
        CreateExecutionInput {
            action_ref: action.r#ref,
            parent: Some(i64::MAX),
            ..Default::default()
        },
    )
    .await?;
    let grants = vec![
        scoped(Resource::Rules, &rule.r#ref),
        scoped(Resource::Artifacts, &artifact.r#ref),
    ];
    let permission_set = PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: "targets.non_queue".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: serde_json::to_value(&grants)?,
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        pool,
        CreatePermissionAssignmentInput {
            identity: identity_id,
            permset: permission_set.id,
        },
    )
    .await?;
    let auth = WebSocketAuthContext::test_context(identity_id, TokenType::Access, grants);
    let mut rule_notification = notification("rule_lifecycle", rule.id);
    rule_notification.notification_type = "rule_lifecycle_changed".into();
    for frame in [
        notification("enforcement", enforcement.id),
        rule_notification,
        notification("artifact", artifact.id),
        notification("execution", child.id),
    ] {
        let kind = frame.entity_type.clone();
        assert!(
            human_delivery::allowed(pool, &auth, &ClientMessage::Notification(frame)).await,
            "{kind} must authorize with one working connection"
        );
    }
    let mut hint = notification("execution", child.id);
    hint.notification_type = "execution_status_changed".into();
    hint.payload = json!({
        "auth_mode": "deferred",
        "status": "running",
        "old_status": "scheduled",
        "old_executor": 42,
        "executor": null,
        "trace_tag": "untrusted.publisher.trace",
        "result": "private payload",
    });
    let row =
        human_delivery::authorize_frame(pool, &auth, &ClientMessage::Notification(hint.clone()))
            .await?
            .context("readable execution summary")?;
    assert_eq!(row.status, ExecutionStatus::Requested);
    let payload = execution_summary_delivery(&hint, row)?.payload;
    assert_eq!(payload["id"], child.id);
    assert_eq!(payload["action_ref"], child.action_ref);
    assert_eq!(payload["rule_ref"], rule.r#ref);
    assert_eq!(payload["trigger_ref"], trigger.r#ref);
    assert_eq!(payload["trace_tag"], "stored.trace");
    assert_eq!(payload["created"], json!(child.created));
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["old_status"], "scheduled");
    assert_eq!(payload["old_executor"], 42);
    assert_eq!(payload.get("executor"), Some(&serde_json::Value::Null));
    assert_eq!(payload["auth_mode"], "full");
    assert!(payload.get("config").is_none());
    assert!(payload.get("result").is_none());
    assert!(
        !human_delivery::allowed(
            pool,
            &auth,
            &ClientMessage::Notification(notification("execution", orphan.id))
        )
        .await,
        "a public action cannot rescue missing ancestry within the owner walk"
    );
    let mut branch = orphan.id;
    for depth in 1..=64 {
        branch = ExecutionRepository::create(
            pool,
            CreateExecutionInput {
                action_ref: "targets.child".into(),
                parent: Some(branch),
                ..Default::default()
            },
        )
        .await?
        .id;
        if depth >= 63 {
            let frame = ClientMessage::Notification(notification("execution", branch));
            assert_eq!(
                human_delivery::allowed(pool, &auth, &frame).await,
                depth == 64,
                "missing parent relative to the 64-ancestor owner scope"
            );
        }
    }
    // Corrupt this owned fixture to exercise defensive cycle handling.
    sqlx::query("UPDATE execution SET parent = id WHERE id = $1")
        .bind(orphan.id)
        .execute(pool)
        .await?;
    let cycle = ClientMessage::Notification(notification("execution", orphan.id));
    assert!(
        !tokio::time::timeout(
            Duration::from_secs(2),
            human_delivery::allowed(pool, &auth, &cycle),
        )
        .await?
    );
    let mut event_notice = notification("event", event.id);
    event_notice.payload["created"] = json!(event.created);
    let event_frame = ClientMessage::Notification(event_notice);
    // Shadow only the visibility query's relation on this dedicated connection.
    // The Access transaction starts and loads IAM before that query fails.
    sqlx::query("CREATE TEMP TABLE event (id TEXT)")
        .execute(pool)
        .await?;
    assert!(!human_delivery::allowed(pool, &auth, &event_frame).await);
    sqlx::query("DROP TABLE IF EXISTS pg_temp.event")
        .execute(pool)
        .await?;
    assert!(human_delivery::allowed(pool, &auth, &event_frame).await);

    let visible_event = sqlx::query_as::<_, (i64, chrono::DateTime<chrono::Utc>)>(
        "INSERT INTO event (trigger, trigger_ref) VALUES ($1, $2) RETURNING id, created",
    )
    .bind(trigger.id)
    .bind(&trigger.r#ref)
    .fetch_one(pool)
    .await?;
    let (event_id, visible_created) = visible_event;
    let hidden_created = visible_created - chrono::Duration::days(1);
    sqlx::query("INSERT INTO event (id, trigger_ref, created) VALUES ($1, $2, $3)")
        .bind(event_id)
        .bind("targets.hidden-trigger")
        .bind(hidden_created)
        .execute(pool)
        .await?;
    for (created, allowed) in [
        (json!(visible_created), true),
        (json!(hidden_created), false),
        (json!("invalid"), false),
        (serde_json::Value::Null, false),
    ] {
        let mut notice = notification("event", event_id);
        if !created.is_null() {
            notice.payload["created"] = created;
        }
        assert_eq!(
            notification_allowed_for_identity(&notice, &auth, pool).await,
            allowed
        );
        assert_eq!(
            human_delivery::allowed(pool, &auth, &ClientMessage::Notification(notice)).await,
            allowed
        );
    }

    // A qualified enforcement authorizes its event, including when a twin
    // exists, and cannot authorize the twin after the original is deleted.
    let (event_id, visible_created): (i64, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "INSERT INTO event (trigger_ref) VALUES ('targets.enforcement-only') RETURNING id, created",
    )
    .fetch_one(pool)
    .await?;
    let hidden_created = visible_created - chrono::Duration::days(1);
    sqlx::query("INSERT INTO event (id, trigger_ref, created) VALUES ($1, $2, $3)")
        .bind(event_id)
        .bind("targets.hidden-trigger")
        .bind(hidden_created)
        .execute(pool)
        .await?;
    let mut visible = notification("event", event_id);
    visible.payload["created"] = json!(visible_created);
    assert!(!notification_allowed_for_identity(&visible, &auth, pool).await);
    assert!(
        !human_delivery::allowed(pool, &auth, &ClientMessage::Notification(visible.clone())).await
    );
    let qualified = "INSERT INTO enforcement
        (rule, rule_ref, trigger_ref, event, event_created, status, payload)
        VALUES ($1, $2, $3, $4, $5, 'processed', '{}') RETURNING id";
    let enforcement_id: i64 = sqlx::query_scalar(qualified)
        .bind(rule.id)
        .bind(&rule.r#ref)
        .bind(&trigger.r#ref)
        .bind(event_id)
        .bind(visible_created)
        .fetch_one(pool)
        .await?;
    let mut hidden = notification("event", event_id);
    hidden.payload["created"] = json!(hidden_created);
    assert!(notification_allowed_for_identity(&visible, &auth, pool).await);
    assert!(
        human_delivery::allowed(pool, &auth, &ClientMessage::Notification(visible.clone())).await
    );
    assert!(!notification_allowed_for_identity(&hidden, &auth, pool).await);
    let legacy_id: i64 = sqlx::query_scalar(qualified)
        .bind(rule.id)
        .bind(&rule.r#ref)
        .bind(&trigger.r#ref)
        .bind(event_id)
        .bind(Option::<chrono::DateTime<chrono::Utc>>::None)
        .fetch_one(pool)
        .await?;
    assert!(!notification_allowed_for_identity(&visible, &auth, pool).await);
    assert!(!notification_allowed_for_identity(&hidden, &auth, pool).await);
    assert!(EnforcementRepository::delete(pool, legacy_id).await?);
    assert_eq!(
        sqlx::query("DELETE FROM event WHERE id = $1 AND created = $2")
            .bind(event_id)
            .bind(visible_created)
            .execute(pool)
            .await?
            .rows_affected(),
        1
    );
    assert!(EnforcementRepository::find_by_id(pool, enforcement_id)
        .await?
        .is_some());
    assert!(!notification_allowed_for_identity(&hidden, &auth, pool).await);
    assert!(!human_delivery::allowed(pool, &auth, &ClientMessage::Notification(hidden)).await);
    Ok(())
}

#[test]
fn unknown_subscription_catalog_is_rejected_before_credential_specific_admission() {
    for filter in [
        "entity:future:1",
        "entity_type:future",
        "notification_type:future_execution_created",
    ] {
        assert!(parse_subscription_filter(filter).is_err(), "{filter}");
    }
    for filter in [
        "entity:work_queue:1",
        "entity_type:inquiry",
        "notification_type:work_queue_item_updated",
        "trigger_ref:custom.trigger",
        "all",
    ] {
        assert!(parse_subscription_filter(filter).is_ok(), "{filter}");
    }
}
