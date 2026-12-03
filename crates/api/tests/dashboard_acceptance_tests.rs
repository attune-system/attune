use attune_api::authz::AuthorizationService;
use attune_common::models::{
    ActionReferenceVisibility, DashboardScopeType, DashboardVisibility, Pack, WorkQueueBatchMode,
    WorkQueueDispatchStatus, WorkQueueItemStatus, WorkQueueUpdateStrategy,
};
use attune_common::repositories::dashboard::{
    CreateDashboardInput, DashboardRepository, UpdateDashboardInput,
};
use attune_common::repositories::identity::{
    CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
    PermissionAssignmentRepository, PermissionSetRepository,
};
use attune_common::repositories::{
    work_queue::{
        CreateWorkQueueDispatchInput, CreateWorkQueueInput, CreateWorkQueueItemInput,
        WorkQueueDispatchRepository, WorkQueueItemRepository, WorkQueueRepository,
    },
    Create,
};
use axum::http::StatusCode;
use chrono::TimeZone;
use chrono::{Duration, Utc};
use helpers::{create_test_action, create_test_pack, Result, TestContext};
use serde_json::{json, Value};
use sqlx::types::Json;

mod dashboard_acceptance_fixtures;
mod helpers;

#[tokio::test]
async fn dashboard_local_event_iam_is_positive_owner_filtered_and_never_reuses_ref_cache(
) -> Result<()> {
    use attune_common::repositories::{
        event::{CreateEventInput, EventRepository},
        trigger::{CreateTriggerInput, TriggerRepository},
        Delete,
    };
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "local_dashboard_iam",
        json!([{"resource":"dashboards","actions":["read"]}]),
    )
    .await?;
    let claims = attune_common::auth::jwt::validate_token(&token, &ctx.state.jwt_config)?;
    let identity: i64 = claims.sub.parse()?;
    let local = create_test_pack(&ctx.pool, "dashboard_iam_local").await?;
    let foreign = create_test_pack(&ctx.pool, "dashboard_iam_foreign").await?;
    let set = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!("{}.events", local.r#ref),
            pack: Some(local.id),
            pack_ref: Some(local.r#ref.clone()),
            label: None,
            description: None,
            grants: json!([{"resource":"events","actions":["read"]}]),
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: set.id,
        },
    )
    .await?;
    AuthorizationService::invalidate_identity_authz_cache(identity).await;
    AuthorizationService::invalidate_permission_set_caches().await;
    let mut local_events = Vec::new();
    let mut local_trigger_ref = String::new();
    for pack in [&local, &foreign] {
        let reference = format!("{}.signal", pack.r#ref);
        let trigger = TriggerRepository::create(
            &ctx.pool,
            CreateTriggerInput {
                r#ref: reference.clone(),
                pack: Some(pack.id),
                pack_ref: Some(pack.r#ref.clone()),
                label: "Signal".into(),
                description: None,
                enabled: true,
                param_schema: None,
                event_config_schema: None,
                out_schema: None,
                sensor: None,
                sensor_ref: None,
                is_adhoc: false,
                reference_visibility: Default::default(),
                reference_allowed_pack_refs: vec![],
            },
        )
        .await?;
        for _ in 0..2 {
            let event = EventRepository::create(
                &ctx.pool,
                CreateEventInput {
                    trigger: Some(trigger.id),
                    trigger_ref: reference.clone(),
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
            if pack.id == local.id {
                local_events.push(event.id);
                local_trigger_ref = reference.clone();
            }
        }
    }
    let dashboard_ref = format!("fixture.local_scope_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Local IAM",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("events", "event_count")],
            &[("events_card", "events")],
            None,
        ),
    )
    .await?;
    let request = json!({"include_meta":true,"time_range":{"start":(Utc::now()-Duration::hours(2)).to_rfc3339(),"end":(Utc::now()+Duration::hours(1)).to_rfc3339()}});
    let path = format!("/api/v1/dashboards/{dashboard_ref}/data");
    let response = ctx.post(&path, request.clone(), Some(&token)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    let source = dashboard_acceptance_fixtures::source_by_id(&body, "events");
    assert_eq!(source["status"], "ok");
    assert_eq!(source["data"].as_array().unwrap().len(), 1);
    assert_eq!(source["data"][0]["series"], local_trigger_ref);
    assert_eq!(source["data"][0]["count"], 2);
    assert_eq!(source["meta"]["authorization_mode"], "identity_filtered");
    for id in local_events {
        EventRepository::delete(&ctx.pool, id).await?;
    }
    let body: Value = ctx.post(&path, request, Some(&token)).await?.json().await?;
    let source = dashboard_acceptance_fixtures::source_by_id(&body, "events");
    assert!(source["data"].as_array().unwrap().is_empty());
    assert_eq!(source["meta"]["cache_hit"], false);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn inquiry_and_worker_sources_apply_reference_grants_before_aggregation() -> Result<()> {
    use attune_common::{
        models::enums::{SensorProcessStatus, WorkerStatus, WorkerType},
        repositories::{
            runtime::{CreateRuntimeInput, CreateWorkerInput, RuntimeRepository, WorkerRepository},
            sensor_process::{SensorProcessRepository, UpsertSensorProcessStartInput},
            trigger::{CreateSensorInput, SensorRepository},
        },
    };
    let ctx = TestContext::new().await?;
    let created = Utc.with_ymd_and_hms(2026, 3, 10, 10, 30, 0).unwrap();
    let mut inquiry_refs = Vec::new();
    for _ in 0..4 {
        let id: i64 = sqlx::query_scalar(
            "WITH creator AS (INSERT INTO execution (action_ref) \
             VALUES ('fixture.dashboard_inquiry') RETURNING id) \
             INSERT INTO inquiry (created_by_execution, prompt, response_options, status, created) \
             SELECT id, 'Dashboard fixture', $1, 'pending', $2 FROM creator RETURNING id",
        )
        .bind(Json(json!([{
            "ref": "approve", "label": "Approve", "style": "positive", "response": {"approved": true}
        }])))
        .bind(created)
        .fetch_one(&ctx.pool)
        .await?;
        inquiry_refs.push(format!("inquiry:{id}"));
    }
    let pack = create_test_pack(&ctx.pool, "dashboard_sensor_fixture").await?;
    let runtime = RuntimeRepository::create(
        &ctx.pool,
        CreateRuntimeInput {
            r#ref: format!("{}.native", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            name: "native".into(),
            description: None,
            aliases: vec![],
            distributions: json!({}),
            installation: None,
            execution_config: json!({}),
            auto_detected: false,
            detection_config: json!({}),
        },
    )
    .await?;
    let sensor = SensorRepository::create(
        &ctx.pool,
        CreateSensorInput {
            r#ref: format!("{}.worker_sensor", pack.r#ref),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: "Worker sensor".into(),
            description: None,
            entrypoint: "worker_sensor".into(),
            runtime: runtime.id,
            runtime_ref: runtime.r#ref,
            runtime_version_constraint: None,
            enabled: true,
            param_schema: None,
            config: None,
            worker_selector: json!({}),
            worker_tolerations: json!([]),
            worker_affinity: json!({}),
            log_retention_policy: None,
            log_retention_limit: None,
            artifact_retention_policy: None,
            artifact_retention_limit: None,
        },
    )
    .await?;
    for name in ["visible-worker", "other-worker"] {
        let worker = WorkerRepository::create(
            &ctx.pool,
            CreateWorkerInput {
                name: name.to_string(),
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
        SensorProcessRepository::upsert_starting_or_running(
            &ctx.pool,
            UpsertSensorProcessStartInput {
                sensor: sensor.id,
                sensor_ref: sensor.r#ref.clone(),
                worker: worker.id,
                worker_name: worker.name,
                status: SensorProcessStatus::Running,
                pid: None,
                started_at: Some(created),
                active_rule_count: 1,
                log_artifact_ref: Some(format!("fixture.{name}_log")),
                meta: None,
                reset_failure_count: true,
            },
        )
        .await?;
    }
    let token = register_user_with_grants(&ctx, "dashboard_scoped_sources", json!([
        {"resource": "dashboards", "actions": ["read"]},
        {"resource": "inquiries", "actions": ["read"], "constraints": {
            "refs": [&inquiry_refs[0], &inquiry_refs[1]], "pack_refs": ["fixture"]
        }},
        {"resource": "inquiries", "actions": ["read"], "constraints": {
            "refs": [&inquiry_refs[2], &inquiry_refs[3]], "pack_refs": ["elsewhere"]
        }},
        {"resource": "workers", "actions": ["read"], "constraints": {"refs": ["visible-worker"]}}
    ])).await?;
    let empty_token = register_user_with_grants(
        &ctx,
        "dashboard_empty_source_refs",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "inquiries", "actions": ["read"], "constraints": {"refs": []}},
            {"resource": "workers", "actions": ["read"], "constraints": {"refs": []}}
        ]),
    )
    .await?;
    let sources = [
        ("backlog", "inquiry_backlog"),
        ("sla", "inquiry_sla"),
        ("health", "worker_health"),
        ("status", "worker_status"),
        ("sensor", "sensor_health"),
    ];
    let dashboard_ref = "fixture.scoped_sources";
    create_dashboard(
        &ctx,
        dashboard_ref,
        "Scoped Sources",
        dashboard_acceptance_fixtures::dashboard_spec(
            &sources,
            &[
                ("a", "backlog"),
                ("b", "sla"),
                ("c", "health"),
                ("d", "status"),
                ("e", "sensor"),
            ],
            Some(json!([{"id": "pack_ref", "type": "pack_ref"}])),
        ),
    )
    .await?;
    let path = format!("/api/v1/dashboards/{dashboard_ref}/data");
    let request = json!({"include_meta": true, "time_range": {
        "start": (created - Duration::minutes(30)).to_rfc3339(),
        "end": (created + Duration::minutes(30)).to_rfc3339()
    }});
    let response = ctx.post(&path, request.clone(), Some(&token)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    for (source_id, metric) in [("backlog", "pending_count"), ("sla", "total_inquiries")] {
        let source = dashboard_acceptance_fixtures::source_by_id(&body, source_id);
        assert_eq!(source["status"], "ok", "{source}");
        assert_eq!(source["data"].as_array().unwrap().len(), 1);
        assert_eq!(source["data"][0][metric], 2);
    }
    for source_id in ["health", "status", "sensor"] {
        let source = dashboard_acceptance_fixtures::source_by_id(&body, source_id);
        assert_eq!(source["status"], "ok", "{source}");
        assert_eq!(source["data"].as_array().unwrap().len(), 1);
        assert_eq!(source["data"][0]["worker_name"], "visible-worker");
    }
    let source = dashboard_acceptance_fixtures::source_by_id(&body, "sensor");
    assert_eq!(
        source["data"][0]["log_artifact_ref"],
        "fixture.visible-worker_log"
    );
    assert_eq!(source["meta"]["cache_hit"], false);

    let other = WorkerRepository::find_by_name(&ctx.pool, "other-worker")
        .await?
        .unwrap();
    let other_token = register_user_with_grants(
        &ctx,
        "dashboard_worker_id",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "workers", "actions": ["read"], "constraints": {"ids": [other.id]}}
        ]),
    )
    .await?;
    let other_body: Value = ctx
        .post(&path, request.clone(), Some(&other_token))
        .await?
        .json()
        .await?;
    let source = dashboard_acceptance_fixtures::source_by_id(&other_body, "sensor");
    assert_eq!(source["status"], "ok", "{source}");
    assert_eq!(source["data"].as_array().unwrap().len(), 1);
    assert_eq!(source["data"][0]["worker_id"], other.id);
    assert_eq!(source["meta"]["cache_hit"], false);

    let mut disjoint = request.clone();
    disjoint["filters"] = json!({"pack_ref": "outside"});
    let body: Value = ctx
        .post(&path, disjoint, Some(&token))
        .await?
        .json()
        .await?;
    for source_id in ["backlog", "sla"] {
        let source = dashboard_acceptance_fixtures::source_by_id(&body, source_id);
        assert_eq!(source["status"], "empty", "{source}");
        assert_eq!(source["data"], json!([]));
    }
    let body: Value = ctx
        .post(&path, request, Some(&empty_token))
        .await?
        .json()
        .await?;
    for (source_id, _) in sources {
        let source = dashboard_acceptance_fixtures::source_by_id(&body, source_id);
        assert_eq!(source["status"], "empty", "{source}");
        assert_eq!(source["data"], json!([]));
    }
    ctx.cleanup().await?;
    Ok(())
}

fn assert_time_series_sorted(data: &Value, field: &str) {
    let rows = data[field]
        .as_array()
        .expect("time-series field must be an array");

    let mut previous: Option<(String, Option<String>)> = None;
    for row in rows {
        let current = (
            row["bucket"].as_str().unwrap_or_default().to_string(),
            row["label"].as_str().map(str::to_string),
        );
        if let Some(prev) = &previous {
            assert!(
                prev <= &current,
                "{field} rows must be sorted by bucket then label"
            );
        }
        previous = Some(current);
    }
}

async fn register_user_with_grants(
    ctx: &TestContext,
    login_prefix: &str,
    grants: Value,
) -> Result<String> {
    register_user_with_scoped_grants(ctx, login_prefix, grants, None).await
}

async fn register_user_with_scoped_grants(
    ctx: &TestContext,
    login_prefix: &str,
    grants: Value,
    pack: Option<&Pack>,
) -> Result<String> {
    let login = format!("{}_{}", login_prefix, uuid::Uuid::new_v4().simple());
    let response = ctx
        .post(
            "/auth/register",
            json!({
                "login": login,
                "password": "TestPassword123!",
                "display_name": format!("Dashboard User {}", login),
            }),
            None,
        )
        .await?;
    assert!(
        response.status() == StatusCode::OK || response.status() == StatusCode::CREATED,
        "expected 200/201 from /auth/register, got {}",
        response.status()
    );
    let body: Value = response.json().await?;
    let token = body["data"]["access_token"]
        .as_str()
        .expect("missing access token")
        .to_string();

    let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
        .await?
        .expect("registered identity should exist");
    let permset = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!(
                "{}.dashboard_{}",
                pack.map_or("test", |pack| &pack.r#ref),
                uuid::Uuid::new_v4().simple()
            ),
            pack: pack.map(|pack| pack.id),
            pack_ref: pack.map(|pack| pack.r#ref.clone()),
            label: Some("Dashboard test grants".to_string()),
            description: None,
            grants,
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: permset.id,
        },
    )
    .await?;
    AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    AuthorizationService::invalidate_permission_set_caches().await;

    Ok(token)
}

async fn create_dashboard(
    ctx: &TestContext,
    dashboard_ref: &str,
    label: &str,
    spec: Value,
) -> Result<attune_common::models::dashboard::Dashboard> {
    create_dashboard_with_scope(
        ctx,
        dashboard_ref,
        label,
        spec,
        DashboardScopeType::Global,
        "global",
        None,
    )
    .await
}

async fn create_dashboard_with_scope(
    ctx: &TestContext,
    dashboard_ref: &str,
    label: &str,
    spec: Value,
    scope_type: DashboardScopeType,
    scope_ref: &str,
    owner_identity: Option<i64>,
) -> Result<attune_common::models::dashboard::Dashboard> {
    assert!(spec.is_object(), "dashboard spec must be object");
    Ok(DashboardRepository::create(
        &ctx.pool,
        CreateDashboardInput {
            r#ref: dashboard_ref.to_string(),
            scope_type,
            scope_ref: scope_ref.to_string(),
            pack: None,
            owner_identity,
            visibility: DashboardVisibility::Public,
            is_adhoc: true,
            label: label.to_string(),
            description: Some("Dashboard acceptance test".to_string()),
            enabled: true,
            is_default_home: false,
            spec_version: 1,
            spec,
            tags: vec!["acceptance".to_string()],
            created_by: None,
        },
    )
    .await?)
}

async fn create_dashboard_queue_fixture(
    ctx: &TestContext,
    pack_ref: &str,
    queue_suffix: &str,
) -> Result<attune_common::models::work_queue::WorkQueue> {
    let pack = create_test_pack(&ctx.pool, pack_ref).await?;
    let action_ref = format!("{}.dispatch", pack_ref);
    let action = create_test_action(&ctx.pool, pack.id, &pack.r#ref, &action_ref).await?;
    let queue_ref = format!("{}.{}", pack_ref, queue_suffix);
    Ok(WorkQueueRepository::create(
        &ctx.pool,
        CreateWorkQueueInput {
            r#ref: queue_ref,
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref),
            is_adhoc: false,
            label: "Dashboard Queue".to_string(),
            description: Some("Dashboard acceptance fixture queue".to_string()),
            enabled: true,
            accepting_new_items: true,
            dispatch_action: Some(action.id),
            dispatch_action_ref: action.r#ref,
            default_priority: 0,
            allow_pending_update: true,
            update_strategy: WorkQueueUpdateStrategy::MergePatch,
            batch_mode: WorkQueueBatchMode::Single,
            item_schema: json!({}),
            action_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({}),
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: Vec::new(),
        },
    )
    .await?)
}

async fn seed_queue_item_terminal_state(
    ctx: &TestContext,
    queue: &attune_common::models::work_queue::WorkQueue,
    item_key: &str,
    status: WorkQueueItemStatus,
    at: chrono::DateTime<Utc>,
) -> Result<()> {
    let item = WorkQueueItemRepository::create(
        &ctx.pool,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: Some(item_key.to_string()),
            priority: 0,
            status,
            payload: json!({ "item": item_key }),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "api".to_string(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 1,
            last_error: None,
            ack_summary: None,
        },
    )
    .await?;

    let mut tx = ctx.pool.begin().await?;
    sqlx::query("ALTER TABLE work_queue_item DISABLE TRIGGER update_work_queue_item_updated")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE work_queue_item SET created = $2, updated = $2 WHERE id = $1")
        .bind(item.id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE work_queue_item ENABLE TRIGGER update_work_queue_item_updated")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    Ok(())
}

async fn seed_queue_dispatch_terminal_state(
    ctx: &TestContext,
    queue: &attune_common::models::work_queue::WorkQueue,
    seed: QueueDispatchTerminalSeed<'_>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO execution (id, action_ref, status, created, started_at, updated)
        VALUES ($1, $2, $3::execution_status_enum, $4, $5, $6)
        "#,
    )
    .bind(seed.execution_id)
    .bind(queue.dispatch_action_ref.clone())
    .bind(seed.execution_status)
    .bind(seed.created_at)
    .bind(seed.started_at)
    .bind(seed.finished_at)
    .execute(&ctx.pool)
    .await?;

    let dispatch = WorkQueueDispatchRepository::create(
        &ctx.pool,
        CreateWorkQueueDispatchInput {
            id: None,
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            execution: seed.execution_id,
            status: seed.dispatch_status,
            leased_item_count: seed.leased_item_count,
        },
    )
    .await?;

    let mut tx = ctx.pool.begin().await?;
    sqlx::query(
        "ALTER TABLE work_queue_dispatch DISABLE TRIGGER update_work_queue_dispatch_updated",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE work_queue_dispatch SET created = $2, updated = $3 WHERE id = $1")
        .bind(dispatch.id)
        .bind(seed.created_at)
        .bind(seed.finished_at)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE work_queue_dispatch ENABLE TRIGGER update_work_queue_dispatch_updated",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(())
}

struct QueueDispatchTerminalSeed<'a> {
    execution_id: i64,
    execution_status: &'a str,
    dispatch_status: WorkQueueDispatchStatus,
    leased_item_count: i32,
    created_at: chrono::DateTime<Utc>,
    started_at: chrono::DateTime<Utc>,
    finished_at: chrono::DateTime<Utc>,
}

async fn seed_execution_status(
    ctx: &TestContext,
    entity_id: i64,
    action_ref: &str,
    status: &str,
    at: chrono::DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO execution_history (time, operation, entity_id, entity_ref, changed_fields, old_values, new_values)
        VALUES ($1, 'UPDATE', $2, $3, $4, $5, $6)
        "#,
    )
    .bind(at)
    .bind(entity_id)
    .bind(action_ref)
    .bind(vec!["status"])
    .bind(Json(json!({"status": "running"})))
    .bind(Json(json!({ "status": status })))
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

#[test]
fn fixtures_include_expected_request_shape() {
    let request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    assert_eq!(request["filters"], json!({}));
    assert_eq!(request["include_meta"], true);
    assert_eq!(request["request_id"], "acceptance-test");
}

#[test]
fn fixtures_enforce_source_meta_and_order_contract_shape() {
    let response = serde_json::json!({
        "data": {
            "sources": [
                {
                    "source_id": "a",
                    "meta": {
                        "authorization_mode": "operator_global",
                        "freshness_mode": "raw_only",
                        "aggregate_watermark": null,
                        "read_coverage": null,
                        "cache_hit": false,
                        "bucket_size": null,
                        "truncated": false,
                        "unit_hints": {},
                        "ordering": [],
                        "authorized_refs": null
                    }
                },
                {
                    "source_id": "b",
                    "meta": {
                        "authorization_mode": "identity_filtered",
                        "freshness_mode": "raw_only",
                        "aggregate_watermark": null,
                        "read_coverage": null,
                        "cache_hit": true,
                        "bucket_size": "1h",
                        "truncated": false,
                        "unit_hints": {},
                        "ordering": ["bucket_start"],
                        "authorized_refs": {"action_refs": ["core.echo"]}
                    }
                }
            ]
        }
    });

    dashboard_acceptance_fixtures::assert_source_order(&response, &["a", "b"]);
    let sources = response["data"]["sources"]
        .as_array()
        .expect("sources must be an array");
    for source in sources {
        dashboard_acceptance_fixtures::assert_required_source_meta_fields(source);
    }
}

#[tokio::test]
async fn analytics_dashboard_is_deterministic_for_identical_explicit_ranges() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "analytics_dashboard",
        json!([
            {"resource": "executions", "actions": ["read"]},
            {"resource": "events", "actions": ["read"]},
            {"resource": "enforcements", "actions": ["read"]},
            {"resource": "workers", "actions": ["read"]}
        ]),
    )
    .await?;

    let until = Utc::now() - Duration::hours(1);
    let since = until - Duration::hours(6);
    let path = format!(
        "/api/v1/analytics/dashboard?since={}&until={}",
        since.to_rfc3339().replace('+', "%2B"),
        until.to_rfc3339().replace('+', "%2B")
    );

    let first = ctx.get(&path, Some(&token)).await?;
    let second = ctx.get(&path, Some(&token)).await?;

    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);

    let first_body: Value = first.json().await?;
    let second_body: Value = second.json().await?;

    assert_eq!(
        first_body["data"], second_body["data"],
        "identical requests must return identical payloads"
    );

    let data = &first_body["data"];
    assert_time_series_sorted(data, "execution_throughput");
    assert_time_series_sorted(data, "execution_status");
    assert_time_series_sorted(data, "event_volume");
    assert_time_series_sorted(data, "enforcement_volume");
    assert_time_series_sorted(data, "worker_status");

    Ok(())
}

#[tokio::test]
async fn analytics_dashboard_requires_authentication() -> Result<()> {
    let ctx = TestContext::new().await?;
    let response = ctx.get("/api/v1/analytics/dashboard", None).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn analytics_endpoints_read_recent_raw_records_and_empty_ranges() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "analytics_raw",
        json!([
            {"resource": "executions", "actions": ["read"]},
            {"resource": "events", "actions": ["read"]},
            {"resource": "enforcements", "actions": ["read"]},
            {"resource": "workers", "actions": ["read"]}
        ]),
    )
    .await?;
    let now = Utc::now();
    let start = now - Duration::hours(2);
    for status in [
        "failed",
        "failed",
        "timeout",
        "completed",
        "cancelled",
        "abandoned",
    ] {
        seed_execution_status(&ctx, 1, "fixture.a", status, now).await?;
    }
    sqlx::query("INSERT INTO execution (action_ref, created) VALUES ('fixture.a', $1)")
        .bind(now)
        .execute(&ctx.pool)
        .await?;
    sqlx::query("INSERT INTO event (trigger_ref, created) VALUES ('fixture.trigger', $1)")
        .bind(now)
        .execute(&ctx.pool)
        .await?;
    sqlx::query("INSERT INTO enforcement (rule_ref, trigger_ref, payload, created) VALUES ('fixture.rule', 'fixture.trigger', '{}', $1)").bind(now).execute(&ctx.pool).await?;
    sqlx::query("INSERT INTO worker_history (time, operation, entity_id, entity_ref, changed_fields, new_values) VALUES ($1, 'UPDATE', 1, 'fixture-worker', ARRAY['status'], '{\"status\":\"offline\"}')").bind(now).execute(&ctx.pool).await?;
    for (endpoint, expected) in [
        ("executions/status", 6),
        ("executions/throughput", 1),
        ("events/volume", 1),
        ("enforcements/volume", 1),
        ("workers/status", 1),
    ] {
        let path = format!(
            "/api/v1/analytics/{endpoint}?since={}&until={}",
            start.to_rfc3339().replace('+', "%2B"),
            now.to_rfc3339().replace('+', "%2B")
        );
        assert_eq!(
            ctx.get(&path, None).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = ctx.get(&path, Some(&token)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await?;
        let rows = body["data"]["data"].as_array().expect("series");
        if endpoint != "enforcements/volume" {
            assert_eq!(
                body["data"]["read_coverage"]["mode"], "raw_only",
                "{endpoint}"
            );
            assert_eq!(body["data"]["read_coverage"]["summary_ranges"], json!([]));
        }
        assert_eq!(
            rows.iter()
                .map(|row| row["value"].as_i64().unwrap())
                .sum::<i64>(),
            expected,
            "{endpoint}"
        );
        let empty_path = format!(
            "/api/v1/analytics/{endpoint}?since=2000-01-01T00:00:00Z&until=2000-01-01T01:00:00Z"
        );
        let empty: Value = ctx.get(&empty_path, Some(&token)).await?.json().await?;
        assert_eq!(empty["data"]["data"], json!([]), "{endpoint}");
    }
    let path = format!(
        "/api/v1/analytics/executions/failure-rate?since={}&until={}",
        start.to_rfc3339().replace('+', "%2B"),
        now.to_rfc3339().replace('+', "%2B")
    );
    let failure: Value = ctx.get(&path, Some(&token)).await?.json().await?;
    assert_eq!(failure["data"]["total_terminal"], 4);
    assert_eq!(failure["data"]["failed_count"], 2);
    assert_eq!(failure["data"]["timeout_count"], 1);
    assert_eq!(failure["data"]["completed_count"], 1);
    assert_eq!(failure["data"]["failure_rate_pct"], 75.0);
    let empty: Value = ctx.get("/api/v1/analytics/executions/failure-rate?since=2000-01-01T00:00:00Z&until=2000-01-01T01:00:00Z", Some(&token)).await?.json().await?;
    assert_eq!(empty["data"]["total_terminal"], 0);
    assert_eq!(empty["data"]["failure_rate_pct"], 0.0);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn dashboard_raw_metadata_and_partial_hour_terminal_counts() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_raw",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "executions", "actions": ["read"]},
            {"resource": "events", "actions": ["read"]}
        ]),
    )
    .await?;
    let dashboard_ref = format!("fixture.raw_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Raw boundary contract",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[
                ("count", "execution_count"),
                ("status", "execution_status_breakdown"),
                ("events", "event_count"),
            ],
            &[
                ("count_card", "count"),
                ("status_card", "status"),
                ("event_card", "events"),
            ],
            None,
        ),
    )
    .await?;
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    for (minute, status) in [
        (50, "completed"),
        (60, "failed"),
        (61, "running"),
        (62, "failed"),
        (63, "cancelled"),
        (124, "completed"),
        (125, "completed"),
    ] {
        seed_execution_status(
            &ctx,
            1,
            "fixture.a",
            status,
            base + Duration::minutes(minute),
        )
        .await?;
    }
    for minute in [50, 60, 124, 125] {
        sqlx::query("INSERT INTO event (trigger_ref, created) VALUES ('fixture.trigger', $1)")
            .bind(base + Duration::minutes(minute))
            .execute(&ctx.pool)
            .await?;
    }
    let mut request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    request["time_range"] = json!({"start": (base + Duration::minutes(30)).to_rfc3339(), "end": (base + Duration::minutes(125)).to_rfc3339()});
    let response = ctx
        .post(
            &format!("/api/v1/dashboards/{dashboard_ref}/data"),
            request,
            Some(&token),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["partial"], false);
    for source in body["sources"].as_array().expect("sources") {
        assert_eq!(source["status"], "ok");
        dashboard_acceptance_fixtures::assert_raw_source_meta(source);
    }
    assert_eq!(
        dashboard_acceptance_fixtures::source_by_id(&body, "count")["data"],
        json!([
            {"bucket_start": "2026-06-01T01:00:00Z", "series": "all", "count": 3},
            {"bucket_start": "2026-06-01T02:00:00Z", "series": "all", "count": 1}
        ])
    );
    assert_eq!(
        dashboard_acceptance_fixtures::source_by_id(&body, "status")["data"],
        json!([
            {"bucket_start": "2026-06-01T01:00:00Z", "status": "cancelled", "count": 1},
            {"bucket_start": "2026-06-01T01:00:00Z", "status": "failed", "count": 2},
            {"bucket_start": "2026-06-01T02:00:00Z", "status": "completed", "count": 1}
        ])
    );
    assert_eq!(
        dashboard_acceptance_fixtures::source_by_id(&body, "events")["data"],
        json!([
            {"bucket_start": "2026-06-01T01:00:00Z", "series": "all", "count": 1},
            {"bucket_start": "2026-06-01T02:00:00Z", "series": "all", "count": 1}
        ])
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn native_dashboard_clean_dirty_and_raw_modes_keep_authorized_terminal_attempts() -> Result<()>
{
    let ctx = TestContext::new().await?;
    let operator = register_user_with_grants(
        &ctx,
        "native_analytics",
        json!([
            {"resource":"executions", "actions":["read"]}
        ]),
    )
    .await?;
    let token = register_user_with_grants(&ctx, "native_dashboard", json!([
        {"resource":"dashboards", "actions":["read"]},
        {"resource":"executions", "actions":["read"], "constraints":{"pack_refs":["core"], "refs":["core.allowed_action"]}}
    ])).await?;
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    // Identity-filtered sources suppress cohorts smaller than two. Keep each
    // terminal-status bucket visible so all three read modes exercise it.
    for (minute, status) in [
        (5, "failed"),
        (6, "failed"),
        (7, "cancelled"),
        (8, "abandoned"),
        (9, "cancelled"),
        (10, "abandoned"),
        (65, "completed"),
        (66, "running"),
        (67, "completed"),
    ] {
        seed_execution_status(
            &ctx,
            1,
            "core.allowed_action",
            status,
            base + Duration::minutes(minute),
        )
        .await?;
    }
    seed_execution_status(
        &ctx,
        2,
        "core.blocked_action",
        "failed",
        base + Duration::minutes(20),
    )
    .await?;
    let request = json!({"include_meta":true, "time_range":{"start":base.to_rfc3339(), "end":(base + Duration::hours(2)).to_rfc3339()}});
    for (phase, mode, expected) in [
        (0, "raw_only", 8),
        (1, "summary_only", 8),
        (2, "summary_plus_raw", 9),
    ] {
        if phase == 1 {
            // Test-owned oracle materialization, including empty hours.
            let mut tx = ctx.pool.begin().await?;
            sqlx::query("INSERT INTO execution_status_hourly_summary (bucket, action_ref, new_status, transition_count) SELECT date_trunc('hour', time, 'UTC'), entity_ref, new_values->>'status', COUNT(*)::bigint FROM execution_history WHERE time >= $1 AND time < $2 AND 'status' = ANY(changed_fields) GROUP BY 1, 2, 3")
                .bind(base).bind(base + Duration::hours(3)).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO native_summary_hour (kind, bucket, refreshed_at) SELECT 'execution_status', bucket, NOW() FROM generate_series($1::timestamptz, $2::timestamptz, INTERVAL '1 hour') AS bucket")
                .bind(base).bind(base + Duration::hours(2)).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM native_summary_invalidation WHERE kind = 'execution_status'")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        if phase == 2 {
            seed_execution_status(
                &ctx,
                1,
                "core.allowed_action",
                "failed",
                base + Duration::minutes(45),
            )
            .await?;
        }
        let dedicated_path = format!(
            "/api/v1/analytics/executions/status?since={}&until={}",
            base.to_rfc3339().replace('+', "%2B"),
            (base + Duration::minutes(119))
                .to_rfc3339()
                .replace('+', "%2B")
        );
        let dedicated_response = ctx.get(&dedicated_path, Some(&operator)).await?;
        assert_eq!(dedicated_response.status(), StatusCode::OK);
        let dedicated: Value = dedicated_response.json().await?;
        assert_eq!(dedicated["data"]["read_coverage"]["mode"], mode);
        assert_eq!(
            dedicated["data"]["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["value"].as_i64().unwrap())
                .sum::<i64>(),
            expected + 2,
            "dedicated status includes running and the globally authorized blocked action"
        );
        // Each phase has a distinct cache key. Fresh response caching must not
        // obscure which database read plan this test exercises.
        let dashboard_ref = format!("core.native_{phase}_{}", uuid::Uuid::new_v4().simple());
        create_dashboard(
            &ctx,
            &dashboard_ref,
            "Native analytics",
            dashboard_acceptance_fixtures::dashboard_spec(
                &[
                    ("count", "execution_count"),
                    ("status", "execution_status_breakdown"),
                ],
                &[("count_card", "count"), ("status_card", "status")],
                None,
            ),
        )
        .await?;
        let path = format!("/api/v1/dashboards/{dashboard_ref}/data");
        assert_eq!(
            ctx.post(&path, request.clone(), None).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = ctx.post(&path, request.clone(), Some(&token)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await?;
        for source in body["sources"].as_array().unwrap() {
            assert_eq!(source["meta"]["freshness_mode"], mode);
            assert_eq!(source["meta"]["read_coverage"]["mode"], mode);
            assert_eq!(source["meta"]["authorization_mode"], "identity_filtered");
            assert_eq!(
                source["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["count"].as_i64().unwrap())
                    .sum::<i64>(),
                expected,
                "phase {phase}, source {}: {}",
                source["source_id"],
                source["data"]
            );
        }
        let count = dashboard_acceptance_fixtures::source_by_id(&body, "count");
        assert!(count["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["series"] == "core.allowed_action"));
        assert_eq!(
            dashboard_acceptance_fixtures::source_by_id(&body, "status")["data"],
            json!([
                {"bucket_start": "2026-06-01T00:00:00Z", "status": "abandoned", "count": 2},
                {"bucket_start": "2026-06-01T00:00:00Z", "status": "cancelled", "count": 2},
                {"bucket_start": "2026-06-01T00:00:00Z", "status": "failed", "count": if phase == 2 { 3 } else { 2 }},
                {"bucket_start": "2026-06-01T01:00:00Z", "status": "completed", "count": 2}
            ]),
            "phase {phase} must preserve authorized terminal attempts"
        );
        if phase == 2 {
            assert_eq!(
                count["meta"]["aggregate_watermark"],
                Value::Null,
                "dirty prefix cannot get a watermark from a later clean hour"
            );
        }
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn dashboard_ref_resolution_precedence_identity_pack_global() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_resolve",
        json!([{"resource": "dashboards", "actions": ["read"]}]),
    )
    .await?;
    let me = ctx.get("/auth/me", Some(&token)).await?;
    assert_eq!(me.status(), StatusCode::OK);
    let me_body: Value = me.json().await?;
    let identity_id = me_body["data"]["id"]
        .as_i64()
        .expect("auth/me data.id should be an integer");

    let pack_only_ref = format!("core.packscope_{}", uuid::Uuid::new_v4().simple());
    create_dashboard_with_scope(
        &ctx,
        &pack_only_ref,
        "Pack Scope",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            None,
        ),
        DashboardScopeType::Pack,
        "core",
        None,
    )
    .await?;
    create_dashboard(
        &ctx,
        &pack_only_ref,
        "Global Scope",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            None,
        ),
    )
    .await?;

    let pack_only_response = ctx
        .get(
            &format!("/api/v1/dashboards/{}", pack_only_ref),
            Some(&token),
        )
        .await?;
    assert_eq!(pack_only_response.status(), StatusCode::OK);
    let pack_only_body: Value = pack_only_response.json().await?;
    assert_eq!(pack_only_body["data"]["scope_type"], "pack");
    assert_eq!(pack_only_body["data"]["scope_ref"], "core");

    let full_precedence_ref = format!("core.precedence_{}", uuid::Uuid::new_v4().simple());
    create_dashboard_with_scope(
        &ctx,
        &full_precedence_ref,
        "Identity Scope",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            None,
        ),
        DashboardScopeType::Identity,
        &identity_id.to_string(),
        Some(identity_id),
    )
    .await?;
    create_dashboard_with_scope(
        &ctx,
        &full_precedence_ref,
        "Pack Scope",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            None,
        ),
        DashboardScopeType::Pack,
        "core",
        None,
    )
    .await?;
    create_dashboard(
        &ctx,
        &full_precedence_ref,
        "Global Scope",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            None,
        ),
    )
    .await?;

    let full_precedence_response = ctx
        .get(
            &format!("/api/v1/dashboards/{}", full_precedence_ref),
            Some(&token),
        )
        .await?;
    assert_eq!(full_precedence_response.status(), StatusCode::OK);
    let full_precedence_body: Value = full_precedence_response.json().await?;
    assert_eq!(full_precedence_body["data"]["scope_type"], "identity");
    assert_eq!(
        full_precedence_body["data"]["scope_ref"],
        identity_id.to_string()
    );

    Ok(())
}

#[tokio::test]
async fn dashboard_partial_failure_contract_mixed_source_statuses() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_partial",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "executions", "actions": ["read"]}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.partial_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Partial Contract",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[
                ("a_forbidden", "queue_backlog"),
                ("c_ok", "execution_count"),
            ],
            &[("card_forbidden", "a_forbidden"), ("card_ok", "c_ok")],
            None,
        ),
    )
    .await?;

    let now = Utc::now();
    seed_execution_status(
        &ctx,
        9001,
        "core.allowed_action",
        "completed",
        now - Duration::minutes(30),
    )
    .await?;

    let mut request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    request["source_ids"] = json!(["c_ok", "a_forbidden"]);
    request["time_range"] = json!({
        "start": (now - Duration::hours(2)).to_rfc3339(),
        "end": now.to_rfc3339()
    });

    let response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            request,
            Some(&token),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;

    assert_eq!(body["partial"], true);
    dashboard_acceptance_fixtures::assert_source_order(
        &json!({ "data": { "sources": body["sources"] }}),
        &["a_forbidden", "c_ok"],
    );

    let forbidden = dashboard_acceptance_fixtures::source_by_id(&body, "a_forbidden");
    let ok = dashboard_acceptance_fixtures::source_by_id(&body, "c_ok");
    assert_eq!(forbidden["status"], "forbidden");
    assert_eq!(ok["status"], "ok");
    assert_eq!(ok["meta"]["authorization_mode"], "operator_global");
    assert_eq!(ok["meta"]["authorized_refs"], Value::Null);
    for source in body["sources"].as_array().expect("sources array") {
        dashboard_acceptance_fixtures::assert_required_source_meta_fields(source);
    }
    Ok(())
}

#[tokio::test]
async fn dashboard_scope_rbac_isolation_and_cache_context_partitioning() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_scope",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "executions", "actions": ["read"], "constraints": {"pack_refs": ["core"], "refs": ["core.allowed_action"]}}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.scope_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Scope/RBAC Contract",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("execution_source", "execution_count")],
            &[("card_execution", "execution_source")],
            Some(json!([{ "id": "action_ref", "type": "action_ref" }])),
        ),
    )
    .await?;

    let now = Utc::now();
    seed_execution_status(
        &ctx,
        9101,
        "core.allowed_action",
        "completed",
        now - Duration::minutes(40),
    )
    .await?;
    seed_execution_status(
        &ctx,
        9101,
        "core.allowed_action",
        "failed",
        now - Duration::minutes(40),
    )
    .await?;
    seed_execution_status(
        &ctx,
        9102,
        "core.blocked_action",
        "completed",
        now - Duration::minutes(35),
    )
    .await?;

    let mut base_request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    base_request["source_ids"] = json!(["execution_source"]);
    base_request["time_range"] = json!({
        "start": (now - Duration::hours(2)).to_rfc3339(),
        "end": now.to_rfc3339()
    });

    let allowed_response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            base_request.clone(),
            Some(&token),
        )
        .await?;
    assert_eq!(allowed_response.status(), StatusCode::OK);
    let allowed_body: Value = allowed_response.json().await?;
    let source = dashboard_acceptance_fixtures::source_by_id(&allowed_body, "execution_source");
    assert_eq!(source["meta"]["authorization_mode"], "identity_filtered");
    assert_eq!(
        source["meta"]["authorized_refs"],
        json!({
            "pack_refs": ["core"],
            "action_refs": ["core.allowed_action"]
        })
    );
    let series = source["data"]
        .as_array()
        .expect("execution data array")
        .iter()
        .map(|row| row["series"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert!(
        series.iter().all(|entry| entry == "core.allowed_action"),
        "response must not leak blocked action refs: {series:?}"
    );
    assert_eq!(
        source["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["count"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
    dashboard_acceptance_fixtures::assert_raw_source_meta(source);

    let mut denied_filter_request = base_request.clone();
    denied_filter_request["filters"] = json!({"action_ref": "core.blocked_action"});
    let denied_response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            denied_filter_request,
            Some(&token),
        )
        .await?;
    assert_eq!(denied_response.status(), StatusCode::OK);
    let denied_body: Value = denied_response.json().await?;
    let denied_source =
        dashboard_acceptance_fixtures::source_by_id(&denied_body, "execution_source");
    assert_eq!(denied_source["status"], "empty");
    assert_eq!(
        denied_source["meta"]["authorized_refs"],
        json!({
            "pack_refs": ["core"],
            "action_refs": []
        })
    );

    Ok(())
}

#[tokio::test]
async fn dashboard_source_params_enforce_effective_scope_intersection() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_source_params",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "executions", "actions": ["read"], "constraints": {"pack_refs": ["core"], "refs": ["core.allowed_action", "core.other_action"]}}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.source_params_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Source Params Scope",
        json!({
            "layout": {
                "breakpoints": {
                    "lg": { "min_width": 1280, "columns": 12 },
                    "sm": { "min_width": 0, "columns": 4 }
                }
            },
            "filters": [
                { "id": "action_ref", "type": "action_ref" }
            ],
            "data_sources": {
                "execution_source": {
                    "type": "execution_count",
                    "params": {
                        "action_refs": ["core.allowed_action"]
                    }
                }
            },
            "cards": [
                {
                    "id": "card_execution",
                    "source": "execution_source",
                    "position": {
                        "lg": { "x": 0, "y": 0, "w": 6, "h": 4 },
                        "sm": { "x": 0, "y": 0, "w": 4, "h": 4 }
                    }
                }
            ]
        }),
    )
    .await?;

    let now = Utc::now();
    seed_execution_status(
        &ctx,
        9201,
        "core.allowed_action",
        "completed",
        now - Duration::minutes(20),
    )
    .await?;
    seed_execution_status(
        &ctx,
        9201,
        "core.allowed_action",
        "failed",
        now - Duration::minutes(20),
    )
    .await?;
    seed_execution_status(
        &ctx,
        9202,
        "core.other_action",
        "completed",
        now - Duration::minutes(15),
    )
    .await?;

    let mut base_request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    base_request["source_ids"] = json!(["execution_source"]);
    base_request["time_range"] = json!({
        "start": (now - Duration::hours(2)).to_rfc3339(),
        "end": now.to_rfc3339()
    });

    let scoped_response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            base_request.clone(),
            Some(&token),
        )
        .await?;
    assert_eq!(scoped_response.status(), StatusCode::OK);
    let scoped_body: Value = scoped_response.json().await?;
    let scoped_source =
        dashboard_acceptance_fixtures::source_by_id(&scoped_body, "execution_source");
    assert_eq!(
        scoped_source["meta"]["authorized_refs"],
        json!({
            "pack_refs": ["core"],
            "action_refs": ["core.allowed_action"]
        })
    );
    let scoped_series = scoped_source["data"]
        .as_array()
        .expect("execution data array")
        .iter()
        .map(|row| row["series"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert!(
        scoped_series
            .iter()
            .all(|entry| entry == "core.allowed_action"),
        "source params must constrain response to declared refs: {scoped_series:?}"
    );
    assert_eq!(
        scoped_source["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["count"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
    dashboard_acceptance_fixtures::assert_raw_source_meta(scoped_source);

    let mut filtered_request = base_request.clone();
    filtered_request["filters"] = json!({"action_ref": "core.other_action"});
    let filtered_response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            filtered_request,
            Some(&token),
        )
        .await?;
    assert_eq!(filtered_response.status(), StatusCode::OK);
    let filtered_body: Value = filtered_response.json().await?;
    let filtered_source =
        dashboard_acceptance_fixtures::source_by_id(&filtered_body, "execution_source");
    assert_eq!(filtered_source["status"], "empty");
    assert_eq!(
        filtered_source["meta"]["authorized_refs"],
        json!({
            "pack_refs": ["core"],
            "action_refs": []
        })
    );

    Ok(())
}

#[tokio::test]
async fn dashboard_queue_sources_execute_with_expected_shapes() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_queue_sources",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "queue_items", "actions": ["read"]},
            {"resource": "queues", "actions": ["read"]}
        ]),
    )
    .await?;

    let queue = create_dashboard_queue_fixture(&ctx, "core", "dashboard_queue").await?;
    let window_start = Utc.with_ymd_and_hms(2026, 6, 25, 10, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 6, 25, 12, 0, 0).unwrap();

    seed_queue_item_terminal_state(
        &ctx,
        &queue,
        "completed",
        WorkQueueItemStatus::Completed,
        Utc.with_ymd_and_hms(2026, 6, 25, 10, 15, 0).unwrap(),
    )
    .await?;
    seed_queue_item_terminal_state(
        &ctx,
        &queue,
        "failed",
        WorkQueueItemStatus::Failed,
        Utc.with_ymd_and_hms(2026, 6, 25, 10, 35, 0).unwrap(),
    )
    .await?;
    seed_queue_item_terminal_state(
        &ctx,
        &queue,
        "skipped",
        WorkQueueItemStatus::Skipped,
        Utc.with_ymd_and_hms(2026, 6, 25, 11, 5, 0).unwrap(),
    )
    .await?;
    seed_queue_item_terminal_state(
        &ctx,
        &queue,
        "cancelled",
        WorkQueueItemStatus::Cancelled,
        Utc.with_ymd_and_hms(2026, 6, 25, 11, 40, 0).unwrap(),
    )
    .await?;

    seed_queue_dispatch_terminal_state(
        &ctx,
        &queue,
        QueueDispatchTerminalSeed {
            execution_id: 50_001,
            execution_status: "completed",
            dispatch_status: WorkQueueDispatchStatus::Completed,
            leased_item_count: 3,
            created_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 0, 0).unwrap(),
            started_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 5, 0).unwrap(),
            finished_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 20, 0).unwrap(),
        },
    )
    .await?;
    seed_queue_dispatch_terminal_state(
        &ctx,
        &queue,
        QueueDispatchTerminalSeed {
            execution_id: 50_002,
            execution_status: "timeout",
            dispatch_status: WorkQueueDispatchStatus::Failed,
            leased_item_count: 2,
            created_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 25, 0).unwrap(),
            started_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 30, 0).unwrap(),
            finished_at: Utc.with_ymd_and_hms(2026, 6, 25, 10, 50, 0).unwrap(),
        },
    )
    .await?;
    seed_queue_dispatch_terminal_state(
        &ctx,
        &queue,
        QueueDispatchTerminalSeed {
            execution_id: 50_003,
            execution_status: "cancelled",
            dispatch_status: WorkQueueDispatchStatus::Cancelled,
            leased_item_count: 1,
            created_at: Utc.with_ymd_and_hms(2026, 6, 25, 11, 0, 0).unwrap(),
            started_at: Utc.with_ymd_and_hms(2026, 6, 25, 11, 0, 0).unwrap(),
            finished_at: Utc.with_ymd_and_hms(2026, 6, 25, 11, 5, 0).unwrap(),
        },
    )
    .await?;
    let queue_ref = queue.r#ref.clone();

    let dashboard_ref = format!("core.queue_sources_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Queue Sources",
        json!({
            "layout": {
                "breakpoints": {
                    "lg": { "min_width": 1280, "columns": 12 },
                    "sm": { "min_width": 0, "columns": 4 }
                }
            },
            "data_sources": {
                "dispatch_source": {
                    "type": "queue_dispatch_stats",
                    "params": { "queue_ref": queue_ref.clone() }
                },
                "throughput_source": {
                    "type": "queue_throughput",
                    "params": { "queue_ref": queue_ref.clone() }
                }
            },
            "cards": [
                {
                    "id": "dispatch_card",
                    "source": "dispatch_source",
                    "position": {
                        "lg": { "x": 0, "y": 0, "w": 6, "h": 4 },
                        "sm": { "x": 0, "y": 0, "w": 4, "h": 4 }
                    }
                },
                {
                    "id": "throughput_card",
                    "source": "throughput_source",
                    "position": {
                        "lg": { "x": 6, "y": 0, "w": 6, "h": 4 },
                        "sm": { "x": 0, "y": 4, "w": 4, "h": 4 }
                    }
                }
            ]
        }),
    )
    .await?;

    let mut request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    request["time_range"] = json!({
        "start": window_start.to_rfc3339(),
        "end": window_end.to_rfc3339()
    });
    request["source_ids"] = json!(["dispatch_source", "throughput_source"]);

    let response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            request,
            Some(&token),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["partial"], false);

    let throughput = dashboard_acceptance_fixtures::source_by_id(&body, "throughput_source");
    assert_eq!(throughput["status"], "ok");
    assert_eq!(throughput["meta"]["bucket_size"], "1h");
    assert_eq!(
        throughput["meta"]["ordering"],
        json!(["bucket_start", "queue_ref"])
    );
    assert_eq!(
        throughput["meta"]["authorized_refs"],
        json!({ "queue_refs": [queue_ref.clone()] })
    );
    assert_eq!(
        throughput["data"],
        json!([
            {
                "bucket_start": "2026-06-25T10:00:00Z",
                "queue_ref": queue_ref.clone(),
                "completed": 1,
                "failed": 1,
                "skipped": 0,
                "cancelled": 0,
                "total_processed": 2
            },
            {
                "bucket_start": "2026-06-25T11:00:00Z",
                "queue_ref": queue_ref.clone(),
                "completed": 0,
                "failed": 0,
                "skipped": 1,
                "cancelled": 1,
                "total_processed": 2
            }
        ])
    );

    let dispatch = dashboard_acceptance_fixtures::source_by_id(&body, "dispatch_source");
    assert_eq!(dispatch["status"], "ok");
    assert_eq!(dispatch["meta"]["bucket_size"], "1h");
    assert_eq!(
        dispatch["meta"]["ordering"],
        json!(["bucket_start", "queue_ref", "status"])
    );
    assert_eq!(
        dispatch["meta"]["authorized_refs"],
        json!({ "queue_refs": [queue_ref.clone()] })
    );
    assert_eq!(
        dispatch["data"],
        json!([
            {
                "bucket_start": "2026-06-25T10:00:00Z",
                "queue_ref": queue_ref.clone(),
                "status": "completed",
                "dispatch_count": 1,
                "leased_item_count": 3,
                "avg_duration_seconds": 900.0,
                "max_duration_seconds": 900.0
            },
            {
                "bucket_start": "2026-06-25T10:00:00Z",
                "queue_ref": queue_ref.clone(),
                "status": "timeout",
                "dispatch_count": 1,
                "leased_item_count": 2,
                "avg_duration_seconds": 1200.0,
                "max_duration_seconds": 1200.0
            },
            {
                "bucket_start": "2026-06-25T11:00:00Z",
                "queue_ref": queue_ref,
                "status": "cancelled",
                "dispatch_count": 1,
                "leased_item_count": 1,
                "avg_duration_seconds": 300.0,
                "max_duration_seconds": 300.0
            }
        ])
    );

    Ok(())
}

#[tokio::test]
async fn dashboard_source_order_contract_is_deterministic() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_order",
        json!([
            {"resource": "dashboards", "actions": ["read"]},
            {"resource": "queue_items", "actions": ["read"]}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.order_{}", uuid::Uuid::new_v4().simple());
    create_dashboard(
        &ctx,
        &dashboard_ref,
        "Source Order Contract",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[
                ("z_source", "queue_backlog"),
                ("a_source", "queue_backlog"),
                ("m_source", "queue_backlog"),
            ],
            &[
                ("card_z", "z_source"),
                ("card_a", "a_source"),
                ("card_m", "m_source"),
            ],
            None,
        ),
    )
    .await?;

    let now = Utc::now();
    let mut request = dashboard_acceptance_fixtures::sample_dashboard_data_request();
    request["source_ids"] = json!(["z_source", "a_source", "m_source"]);
    request["card_ids"] = json!(["card_m", "card_z", "card_a"]);
    request["time_range"] = json!({
        "start": (now - Duration::hours(1)).to_rfc3339(),
        "end": now.to_rfc3339()
    });

    let first = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            request.clone(),
            Some(&token),
        )
        .await?;
    let second = ctx
        .post(
            &format!("/api/v1/dashboards/{}/data", dashboard_ref),
            request,
            Some(&token),
        )
        .await?;

    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    let first_body: Value = first.json().await?;
    let second_body: Value = second.json().await?;

    dashboard_acceptance_fixtures::assert_source_order(
        &json!({ "data": { "sources": first_body["sources"] }}),
        &["a_source", "m_source", "z_source"],
    );
    let mut first_sources = first_body["sources"].clone();
    let mut second_sources = second_body["sources"].clone();
    for source in first_sources.as_array_mut().expect("sources array") {
        assert_eq!(source["meta"]["cache_hit"], false);
        source["meta"]["cache_hit"] = Value::Null;
    }
    for source in second_sources.as_array_mut().expect("sources array") {
        assert_eq!(source["meta"]["cache_hit"], true);
        source["meta"]["cache_hit"] = Value::Null;
    }
    assert_eq!(
        first_sources, second_sources,
        "source envelopes except cache-hit metadata must be deterministic"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "integration test — requires database (blocked: timezone-aware dashboard bucketing endpoint not implemented yet)"]
async fn dashboard_timezone_bucketing_handles_dst_and_non_hour_offsets() -> Result<()> {
    let _ctx = TestContext::new().await?.with_auth().await?;
    // Target behavior:
    // - UTC, DST zones, and non-hour-offset zones yield correct local bucketing
    // - repeated DST local hours remain distinct by UTC bucket_start
    Ok(())
}

#[tokio::test]
async fn dashboard_optimistic_concurrency_rejects_stale_updates() -> Result<()> {
    let ctx = TestContext::new().await?;
    let dashboard_ref = format!("core.concurrent_{}", uuid::Uuid::new_v4().simple());
    let dashboard = create_dashboard(
        &ctx,
        &dashboard_ref,
        "Optimistic Concurrency",
        dashboard_acceptance_fixtures::dashboard_spec(
            &[("queue_source", "queue_backlog")],
            &[("queue_card", "queue_source")],
            None,
        ),
    )
    .await?;

    let updated = DashboardRepository::update_with_version(
        &ctx.pool,
        dashboard.id,
        UpdateDashboardInput {
            label: Some("Updated once".to_string()),
            expected_revision: Some(dashboard.revision),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(updated.revision, dashboard.revision + 1);

    let stale_error = DashboardRepository::update_with_version(
        &ctx.pool,
        dashboard.id,
        UpdateDashboardInput {
            label: Some("Stale update".to_string()),
            expected_revision: Some(dashboard.revision),
            ..Default::default()
        },
    )
    .await
    .expect_err("stale revision must be rejected");
    assert!(
        stale_error.to_string().contains("revision mismatch"),
        "expected revision mismatch error, got: {stale_error}"
    );

    let latest = DashboardRepository::update_with_version(
        &ctx.pool,
        dashboard.id,
        UpdateDashboardInput {
            label: Some("Updated twice".to_string()),
            expected_revision: Some(updated.revision),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(latest.revision, updated.revision + 1);

    Ok(())
}

#[tokio::test]
async fn dashboard_authoring_endpoints_support_create_preview_update_clone_and_delete() -> Result<()>
{
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_author",
        json!([
            {"resource": "dashboards", "actions": ["read", "create", "update", "delete"]},
            {"resource": "queue_items", "actions": ["read"]}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.authoring_{}", uuid::Uuid::new_v4().simple());
    let create_spec = dashboard_acceptance_fixtures::dashboard_spec(
        &[("queue_source", "queue_backlog")],
        &[("queue_card", "queue_source")],
        None,
    );
    let create_response = ctx
        .post(
            "/api/v1/dashboards",
            json!({
                "ref": dashboard_ref,
                "label": "Authoring Dashboard",
                "description": "Created through the API",
                "scope_type": "global",
                "visibility": "public",
                "enabled": true,
                "is_default_home": true,
                "spec_version": 1,
                "spec": create_spec,
                "tags": [" authoring ", "dashboard"]
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(create_response.status(), StatusCode::CREATED);
    let created_body: Value = create_response.json().await?;
    assert_eq!(created_body["data"]["ref"], dashboard_ref);
    assert_eq!(created_body["data"]["is_default_home"], true);
    assert_eq!(
        created_body["data"]["spec"]["ref"], created_body["data"]["ref"],
        "server should normalize persisted spec metadata"
    );
    assert_eq!(
        created_body["data"]["tags"],
        json!(["authoring", "dashboard"]),
        "server should normalize dashboard tags deterministically"
    );
    let created_revision = created_body["data"]["revision"]
        .as_i64()
        .expect("revision should be present");

    let preview_spec = dashboard_acceptance_fixtures::dashboard_spec(
        &[("queue_source", "queue_backlog")],
        &[("queue_card", "queue_source")],
        None,
    );
    let preview_response = ctx
        .post(
            "/api/v1/dashboards/preview",
            json!({
                "dashboard": {
                    "ref": dashboard_ref,
                    "label": "Preview Only Label",
                    "description": "Unsaved preview",
                    "scope_type": "global",
                    "visibility": "public",
                    "enabled": true,
                    "is_default_home": false,
                    "spec_version": 1,
                    "spec": preview_spec,
                    "tags": ["preview"]
                },
                "data_request": dashboard_acceptance_fixtures::sample_dashboard_data_request()
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(preview_response.status(), StatusCode::OK);
    let preview_body: Value = preview_response.json().await?;
    assert_eq!(preview_body["dashboard_ref"], dashboard_ref);
    assert_eq!(
        preview_body["sources"].as_array().map(Vec::len),
        Some(1),
        "preview should execute the unsaved draft spec"
    );

    let persisted_after_preview = ctx
        .get(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            Some(&token),
        )
        .await?;
    assert_eq!(persisted_after_preview.status(), StatusCode::OK);
    let persisted_after_preview_body: Value = persisted_after_preview.json().await?;
    assert_eq!(
        persisted_after_preview_body["data"]["label"], "Authoring Dashboard",
        "preview must not persist unsaved metadata"
    );

    let updated_spec = dashboard_acceptance_fixtures::dashboard_spec(
        &[
            ("queue_source", "queue_backlog"),
            ("second_queue", "queue_backlog"),
        ],
        &[
            ("queue_card", "queue_source"),
            ("second_card", "second_queue"),
        ],
        None,
    );
    let update_response = ctx
        .put(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            json!({
                "label": "Authoring Dashboard Updated",
                "description": {"op": "clear"},
                "enabled": false,
                "is_default_home": false,
                "spec": updated_spec,
                "tags": ["dashboard", "updated"],
                "expected_revision": created_revision
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(update_response.status(), StatusCode::OK);
    let updated_body: Value = update_response.json().await?;
    assert_eq!(updated_body["data"]["label"], "Authoring Dashboard Updated");
    assert_eq!(updated_body["data"]["description"], Value::Null);
    assert_eq!(updated_body["data"]["enabled"], false);
    assert_eq!(updated_body["data"]["revision"], created_revision + 1);

    let clone_ref = format!("core.authoring_clone_{}", uuid::Uuid::new_v4().simple());
    let clone_response = ctx
        .post(
            &format!("/api/v1/dashboards/{}/clone", dashboard_ref),
            json!({ "ref": clone_ref }),
            Some(&token),
        )
        .await?;
    assert_eq!(clone_response.status(), StatusCode::CREATED);
    let clone_body: Value = clone_response.json().await?;
    assert_eq!(clone_body["data"]["ref"], clone_ref);
    assert_eq!(
        clone_body["data"]["is_default_home"], false,
        "cloned dashboards must never inherit default-home status"
    );

    let delete_response = ctx
        .delete(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            Some(&token),
        )
        .await?;
    assert_eq!(delete_response.status(), StatusCode::OK);

    let missing_response = ctx
        .get(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            Some(&token),
        )
        .await?;
    assert_eq!(missing_response.status(), StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn dashboard_update_endpoint_returns_explicit_revision_conflict() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_conflict",
        json!([
            {"resource": "dashboards", "actions": ["read", "create", "update", "delete"]}
        ]),
    )
    .await?;

    let dashboard_ref = format!("core.conflict_{}", uuid::Uuid::new_v4().simple());
    let create_response = ctx
        .post(
            "/api/v1/dashboards",
            json!({
                "ref": dashboard_ref,
                "label": "Conflict Test",
                "scope_type": "global",
                "visibility": "public",
                "spec_version": 1,
                "spec": dashboard_acceptance_fixtures::dashboard_spec(
                    &[("queue_source", "queue_backlog")],
                    &[("queue_card", "queue_source")],
                    None
                ),
                "tags": ["conflict"]
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(create_response.status(), StatusCode::CREATED);
    let create_body: Value = create_response.json().await?;
    let revision = create_body["data"]["revision"]
        .as_i64()
        .expect("revision should be present");

    let first_update = ctx
        .put(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            json!({
                "label": "Conflict Test Updated",
                "expected_revision": revision
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(first_update.status(), StatusCode::OK);

    let stale_update = ctx
        .put(
            &format!("/api/v1/dashboards/{}", dashboard_ref),
            json!({
                "label": "Conflict Test Stale",
                "expected_revision": revision
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(stale_update.status(), StatusCode::CONFLICT);
    let stale_body: Value = stale_update.json().await?;
    let message = stale_body["error"]
        .as_str()
        .expect("error message should be present");
    assert!(
        message.contains("revision mismatch") && message.contains(&revision.to_string()),
        "expected explicit revision conflict message, got: {message}"
    );

    Ok(())
}

#[tokio::test]
async fn dashboard_default_home_assignment_clears_previous_default_in_scope() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "dashboard_default_home",
        json!([
            {"resource": "dashboards", "actions": ["read", "create", "update", "delete"]}
        ]),
    )
    .await?;

    let first_ref = format!("core.default_one_{}", uuid::Uuid::new_v4().simple());
    let second_ref = format!("core.default_two_{}", uuid::Uuid::new_v4().simple());
    let first_create = ctx
        .post(
            "/api/v1/dashboards",
            json!({
                "ref": first_ref,
                "label": "Default One",
                "scope_type": "global",
                "visibility": "public",
                "is_default_home": true,
                "spec_version": 1,
                "spec": dashboard_acceptance_fixtures::dashboard_spec(
                    &[("queue_source", "queue_backlog")],
                    &[("queue_card", "queue_source")],
                    None
                ),
                "tags": ["default"]
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(first_create.status(), StatusCode::CREATED);

    let second_create = ctx
        .post(
            "/api/v1/dashboards",
            json!({
                "ref": second_ref,
                "label": "Default Two",
                "scope_type": "global",
                "visibility": "public",
                "is_default_home": true,
                "spec_version": 1,
                "spec": dashboard_acceptance_fixtures::dashboard_spec(
                    &[("queue_source", "queue_backlog")],
                    &[("queue_card", "queue_source")],
                    None
                ),
                "tags": ["default"]
            }),
            Some(&token),
        )
        .await?;
    assert_eq!(second_create.status(), StatusCode::CREATED);

    let first_dashboard = ctx
        .get(&format!("/api/v1/dashboards/{}", first_ref), Some(&token))
        .await?;
    assert_eq!(first_dashboard.status(), StatusCode::OK);
    let first_body: Value = first_dashboard.json().await?;
    assert_eq!(
        first_body["data"]["is_default_home"], false,
        "creating a new default-home dashboard must clear the prior default in scope"
    );

    let second_dashboard = ctx
        .get(&format!("/api/v1/dashboards/{}", second_ref), Some(&token))
        .await?;
    assert_eq!(second_dashboard.status(), StatusCode::OK);
    let second_body: Value = second_dashboard.json().await?;
    assert_eq!(second_body["data"]["is_default_home"], true);

    Ok(())
}

#[path = "../../../tests/sqlx-session/src/relay.rs"]
mod transaction_relay;

#[tokio::test]
async fn cancelled_dashboard_begin_cannot_contaminate_later_api_requests() -> Result<()> {
    use std::sync::Arc;
    use std::time::Duration as StdDuration;
    let mut ctx = TestContext::new().await?;
    let token = register_user_with_grants(
        &ctx,
        "cancelled_dashboard",
        json!([
            {"resource":"dashboards","actions":["read","create"]},
            {"resource":"events","actions":["read"]}
        ]),
    )
    .await?;
    let spec = dashboard_acceptance_fixtures::dashboard_spec(
        &[("events", "event_count")],
        &[("events_card", "events")],
        None,
    );
    create_dashboard(
        &ctx,
        "test.cancelled_reader",
        "Cancellation probe",
        spec.clone(),
    )
    .await?;
    let search_path = format!("{},public", ctx.schema);
    let options = ctx
        .pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", search_path.as_str())])
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let (port, seen, release, relay) = transaction_relay::relay(
        format!("{}:{}", options.get_host(), options.get_port()),
        b'T',
        1,
    )
    .await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone().host("127.0.0.1").port(port))
        .await?;
    let mut state = (*ctx.state).clone();
    state.db = pool.clone();
    ctx.state = Arc::new(state);
    ctx.app = attune_api::server::Server::new(ctx.state.clone()).router();
    {
        let request = ctx.post("/api/v1/dashboards/test.cancelled_reader/data",
            json!({"include_meta":true,"time_range":{"start":(Utc::now()-Duration::hours(2)).to_rfc3339(),"end":Utc::now().to_rfc3339()}}), Some(&token));
        tokio::pin!(request);
        tokio::select! {
            _ = seen => (),
            result = &mut request => panic!("dashboard completed before BEGIN gate: {:?}", result.map(|response| response.status())),
            _ = tokio::time::sleep(StdDuration::from_secs(15)) => panic!("dashboard BEGIN deadline"),
        }
    }
    pool.set_connect_options(options);
    release.send(()).unwrap();
    let response = ctx.get("/auth/me", Some(&token)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = ctx
        .post(
            "/api/v1/dashboards",
            json!({
                "ref":"test.after_cancellation", "label":"Independent committed write",
                "scope_type":"global", "spec":spec,
            }),
            Some(&token),
        )
        .await?;
    let status = response.status();
    let body: Value = response.json().await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let committed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dashboard WHERE ref='test.after_cancellation'")
            .fetch_one(&ctx.pool)
            .await?;
    assert_eq!(
        committed, 1,
        "later HTTP write must be visible to an independent pool"
    );
    pool.close().await;
    tokio::time::timeout(StdDuration::from_secs(10), relay).await??;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn dashboard_launcher_persists_inputs_and_uses_normal_execution_authority() -> Result<()> {
    use attune_common::audit::{
        event_type::execution::DASHBOARD_LAUNCH_ADMITTED, AuditEventFilters, AuditRepository,
    };
    use attune_common::repositories::{
        action::{ActionRepository, UpdateActionInput},
        component_lifecycle::PackProjectionIds,
    };
    let ctx = TestContext::new().await?;
    let pack = create_test_pack(&ctx.pool, "launcher_test").await?;
    let action_ref = "launcher_test.refresh";
    let action = create_test_action(&ctx.pool, pack.id, &pack.r#ref, action_ref).await?;
    let action = ActionRepository::update(
        &ctx.pool,
        action.id,
        UpdateActionInput {
            param_schema: Some(json!({
                "sandbox_name": {"type": "string", "required": true, "minLength": 1},
                "sandbox_type": {"type": "string", "enum": ["Developer", "Full"]},
                "auto_activate": {"type": "boolean", "default": false},
                "org_credential_key": {"type": "string", "required": true},
                "settings": {"type": "object", "required": ["region"], "properties": {
                    "region": {"type": "string", "default": "us"}
                }},
                "credentials": {"type": "object", "properties": {
                    "token": {"type": "string", "secret": true}
                }}
            })),
            ..Default::default()
        },
    )
    .await?;
    let private_ref = "launcher_test.private";
    let private = create_test_action(&ctx.pool, pack.id, &pack.r#ref, private_ref).await?;
    ActionRepository::update(
        &ctx.pool,
        private.id,
        UpdateActionInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    helpers::activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            actions: vec![action.id],
            ..Default::default()
        },
    )
    .await?;

    let author = register_user_with_grants(
        &ctx,
        "launcher_author",
        json!([
            {"resource": "dashboards", "actions": ["read", "create", "update"]},
            {"resource": "actions", "actions": ["execute"], "constraints": {"refs": [action_ref]}},
            {"resource": "queue_items", "actions": ["read"]}
        ]),
    )
    .await?;
    let reader = register_user_with_grants(
        &ctx,
        "launcher_reader",
        json!([
            {"resource": "dashboards", "actions": ["read", "update"]},
            {"resource": "queue_items", "actions": ["read"]}
        ]),
    )
    .await?;

    let schema = ctx
        .get(
            &format!("/api/v1/dashboards/action-schema/{action_ref}"),
            Some(&author),
        )
        .await?;
    assert_eq!(schema.status(), StatusCode::OK);
    let schema: Value = schema.json().await?;
    assert_eq!(schema["data"]["secret_inputs"], json!(["credentials"]));
    assert_eq!(schema["data"]["defaults"]["auto_activate"], false);

    let mut spec = dashboard_acceptance_fixtures::dashboard_spec(
        &[("queue_source", "queue_backlog")],
        &[("queue_card", "queue_source")],
        None,
    );
    spec["cards"].as_array_mut().unwrap().push(json!({
        "id": "refresh",
        "title": "Refresh sandbox",
        "position": {
            "lg": {"x": 6, "y": 0, "w": 6, "h": 6},
            "sm": {"x": 0, "y": 4, "w": 4, "h": 6}
        },
        "launcher": {
            "action_ref": action_ref,
            "layout": "inline",
            "confirm": true,
            "inputs": {
                "sandbox_name": {"mode": "primary", "value": "uat"},
                "sandbox_type": {"mode": "advanced", "value": "Developer"},
                "auto_activate": {"mode": "advanced", "value": false},
                "org_credential_key": {"mode": "fixed", "value": "salesforce.ops"},
                "settings": {"mode": "advanced", "value": {}}
            }
        }
    }));
    let create = |spec: &Value| {
        json!({
            "ref": "launcher_test.dashboard",
            "label": "Launchers",
            "scope_type": "global",
            "visibility": "public",
            "spec_version": 1,
            "spec": spec
        })
    };
    let mut unsafe_spec = spec.clone();
    unsafe_spec["cards"][1]["launcher"]["inputs"]["credentials"] =
        json!({"mode": "fixed", "value": {"token": "do-not-persist"}});
    let rejected = ctx
        .post("/api/v1/dashboards", create(&unsafe_spec), Some(&author))
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!rejected.text().await?.contains("do-not-persist"));

    for reference in [private_ref, "launcher_test.missing"] {
        let mut candidate = spec.clone();
        candidate["cards"][1]["launcher"]["action_ref"] = json!(reference);
        let rejected = ctx
            .post("/api/v1/dashboards", create(&candidate), Some(&author))
            .await?;
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = rejected.json().await?;
        assert_eq!(body["error"], "Launcher action is unavailable");
    }

    let mut empty_card_id = spec.clone();
    empty_card_id["cards"][1]["id"] = json!("");
    let rejected = ctx
        .post("/api/v1/dashboards", create(&empty_card_id), Some(&author))
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let saved = ctx
        .post("/api/v1/dashboards", create(&spec), Some(&author))
        .await?;
    let status = saved.status();
    let saved: Value = saved.json().await?;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(
        saved["data"]["spec"]["cards"][1]["launcher"],
        spec["cards"][1]["launcher"]
    );
    let dashboard_path = "/api/v1/dashboards/launcher_test.dashboard";
    let data = ctx
        .post(
            &format!("{dashboard_path}/data"),
            json!({"card_ids": ["queue_card", "refresh"]}),
            Some(&author),
        )
        .await?;
    assert_eq!(data.status(), StatusCode::OK);
    let data: Value = data.json().await?;
    assert_eq!(data["sources"].as_array().unwrap().len(), 1);
    assert_eq!(data["sources"][0]["source_id"], "queue_source");

    let execute_path = format!("{dashboard_path}/cards/refresh/execute");
    let launch = |parameters: Value| {
        json!({
            "dashboard_id": saved["data"]["id"],
            "expected_revision": saved["data"]["revision"],
            "parameters": parameters
        })
    };
    let denied = ctx
        .post(&execute_path, launch(json!({})), Some(&reader))
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    for parameters in [
        json!({"org_credential_key": "salesforce.other"}),
        json!({"unlisted": "unexpected"}),
    ] {
        let denied = ctx
            .post(&execute_path, launch(parameters), Some(&author))
            .await?;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    }

    let started = ctx
        .post(
            &execute_path,
            launch(json!({"sandbox_name": "qa", "sandbox_type": "Full"})),
            Some(&author),
        )
        .await?;
    let status = started.status();
    let started: Value = started.json().await?;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["data"]["action_ref"], action_ref);
    assert_eq!(
        started["message"],
        "Queue dispatch is unconfirmed. Check the execution status before trying again."
    );
    assert_eq!(
        started["data"]["config"],
        json!({
            "sandbox_name": "qa",
            "sandbox_type": "Full",
            "auto_activate": false,
            "org_credential_key": "salesforce.ops",
            "settings": {"region": "us"}
        })
    );
    let events = AuditRepository::search(
        &ctx.pool,
        &AuditEventFilters {
            event_type: Some(DASHBOARD_LAUNCH_ADMITTED.into()),
            resource_id: started["data"]["id"].as_i64(),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].details.as_ref().unwrap()["dashboard"],
        json!({
            "id": saved["data"]["id"],
            "revision": saved["data"]["revision"],
            "card_id": "refresh",
        })
    );

    let managed_dashboard = DashboardRepository::create(
        &ctx.pool,
        CreateDashboardInput {
            r#ref: "launcher_test.managed".into(),
            scope_type: DashboardScopeType::Pack,
            scope_ref: pack.r#ref.clone(),
            pack: Some(pack.id),
            owner_identity: None,
            visibility: DashboardVisibility::Public,
            is_adhoc: false,
            label: "Managed launchers".into(),
            description: None,
            enabled: true,
            is_default_home: false,
            spec_version: 1,
            spec: spec.clone(),
            tags: vec![],
            created_by: None,
        },
    )
    .await?;
    let pack_reader = register_user_with_scoped_grants(
        &ctx,
        "launcher_pack_reader",
        json!([
            {"resource": "dashboards", "actions": ["read"], "scope": "pack"},
            {"resource": "actions", "actions": ["execute"], "scope": "pack", "constraints": {"refs": [action_ref]}}
        ]),
        Some(&pack),
    )
    .await?;
    let managed_path = "/api/v1/dashboards/launcher_test.managed";
    let response = ctx.get(managed_path, Some(&pack_reader)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = ctx
        .post(
            &format!("{managed_path}/cards/refresh/execute"),
            json!({
                "dashboard_id": managed_dashboard.id,
                "expected_revision": managed_dashboard.revision,
                "parameters": {}
            }),
            Some(&pack_reader),
        )
        .await?;
    let status = response.status();
    assert_eq!(status, StatusCode::CREATED, "{}", response.text().await?);
    let denied = ctx
        .post(&execute_path, launch(json!({})), Some(&pack_reader))
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let mut updated_spec = spec;
    updated_spec["cards"][1]["launcher"]["inputs"]["sandbox_name"]["value"] = json!("qa2");
    let updated = ctx
        .put(
            dashboard_path,
            json!({"expected_revision": saved["data"]["revision"], "spec": updated_spec}),
            Some(&author),
        )
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated: Value = updated.json().await?;
    let stale = ctx
        .post(&execute_path, launch(json!({})), Some(&author))
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);

    ActionRepository::update(
        &ctx.pool,
        action.id,
        UpdateActionInput {
            reference_visibility: Some(ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    let mut report_edit = updated["data"]["spec"].clone();
    report_edit["cards"][0]["title"] = json!("Renamed report");
    let preview = ctx
        .post(
            "/api/v1/dashboards/preview",
            json!({
                "dashboard": create(&report_edit),
                "data_request": {"card_ids": ["queue_card"]}
            }),
            Some(&reader),
        )
        .await?;
    let status = preview.status();
    let preview: Value = preview.json().await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["sources"][0]["source_id"], "queue_source");
    let report_update = ctx
        .put(
            dashboard_path,
            json!({"expected_revision": updated["data"]["revision"], "spec": report_edit}),
            Some(&reader),
        )
        .await?;
    let status = report_update.status();
    let report_update: Value = report_update.json().await?;
    assert_eq!(status, StatusCode::OK, "{report_update}");
    assert_eq!(
        report_update["data"]["spec"]["cards"][0]["title"],
        "Renamed report"
    );

    let mut launcher_edit = report_edit;
    launcher_edit["cards"][1]["launcher"]["inputs"]["sandbox_name"]["value"] = json!("qa3");
    let rejected = ctx
        .put(
            dashboard_path,
            json!({"expected_revision": report_update["data"]["revision"], "spec": launcher_edit}),
            Some(&reader),
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let disabled = ctx
        .put(
            dashboard_path,
            json!({
                "expected_revision": report_update["data"]["revision"],
                "enabled": false,
                "spec": report_update["data"]["spec"]
            }),
            Some(&author),
        )
        .await?;
    assert_eq!(disabled.status(), StatusCode::OK);
    let disabled: Value = disabled.json().await?;
    assert_eq!(disabled["data"]["enabled"], false);
    let reenable = ctx
        .put(
            dashboard_path,
            json!({"expected_revision": disabled["data"]["revision"], "enabled": true}),
            Some(&author),
        )
        .await?;
    assert_eq!(reenable.status(), StatusCode::UNPROCESSABLE_ENTITY);
    ctx.cleanup().await?;
    Ok(())
}
