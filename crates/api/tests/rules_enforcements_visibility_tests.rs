//! Row-level visibility tests for the rules and enforcements read APIs.
//!
//! These verify the private-scoped rule model and rule-derived authoritative
//! enforcement model described in `docs/permissions/permissions-high-level.md`.

use axum::http::StatusCode;
use helpers::*;
use serde_json::json;

use attune_common::{
    models::enums::{EnforcementCondition, EnforcementStatus},
    repositories::{
        event::{CreateEnforcementInput, CreateEventInput, EnforcementRepository, EventRepository},
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        pack::PackRepository,
        rule::{CreateRuleInput, RuleRepository},
        Create, FindByRef,
    },
};

mod helpers;

async fn register_scoped_user(
    ctx: &TestContext,
    login: &str,
    grants: serde_json::Value,
) -> Result<String> {
    let response = ctx
        .post(
            "/auth/register",
            json!({
                "login": login,
                "password": "TestPassword123!",
                "display_name": format!("Scoped User {}", login),
            }),
            None,
        )
        .await?;

    assert!(
        response.status() == StatusCode::OK || response.status() == StatusCode::CREATED,
        "expected 200/201 from /auth/register, got {}",
        response.status()
    );
    let body: serde_json::Value = response.json().await?;
    let token = body["data"]["access_token"]
        .as_str()
        .expect("missing access token")
        .to_string();

    if !grants.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        let identity = IdentityRepository::find_by_login(&ctx.pool, login)
            .await?
            .expect("registered identity should exist");

        let permset = PermissionSetRepository::create(
            &ctx.pool,
            CreatePermissionSetInput {
                r#ref: format!("test.scoped_{}", uuid::Uuid::new_v4().simple()),
                pack: None,
                pack_ref: None,
                label: Some("Scoped Test Permission Set".to_string()),
                description: Some("Scoped test grants".to_string()),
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

        attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
        attune_api::authz::AuthorizationService::invalidate_permission_set_caches().await;
    }

    Ok(token)
}

struct RuleFixture {
    id: i64,
    r#ref: String,
    action_ref: String,
    trigger_ref: String,
}

async fn seed_rule(ctx: &TestContext, pack_ref: &str, rule_name: &str) -> Result<RuleFixture> {
    let pack = match PackRepository::find_by_ref(&ctx.pool, pack_ref).await? {
        Some(pack) => pack,
        None => create_test_pack(&ctx.pool, pack_ref).await?,
    };
    let action_ref = format!("{pack_ref}.{rule_name}_act");
    let trigger_ref = format!("{pack_ref}.{rule_name}_trg");
    let action = create_test_action(&ctx.pool, pack.id, &pack.r#ref, &action_ref).await?;
    let trigger = create_test_trigger(&ctx.pool, pack.id, &trigger_ref).await?;

    let rule_ref = format!("{pack_ref}.{rule_name}");
    let rule = RuleRepository::create(
        &ctx.pool,
        CreateRuleInput {
            r#ref: rule_ref.clone(),
            pack: pack.id,
            pack_ref: pack.r#ref.clone(),
            label: "Test Rule".to_string(),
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

    Ok(RuleFixture {
        id: rule.id,
        r#ref: rule.r#ref,
        action_ref: rule.action_ref,
        trigger_ref: rule.trigger_ref,
    })
}

async fn seed_enforcement(ctx: &TestContext, rule: &RuleFixture) -> Result<i64> {
    let enforcement = EnforcementRepository::create(
        &ctx.pool,
        CreateEnforcementInput {
            rule: Some(rule.id),
            rule_ref: rule.r#ref.clone(),
            trigger_ref: rule.trigger_ref.clone(),
            config: None,
            event: None,
            status: EnforcementStatus::Created,
            payload: json!({}),
            condition: EnforcementCondition::All,
            conditions: json!([]),
        },
    )
    .await?;
    Ok(enforcement.id)
}

async fn list_rule_refs(ctx: &TestContext, path: &str, token: &str) -> Result<Vec<String>> {
    let response = ctx.get(path, Some(token)).await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {path} should be 200"
    );
    let body: serde_json::Value = response.json().await?;
    Ok(body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["ref"].as_str().unwrap_or_default().to_string())
        .collect())
}

#[tokio::test]
async fn test_rules_hidden_without_read_grant() {
    let ctx = TestContext::new().await.unwrap();
    let rule = seed_rule(&ctx, "packa", "rule_one").await.unwrap();

    let token = register_scoped_user(&ctx, "no_grants_user", json!([]))
        .await
        .unwrap();

    let refs = list_rule_refs(&ctx, "/api/v1/rules", &token).await.unwrap();
    assert!(
        refs.is_empty(),
        "user with no rules:read grant must see no rules, saw {refs:?}"
    );

    // Enabled + per-pack + per-trigger + per-action endpoints all deny too.
    for path in [
        "/api/v1/rules/enabled".to_string(),
        "/api/v1/packs/packa/rules".to_string(),
        format!("/api/v1/triggers/{}/rules", rule.trigger_ref),
        format!("/api/v1/actions/{}/rules", rule.action_ref),
    ] {
        let refs = list_rule_refs(&ctx, &path, &token).await.unwrap();
        assert!(refs.is_empty(), "{path} must be empty, saw {refs:?}");
    }

    // Single-rule get must not leak existence.
    let response = ctx
        .get("/api/v1/rules/packa.rule_one", Some(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_global_rules_read_returns_all() {
    let ctx = TestContext::new().await.unwrap();
    seed_rule(&ctx, "packa", "rule_one").await.unwrap();
    seed_rule(&ctx, "packb", "rule_two").await.unwrap();

    let token = register_scoped_user(
        &ctx,
        "global_rules_user",
        json!([{ "resource": "rules", "actions": ["read"] }]),
    )
    .await
    .unwrap();

    let mut refs = list_rule_refs(&ctx, "/api/v1/rules", &token).await.unwrap();
    refs.sort();
    assert_eq!(refs, vec!["packa.rule_one", "packb.rule_two"]);

    let response = ctx
        .get("/api/v1/rules/packa.rule_one", Some(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_pack_scoped_rules_read_filters_rows() {
    let ctx = TestContext::new().await.unwrap();
    seed_rule(&ctx, "packa", "rule_one").await.unwrap();
    seed_rule(&ctx, "packb", "rule_two").await.unwrap();

    let token = register_scoped_user(
        &ctx,
        "pack_scoped_user",
        json!([{
            "resource": "rules",
            "actions": ["read"],
            "constraints": { "pack_refs": ["packa"] }
        }]),
    )
    .await
    .unwrap();

    let refs = list_rule_refs(&ctx, "/api/v1/rules", &token).await.unwrap();
    assert_eq!(refs, vec!["packa.rule_one"]);

    // Allowed pack rule is readable; other pack's rule is hidden as 404.
    assert_eq!(
        ctx.get("/api/v1/rules/packa.rule_one", Some(&token))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get("/api/v1/rules/packb.rule_two", Some(&token))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_specific_rule_read_filters_rows() {
    let ctx = TestContext::new().await.unwrap();
    seed_rule(&ctx, "packa", "rule_one").await.unwrap();
    seed_rule(&ctx, "packa", "rule_two").await.unwrap();

    let token = register_scoped_user(
        &ctx,
        "specific_rule_user",
        json!([{
            "resource": "rules",
            "actions": ["read"],
            "constraints": { "refs": ["packa.rule_one"] }
        }]),
    )
    .await
    .unwrap();

    let refs = list_rule_refs(&ctx, "/api/v1/rules", &token).await.unwrap();
    assert_eq!(refs, vec!["packa.rule_one"]);
    assert_eq!(
        ctx.get("/api/v1/rules/packa.rule_two", Some(&token))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_enforcements_require_readable_rule() {
    let ctx = TestContext::new().await.unwrap();
    let rule_a = seed_rule(&ctx, "packa", "rule_one").await.unwrap();
    let rule_b = seed_rule(&ctx, "packb", "rule_two").await.unwrap();
    seed_enforcement(&ctx, &rule_a).await.unwrap();
    seed_enforcement(&ctx, &rule_b).await.unwrap();

    // No rule read grant => rule-derived visibility denies all enforcements.
    let no_grant = register_scoped_user(&ctx, "enf_no_grant", json!([]))
        .await
        .unwrap();
    let response = ctx
        .get("/api/v1/enforcements", Some(&no_grant))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["items"].as_array().unwrap().is_empty(),
        "enforcements must be hidden without readable rule, saw {body}"
    );

    // Pack-scoped rule read => only enforcements for that rule.
    let pack_scoped = register_scoped_user(
        &ctx,
        "enf_pack_scoped",
        json!([{
            "resource": "rules",
            "actions": ["read"],
            "constraints": { "pack_refs": ["packa"] }
        }]),
    )
    .await
    .unwrap();
    let body: serde_json::Value = ctx
        .get("/api/v1/enforcements", Some(&pack_scoped))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rule_refs: Vec<String> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["rule_ref"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(rule_refs, vec!["packa.rule_one"]);
}

#[tokio::test]
async fn test_global_enforcement_read_returns_all() {
    let ctx = TestContext::new().await.unwrap();
    let rule_a = seed_rule(&ctx, "packa", "rule_one").await.unwrap();
    let rule_b = seed_rule(&ctx, "packb", "rule_two").await.unwrap();
    seed_enforcement(&ctx, &rule_a).await.unwrap();
    seed_enforcement(&ctx, &rule_b).await.unwrap();

    let token = register_scoped_user(
        &ctx,
        "global_enf_user",
        json!([{ "resource": "enforcements", "actions": ["read"] }]),
    )
    .await
    .unwrap();

    let body: serde_json::Value = ctx
        .get("/api/v1/enforcements", Some(&token))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut rule_refs: Vec<String> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["rule_ref"].as_str().unwrap_or_default().to_string())
        .collect();
    rule_refs.sort();
    assert_eq!(rule_refs, vec!["packa.rule_one", "packb.rule_two"]);
}

#[tokio::test]
async fn event_read_and_decrypt_apply_their_own_scope() -> Result<()> {
    let ctx = TestContext::new().await?;
    let pack = create_test_pack(&ctx.pool, "event_scope").await?;
    let trigger = create_test_trigger(&ctx.pool, pack.id, "event_scope.public_trigger").await?;
    let input = CreateEventInput {
        trigger: Some(trigger.id),
        trigger_ref: trigger.r#ref.clone(),
        config: None,
        payload: Some(json!({"message": "fixture"})),
        trace_tag: None,
        source: None,
        source_ref: None,
        rule: None,
        rule_ref: None,
    };
    let visible = EventRepository::create(&ctx.pool, input.clone()).await?;
    let hidden = EventRepository::create(&ctx.pool, input.clone()).await?;
    let other_trigger =
        create_test_trigger(&ctx.pool, pack.id, "event_scope.other_trigger").await?;
    let mismatched_ref = EventRepository::create(
        &ctx.pool,
        CreateEventInput {
            trigger: Some(other_trigger.id),
            trigger_ref: other_trigger.r#ref,
            ..input
        },
    )
    .await?;
    let read = json!({"resource": "events", "actions": ["read"], "constraints": {
        "ids": [visible.id, mismatched_ref.id], "refs": [trigger.r#ref], "pack_refs": [trigger.pack_ref]
    }});
    let decrypt = json!({"resource": "events", "actions": ["decrypt"], "constraints": {
        "ids": [visible.id]
    }});
    let token = register_scoped_user(&ctx, "event_scope_public", json!([read, decrypt])).await?;
    let visible_path = format!("/api/v1/events/{}", visible.id);
    let hidden_path = format!("/api/v1/events/{}", hidden.id);
    let decrypt_path = format!("{visible_path}?include_secret_values=true");
    assert_eq!(
        ctx.get(&visible_path, Some(&token)).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(&hidden_path, Some(&token)).await?.status(),
        StatusCode::FORBIDDEN
    );
    let mismatched_path = format!("/api/v1/events/{}", mismatched_ref.id);
    assert_eq!(
        ctx.get(&mismatched_path, Some(&token)).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ctx.get(&decrypt_path, Some(&token)).await?.status(),
        StatusCode::FORBIDDEN
    );

    let body: serde_json::Value = ctx
        .get("/api/v1/events?include_total=true&per_page=1", Some(&token))
        .await?
        .json()
        .await?;
    assert_eq!(body["pagination"]["total_items"], 1);
    assert_eq!(body["pagination"]["has_next"], false);
    assert_eq!(body["items"][0]["id"], visible.id);

    let trigger_grant = json!({"resource": "triggers", "actions": ["read"], "constraints": {
        "refs": [trigger.r#ref]
    }});
    let wrong_target = register_scoped_user(
        &ctx,
        "event_scope_wrong_decrypt",
        json!([read, trigger_grant, {
            "resource": "events", "actions": ["decrypt"], "constraints": {"ids": [hidden.id]}
        }]),
    )
    .await?;
    assert_eq!(
        ctx.get(&decrypt_path, Some(&wrong_target)).await?.status(),
        StatusCode::FORBIDDEN
    );
    let permitted = register_scoped_user(
        &ctx,
        "event_scope_matching_decrypt",
        json!([read, trigger_grant, decrypt]),
    )
    .await?;
    assert_eq!(
        ctx.get(&decrypt_path, Some(&permitted)).await?.status(),
        StatusCode::OK
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn enforcement_decrypt_checks_its_own_selector() -> Result<()> {
    let ctx = TestContext::new().await?;
    let rule = seed_rule(&ctx, "enforcement_scope", "rule").await?;
    let readable = seed_enforcement(&ctx, &rule).await?;
    let other = seed_enforcement(&ctx, &rule).await?;
    let token = register_scoped_user(
        &ctx,
        "enforcement_scope_reader",
        json!([
            {"resource": "rules", "actions": ["read"], "constraints": {"ids": [rule.id]}},
            {"resource": "enforcements", "actions": ["read"], "constraints": {"ids": [readable]}},
            {"resource": "enforcements", "actions": ["decrypt"], "constraints": {"ids": [other]}}
        ]),
    )
    .await?;
    let readable_path = format!("/api/v1/enforcements/{readable}");
    assert_eq!(
        ctx.get(&readable_path, Some(&token)).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        ctx.get(
            &format!("{readable_path}?include_secret_values=true"),
            Some(&token)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn sensor_rule_lists_keep_generation_members_and_project_trigger_configuration() -> Result<()>
{
    use attune_common::{
        auth::jwt::{generate_sensor_token, generate_sensor_token_with_workload_fence},
        models::enums::{WorkerStatus, WorkerType},
        repositories::{
            component_lifecycle::PackProjectionIds,
            identity::CreateIdentityInput,
            key::{CreateKeyInput, KeyRepository},
            runtime::{CreateRuntimeInput, CreateWorkerInput, RuntimeRepository, WorkerRepository},
            sensor_schema::SensorSchemaRepository,
            sensor_workload::{
                AcquireSensorWorkloadInput, AcquireSensorWorkloadOutcome, SensorWorkloadRepository,
            },
            trigger::{CreateSensorInput, CreateTriggerInput, SensorRepository, TriggerRepository},
        },
    };

    let ctx = TestContext::new().await?;
    let pack = create_test_pack(&ctx.pool, "sensor_rule_scope").await?;
    let encryption_key = ctx.state.config.security.encryption_key.as_deref().unwrap();
    let input_grants = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "test.sensor_rule_list_inputs".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([{"resource":"keys","actions":["read","decrypt"],
                "constraints":{"refs":["system.sensor_rule_list_input"]}}]),
        },
    )
    .await?;
    KeyRepository::create_encrypted_in_pool(
        &ctx.pool,
        CreateKeyInput {
            local_ref: "sensor_rule_list_input".into(),
            owner_type: attune_common::models::OwnerType::System,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: "Rule-list fixture".into(),
            encrypted: true,
            encryption_key_hash: None,
            value: json!("fixture rule input"),
        },
        encryption_key,
    )
    .await?;
    let runtime = RuntimeRepository::create(
        &ctx.pool,
        CreateRuntimeInput {
            r#ref: "sensor_rule_scope.runtime".into(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            name: "Sensor runtime".into(),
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
            r#ref: "sensor_rule_scope.sensor".into(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: "Sensor".into(),
            description: None,
            entrypoint: "sensor.py".into(),
            runtime: runtime.id,
            runtime_ref: runtime.r#ref.clone(),
            runtime_version_constraint: None,
            enabled: true,
            param_schema: None,
            config: Some(json!({"input_permission_set_refs":[input_grants.r#ref]})),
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
    let trigger = TriggerRepository::create(
        &ctx.pool,
        CreateTriggerInput {
            r#ref: "sensor_rule_scope.trigger".into(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: "Trigger".into(),
            description: None,
            enabled: true,
            param_schema: Some(json!({
                "interval": {"type": "integer", "default": 30},
                "credential": {"type": "string", "secret": true},
            })),
            event_config_schema: None,
            out_schema: None,
            sensor: Some(sensor.id),
            sensor_ref: Some(sensor.r#ref.clone()),
            is_adhoc: false,
            reference_visibility: Default::default(),
            reference_allowed_pack_refs: vec![],
        },
    )
    .await?;
    let other_trigger =
        create_test_trigger(&ctx.pool, pack.id, "sensor_rule_scope.other_trigger").await?;
    let action =
        create_test_action(&ctx.pool, pack.id, &pack.r#ref, "sensor_rule_scope.run").await?;
    activate_test_pack_release_with_projections(
        &ctx.pool,
        &pack,
        &PackProjectionIds {
            runtimes: vec![runtime.id],
            sensors: vec![sensor.id],
            triggers: vec![trigger.id],
            ..Default::default()
        },
    )
    .await?;
    let worker = WorkerRepository::create(
        &ctx.pool,
        CreateWorkerInput {
            name: "sensor-rule-list-worker".into(),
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
    let lease = match SensorWorkloadRepository::acquire_or_renew(
        &ctx.pool,
        AcquireSensorWorkloadInput {
            sensor_id: sensor.id,
            worker_id: worker.id,
            worker_instance: uuid::Uuid::new_v4(),
            lease_seconds: 300,
        },
    )
    .await?
    {
        AcquireSensorWorkloadOutcome::Acquired(lease) => lease,
        other => panic!("expected a sensor workload lease, got {other:?}"),
    };
    let owned = SensorWorkloadRepository::begin_process(&ctx.pool, lease)
        .await?
        .expect("owned workload");
    let mut tx = ctx.pool.begin().await?;
    SensorSchemaRepository::admit(
        &mut tx,
        &owned,
        ctx.state.config.security.encryption_key.as_deref(),
    )
    .await?;
    tx.commit().await?;

    let mut rules = Vec::new();
    for suffix in ["a", "b", "detached"] {
        rules.push(
            RuleRepository::create(
                &ctx.pool,
                CreateRuleInput {
                    r#ref: format!("sensor_rule_scope.{suffix}"),
                    pack: pack.id,
                    pack_ref: pack.r#ref.clone(),
                    label: "Rule".into(),
                    description: Some("Action description".into()),
                    action: action.id,
                    action_ref: action.r#ref.clone(),
                    trigger: trigger.id,
                    trigger_ref: trigger.r#ref.clone(),
                    conditions: json!({}),
                    action_params: json!({"message": "action input"}),
                    trigger_params: json!({}),
                    trace_tag_template: Some("fixture-trace".into()),
                    permission_set_refs: None,
                    enabled: true,
                    is_adhoc: false,
                    owner_identity: None,
                },
            )
            .await?,
        );
    }
    sqlx::query("UPDATE rule SET trigger = NULL WHERE id = $1")
        .bind(rules[2].id)
        .execute(&ctx.pool)
        .await?;

    let identity = IdentityRepository::create(
        &ctx.pool,
        CreateIdentityInput {
            login: format!("sensor:{}", sensor.r#ref),
            display_name: None,
            password_hash: None,
            attributes: json!({}),
        },
    )
    .await?;
    let allowed_triggers = vec![trigger.r#ref.clone(), other_trigger.r#ref.clone()];
    let token = generate_sensor_token_with_workload_fence(
        identity.id,
        &sensor.r#ref,
        allowed_triggers.clone(),
        owned.fence(),
        &ctx.state.jwt_config,
        Some(600),
    )?;
    let unfenced = generate_sensor_token(
        identity.id,
        &sensor.r#ref,
        allowed_triggers,
        &ctx.state.jwt_config,
        Some(600),
    )?;
    let paths = [
        format!("/api/v1/rules?trigger_ref={}&page_size=1", trigger.r#ref),
        format!("/api/v1/triggers/{}/rules?page_size=1", trigger.r#ref),
    ];
    for path in &paths {
        assert_eq!(
            ctx.get(path, Some(&unfenced)).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        for (index, rule) in rules[..2].iter().enumerate() {
            let response = ctx
                .get(&format!("{path}&page={}", index + 1), Some(&token))
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value = response.json().await?;
            assert_eq!(body["pagination"]["total_items"], 2);
            assert_eq!(body["pagination"]["has_next"], index == 0);
            assert_eq!(body["items"][0]["id"], rule.id);
            assert_eq!(body["items"][0]["trigger_params"], json!({"interval": 30}));
            assert_eq!(body["items"][0]["action_params"], json!({}));
            assert!(body["items"][0]["trace_tag_template"].is_null());
        }
    }
    let (binding, _, _) =
        SensorSchemaRepository::find(&ctx.pool, owned.workload_id, owned.generation)
            .await?
            .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sensor_rule_config_delivery WHERE generation_binding = $1",
    )
    .bind(binding)
    .fetch_one(&ctx.pool)
    .await?;
    assert_eq!(
        count, 0,
        "public configurations do not spend the delivery budget"
    );
    sqlx::query("UPDATE rule SET trigger_params = $2 WHERE id = $1")
        .bind(rules[0].id)
        .bind(json!({"interval":"invalid"}))
        .execute(&ctx.pool)
        .await?;
    for path in &paths {
        let page = format!("{path}&page=1");
        let legacy = ctx.get(&page, Some(&token)).await?;
        assert_eq!(legacy.status(), StatusCode::CONFLICT);
        let response = ctx
            .get_with_headers(
                &page,
                Some(&token),
                axum::http::HeaderMap::from_iter([(
                    axum::http::HeaderName::from_static("x-attune-accept-partial-sensor-rules"),
                    axum::http::HeaderValue::from_static("true"),
                )]),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-attune-sensor-rule-delivery-unavailable"].to_str()?,
            rules[0].id.to_string(),
        );
        let body: serde_json::Value = response.json().await?;
        assert_eq!(body["pagination"]["total_items"], 2);
        assert_eq!(body["pagination"]["has_next"], true);
        assert_eq!(body["items"], json!([]));
        let body: serde_json::Value = ctx
            .get(&format!("{path}&page=2"), Some(&token))
            .await?
            .json()
            .await?;
        assert_eq!(body["items"][0]["id"], rules[1].id);
    }
    sqlx::query("UPDATE rule SET trigger_params = '{}'::jsonb WHERE id = $1")
        .bind(rules[0].id)
        .execute(&ctx.pool)
        .await?;

    // One candidate can spend a delivery slot and the other is invalid.
    sqlx::query("UPDATE rule SET trigger_params = $2 WHERE id = $1")
        .bind(rules[0].id)
        .bind(json!({"credential": "{{ keystore['system.sensor_rule_list_input'] }}"}))
        .execute(&ctx.pool)
        .await?;
    sqlx::query("UPDATE rule SET trigger_params = $2 WHERE id = $1")
        .bind(rules[1].id)
        .bind(json!({"interval": "invalid"}))
        .execute(&ctx.pool)
        .await?;
    let page = format!("/api/v1/rules?trigger_ref={}&page_size=2", trigger.r#ref);
    let rejected = ctx.get(&page, Some(&token)).await?;
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = rejected.json().await?;
    assert_eq!(body["items"], json!([]));
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sensor_rule_config_delivery WHERE generation_binding = $1",
    )
    .bind(binding)
    .fetch_one(&ctx.pool)
    .await?;
    assert_eq!(
        count, 0,
        "a rejected page must not spend any delivery slots"
    );
    let accepted = ctx
        .get_with_headers(
            &page,
            Some(&token),
            axum::http::HeaderMap::from_iter([(
                axum::http::HeaderName::from_static("x-attune-accept-partial-sensor-rules"),
                axum::http::HeaderValue::from_static("true"),
            )]),
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let body: serde_json::Value = accepted.json().await?;
    assert_eq!(
        body["items"][0]["trigger_params"]["credential"],
        "fixture rule input"
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sensor_rule_config_delivery WHERE generation_binding = $1",
    )
    .bind(binding)
    .fetch_one(&ctx.pool)
    .await?;
    assert_eq!(count, 1, "the accepted delivery must remain available");
    sqlx::query("UPDATE rule SET trigger_params = '{}'::jsonb WHERE id = ANY($1)")
        .bind([rules[0].id, rules[1].id].as_slice())
        .execute(&ctx.pool)
        .await?;

    for path in [
        format!("/api/v1/rules?trigger_ref={}", other_trigger.r#ref),
        format!("/api/v1/triggers/{}/rules", other_trigger.r#ref),
    ] {
        assert_eq!(
            ctx.get(&path, Some(&token)).await?.status(),
            StatusCode::FORBIDDEN
        );
    }

    let human = register_scoped_user(
        &ctx,
        "human_rule_list",
        json!([{"resource":"rules","actions":["read"]}]),
    )
    .await?;
    let body: serde_json::Value = ctx.get(&paths[0], Some(&human)).await?.json().await?;
    assert_eq!(
        body["items"][0]["action_params"],
        json!({"message": "action input"})
    );
    assert_eq!(body["items"][0]["trigger_params"], json!({}));
    assert_eq!(body["items"][0]["trace_tag_template"], "fixture-trace");
    assert!(SensorWorkloadRepository::release(&ctx.pool, owned.fence()).await?);
    for path in &paths {
        assert_eq!(
            ctx.get(path, Some(&token)).await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    ctx.cleanup().await?;
    Ok(())
}
