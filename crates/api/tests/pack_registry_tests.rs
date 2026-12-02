//! Integration tests for pack registry system
//!
//! This module tests:
//! - End-to-end pack installation from all sources (git, archive, local, registry)
//! - Dependency validation during installation
//! - Installation metadata tracking
//! - Checksum verification
//! - Error handling and edge cases

mod helpers;

#[path = "pack_registry_tests/source_header_races.rs"]
mod source_header_races;

#[cfg(unix)]
#[path = "pack_registry_tests/source_auth.rs"]
mod source_auth;

#[cfg(target_os = "linux")]
#[path = "pack_registry_tests/prepared_runtime_storage.rs"]
mod prepared_runtime_storage;

use attune_common::{
    auth::{
        hash_integration_token,
        jwt::{generate_token, generate_worker_token, validate_token, JwtConfig, TokenType},
    },
    blob_store::{body_from_file, BlobStore, FilesystemBlobStore, ObjectKey},
    config::{PackRepublishConfig, PackRepublishMode},
    models::{ManagementOrigin, Pack},
    pack_registry::calculate_directory_checksum,
    platform_catalog::ManagedComponentKind,
    repositories::{
        action::ActionRepository,
        identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput, IdentityRepository,
            PermissionAssignmentRepository, PermissionSetRepository,
        },
        pack::{CreatePackInput, PackRepository},
        pack_registry_index::{CreatePackRegistryIndexInput, PackRegistryIndexRepository},
        platform_catalog::PlatformCatalogRepository,
        runtime::{CreateRuntimeInput, RuntimeRepository},
        trigger::{CreateSensorInput, SensorRepository},
        Create, FindById, FindByRef, List, PackInstallRepository, PackReleaseRepository,
    },
};
use axum::http::StatusCode;
use futures::StreamExt;
use helpers::{Result, TestContext};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

use attune_api::pack_release_upgrade::upgrade_legacy_pack_releases;

/// Helper to create a test pack directory with pack.yaml
fn create_test_pack_dir(name: &str, version: &str) -> Result<TempDir> {
    let temp_dir = TempDir::new()?;
    let pack_yaml = format!(
        r#"
ref: {}
name: Test Pack {}
version: {}
description: Test pack for integration tests
author: Test Author
email: test@example.com
keywords:
  - test
  - integration
dependencies: []
python: "3.8"
actions:
  test_action:
    entry_point: test.py
    runner_type: python-script
"#,
        name, name, version
    );

    fs::write(temp_dir.path().join("pack.yaml"), pack_yaml)?;

    // Create a simple action file
    let action_content = r#"
#!/usr/bin/env python3
print("Test action executed")
"#;
    fs::write(temp_dir.path().join("test.py"), action_content)?;

    Ok(temp_dir)
}

fn write_candidate_test_entrypoint(pack_dir: &std::path::Path) -> Result<()> {
    fs::create_dir_all(pack_dir.join("tests"))?;
    fs::write(pack_dir.join("tests/run.sh"), "#!/bin/sh\nexit 0\n")?;
    Ok(())
}

async fn register_pack_role_user(ctx: &TestContext, permission_ref: &str) -> Result<(String, i64)> {
    let login = format!("pack_claim_{}", uuid::Uuid::new_v4().simple());
    let response = ctx.post("/auth/register", json!({
        "login": login, "password": "TestPassword123!", "display_name": "Pack namespace test",
    }), None).await?;
    assert!(response.status().is_success());
    let body: serde_json::Value = response.json().await?;
    let token = body["data"]["access_token"].as_str().unwrap().to_string();
    let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
        .await?
        .unwrap();
    let set = PermissionSetRepository::find_by_ref(&ctx.pool, permission_ref)
        .await?
        .unwrap();
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: set.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    Ok((token, identity.id))
}

async fn namespace_claim_test_context() -> Result<TestContext> {
    let ctx = TestContext::new().await?.with_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let identity = ctx.user.as_ref().unwrap().id;
    let admin = PermissionSetRepository::find_by_ref(&ctx.pool, "core.admin")
        .await?
        .unwrap();
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: admin.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    Ok(ctx)
}

#[tokio::test]
async fn owner_roles_use_current_membership_previous_deployment_policy_and_preserve_primary_owner(
) -> Result<()> {
    use attune_common::repositories::{
        identity::{CreateIdentityRoleAssignmentInput, IdentityRoleAssignmentRepository},
        Delete,
    };
    let ctx = namespace_claim_test_context().await?;
    let original_owner = ctx.user.as_ref().unwrap().id;
    let (member, member_id) = register_pack_role_user(&ctx, "core.editor").await?;
    let (outsider, outsider_id) = register_pack_role_user(&ctx, "core.editor").await?;
    let source = create_test_pack_dir("owner_roles_team", "1.0.0")?;
    let baseline = fs::read_to_string(source.path().join("pack.yaml"))?;
    fs::create_dir(source.path().join("actions"))?;
    fs::write(source.path().join("actions/run.yaml"), "ref: owner_roles_team.run\nlabel: Run\nrunner_type: shell\nentry_point: run.sh\nparameter_delivery: stdin\nparameter_format: json\noutput_format: text\nreference_visibility: private\ndefault_execution_permission_set_refs: []\n")?;
    fs::write(source.path().join("actions/run.sh"), "#!/bin/sh\nexit 0\n")?;
    let write_candidate = |version: &str, roles: Option<&[&str]>| -> Result<()> {
        let mut yaml = baseline.replace("version: 1.0.0", &format!("version: {version}"));
        if let Some(roles) = roles {
            yaml.push_str(&format!(
                "\nowner_roles: {}\n",
                serde_json::to_string(roles)?
            ));
        }
        fs::write(source.path().join("pack.yaml"), yaml)?;
        Ok(())
    };
    write_candidate("1.0.0", Some(&["platform-team", "platform-team"]))?;
    let request =
        || json!({"path": source.path().to_string_lossy(), "force": true, "skip_tests": true});
    let response = upload_registration_fixture(&ctx, request(), ctx.token()).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    assert!(
        IdentityRoleAssignmentRepository::find_by_identity(&ctx.pool, member_id)
            .await?
            .is_empty(),
        "a declaration must not assign roles"
    );
    let path = "/api/v1/packs/owner_roles_team";
    assert_eq!(
        ctx.put(path, json!({"label": "Not a member"}), Some(&member))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let membership = IdentityRoleAssignmentRepository::create(
        &ctx.pool,
        CreateIdentityRoleAssignmentInput {
            identity: member_id,
            role: "platform-team".into(),
            source: "test".into(),
            managed: false,
        },
    )
    .await?;
    let response = ctx
        .put(path, json!({"label": "Team configured"}), Some(&member))
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    IdentityRoleAssignmentRepository::delete(&ctx.pool, membership.id).await?;
    // No cache invalidation: ownership membership must be read authoritatively.
    assert_eq!(
        ctx.put(path, json!({"label": "Revoked"}), Some(&member))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    IdentityRoleAssignmentRepository::create(
        &ctx.pool,
        CreateIdentityRoleAssignmentInput {
            identity: member_id,
            role: "platform-team".into(),
            source: "test".into(),
            managed: false,
        },
    )
    .await?;

    let component = register_pack_index_user(
        &ctx,
        json!([
            {"resource":"actions","actions":["read","update"],"constraints":{"pack_owner":"self"}},
            {"resource":"packs","actions":["read"],"constraints":{"owner":"self"}}
        ]),
    )
    .await?;
    let jwt = JwtConfig {
        secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
        access_token_expiration: 300,
        refresh_token_expiration: 3600,
    };
    let component_id = validate_token(&component, &jwt)?.sub.parse::<i64>()?;
    let component_membership = IdentityRoleAssignmentRepository::create(
        &ctx.pool,
        CreateIdentityRoleAssignmentInput {
            identity: component_id,
            role: "platform-team".into(),
            source: "test".into(),
            managed: false,
        },
    )
    .await?;
    assert_eq!(
        ctx.get(path, Some(&component)).await?.status(),
        StatusCode::OK
    );
    let list: serde_json::Value = ctx
        .get("/api/v1/packs?q=owner_roles_team", Some(&component))
        .await?
        .json()
        .await?;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        ctx.get("/api/v1/actions/owner_roles_team.run", Some(&component))
            .await?
            .status(),
        StatusCode::OK
    );
    let response = ctx
        .put(
            "/api/v1/actions/owner_roles_team.run",
            json!({"label":"Team action"}),
            Some(&component),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    let sets = PermissionSetRepository::find_by_identity(&ctx.pool, component_id).await?;
    let execution_token = helpers::delegated_source::token(
        &ctx,
        component_id,
        &sets.iter().map(|set| set.r#ref.clone()).collect::<Vec<_>>(),
    )
    .await?;
    let execution_user = attune_api::auth::middleware::AuthenticatedUser {
        claims: validate_token(&execution_token, &jwt)?,
    };
    let snapshot = ctx
        .state
        .authorization_service()
        .load_snapshot(&execution_user)
        .await?
        .unwrap();
    assert!(
        snapshot.grants.is_empty(),
        "execution credentials must not borrow human owner-role membership"
    );
    IdentityRoleAssignmentRepository::delete(&ctx.pool, component_membership.id).await?;
    assert_eq!(
        ctx.get(path, Some(&component)).await?.status(),
        StatusCode::NOT_FOUND
    );
    let list: serde_json::Value = ctx
        .get("/api/v1/packs?q=owner_roles_team", Some(&component))
        .await?
        .json()
        .await?;
    assert!(list["items"].as_array().unwrap().is_empty());
    assert_eq!(
        ctx.get("/api/v1/actions/owner_roles_team.run", Some(&component))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        ctx.put(
            "/api/v1/actions/owner_roles_team.run",
            json!({"label":"Revoked"}),
            Some(&component)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );

    IdentityRoleAssignmentRepository::create(
        &ctx.pool,
        CreateIdentityRoleAssignmentInput {
            identity: outsider_id,
            role: "attacker-team".into(),
            source: "test".into(),
            managed: false,
        },
    )
    .await?;
    write_candidate("2.0.0", Some(&["attacker-team"]))?;
    assert_eq!(
        upload_registration_fixture(&ctx, request(), Some(&outsider))
            .await?
            .status(),
        StatusCode::FORBIDDEN,
        "candidate roles must not authorize their own replacement"
    );
    let configure_only =
        register_pack_index_user(&ctx, json!([{"resource":"packs","actions":["configure"]}]))
            .await?;
    assert_eq!(
        ctx.put(
            path,
            json!({"owner_roles":["attacker-team"]}),
            Some(&configure_only)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ctx.put(path, json!({"is_standard":true}), Some(&configure_only))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ctx.put(path, json!({"is_standard":false}), Some(&configure_only))
            .await?.status(),
        StatusCode::FORBIDDEN,
        "a protected-field no-op still requires Install; it must not gain authority from a stale pre-lock value"
    );
    let response = ctx
        .put(
            path,
            json!({"owner_roles":["platform-team","platform-team"]}),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    write_candidate("3.0.0", None)?;
    let response = upload_registration_fixture(&ctx, request(), Some(&member)).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "owner_roles_team")
        .await?
        .unwrap();
    assert_eq!(pack.owner_roles, vec!["platform-team"]);
    assert_eq!(pack.installed_by, Some(original_owner));
    write_candidate("4.0.0", Some(&[]))?;
    let response = upload_registration_fixture(&ctx, request(), Some(&member)).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "an authorized member must be able to clear its own declaration: {}",
        response.text().await?
    );
    assert_eq!(
        ctx.put(path, json!({"label":"Cleared"}), Some(&member))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let scoped = register_pack_index_user(&ctx, json!([{"resource":"packs","actions":["install"],"constraints":{"refs":["owner_roles_team"]}}])).await?;
    write_candidate("5.0.0", Some(&["automation-maintainers"]))?;
    let response = upload_registration_fixture(&ctx, request(), Some(&scoped)).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "owner_roles_team")
        .await?
        .unwrap();
    assert_eq!(pack.owner_roles, vec!["automation-maintainers"]);
    assert_eq!(pack.installed_by, Some(original_owner));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn pack_owner_component_scope_has_structural_list_detail_update_and_create_parity(
) -> Result<()> {
    use attune_common::repositories::{
        action::{ActionRepository, UpdateActionInput},
        rule::RuleRepository,
    };
    let ctx = namespace_claim_test_context().await?;
    let grants = ["actions", "rules", "policies", "queues"].map(|resource| {
        json!({
            "resource": resource, "actions": ["read", "update", "create"],
            "constraints": {"pack_owner": "self"}
        })
    });
    let token = register_pack_index_user(&ctx, json!(grants)).await?;
    let claims = validate_token(
        &token,
        &JwtConfig {
            secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 300,
            refresh_token_expiration: 3600,
        },
    )?;
    let identity = claims.sub.parse::<i64>()?;
    let principal = attune_api::auth::middleware::AuthenticatedUser { claims };
    let mut sources = Vec::new();
    for reference in ["component_owned", "component_foreign"] {
        let source = create_test_pack_dir(reference, "1.0.0")?;
        for folder in ["actions", "triggers", "rules", "queues", "policies"] {
            fs::create_dir(source.path().join(folder))?;
        }
        fs::write(source.path().join("actions/run.yaml"), format!(
            "ref: {reference}.run\nlabel: Run\ndescription: Metadata ownership fixture\nrunner_type: shell\nentry_point: run.sh\nparameter_delivery: stdin\nparameter_format: json\noutput_format: text\nreference_visibility: private\ndefault_execution_permission_set_refs: []\n"))?;
        fs::write(source.path().join("actions/run.sh"), "#!/bin/sh\nexit 0\n")?;
        fs::write(
            source.path().join("triggers/tick.yaml"),
            format!("ref: {reference}.tick\nlabel: Tick\noutput: {{}}\n"),
        )?;
        fs::write(source.path().join("rules/run.yaml"), format!("ref: {reference}.run\nlabel: Run\ntrigger_ref: {reference}.tick\naction_ref: {reference}.run\npermission_set_refs: []\n"))?;
        fs::write(source.path().join("queues/run.yaml"), format!("ref: {reference}.run\nlabel: Run\ndispatch_action: {reference}.run\npermission_set_refs: []\nreference_visibility: private\n"))?;
        fs::write(
            source.path().join("policies/run.yaml"),
            format!(
                "ref: {reference}.run\nlabel: Run\nconcurrency: {{limit: 2, method: enqueue}}\n"
            ),
        )?;
        let response = ctx
            .post(
                "/api/v1/packs/register",
                json!({"path": source.path().to_string_lossy(), "skip_tests": true}),
                ctx.token(),
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "{}",
            response.text().await?
        );
        sources.push(source);
    }
    let owned = PackRepository::find_by_ref(&ctx.pool, "component_owned")
        .await?
        .unwrap();
    PackRepository::set_installed_by(&ctx.pool, owned.id, identity).await?;
    PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "component_owned.local".into(),
            pack: Some(owned.id),
            pack_ref: Some(owned.r#ref.clone()),
            label: None,
            description: None,
            grants: json!([{"resource": "actions", "actions": ["read"]}]),
        },
    )
    .await?;
    let authz = ctx.state.authorization_service();
    let snapshot = authz.load_snapshot(&principal).await?;
    assert!(
        !authz
            .can_delegate_permission_sets_with_snapshot(
                &principal,
                snapshot.as_ref(),
                &["component_owned.local".into()],
            )
            .await?,
        "request-local owner narrowing must not replace canonical delegation constraints"
    );
    let response = ctx
        .post(
            "/api/v1/actions",
            json!({
                "ref": "component_owned.adhoc_existing", "pack_ref": "component_owned",
                "label": "Ad hoc", "entrypoint": "run.sh", "reference_visibility": "private",
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let foreign = PackRepository::find_by_ref(&ctx.pool, "component_foreign")
        .await?
        .unwrap();
    let prefix_only = helpers::create_test_action(
        &ctx.pool,
        foreign.id,
        &foreign.r#ref,
        "component_owned.prefix_only",
    )
    .await;
    let error = prefix_only.expect_err("cross-namespace schema consumer must be rejected");
    assert!(
        error
            .to_string()
            .contains("Schema consumer must belong to its declaring pack"),
        "{error}"
    );
    let ownerless = helpers::create_test_pack(&ctx.pool, "component_ownerless").await?;
    let missing_owner = helpers::create_test_action(
        &ctx.pool,
        ownerless.id,
        &ownerless.r#ref,
        "component_ownerless.run",
    )
    .await?;
    ActionRepository::update(
        &ctx.pool,
        missing_owner.id,
        UpdateActionInput {
            reference_visibility: Some(attune_common::models::ActionReferenceVisibility::Private),
            ..Default::default()
        },
    )
    .await?;
    let runtime_owner = RuleRepository::find_by_ref(&ctx.pool, "component_owned.run")
        .await?
        .unwrap()
        .owner_identity;
    assert_ne!(runtime_owner, Some(identity));
    for resource in ["actions", "rules", "policies", "queues"] {
        let response = ctx
            .get(&format!("/api/v1/{resource}"), Some(&token))
            .await?;
        let status = response.status();
        let body: serde_json::Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "{resource}: {body}");
        assert_eq!(
            body["items"].as_array().unwrap().len(),
            1,
            "{resource}: {body}"
        );
        assert_eq!(body["items"][0]["ref"], "component_owned.run", "{resource}");
        for (reference, allowed) in [
            ("component_owned.run", true),
            ("component_foreign.run", false),
        ] {
            let path = format!("/api/v1/{resource}/{reference}");
            let response = ctx.get(&path, Some(&token)).await?;
            assert_eq!(
                response.status().is_success(),
                allowed,
                "{path}: {}",
                response.text().await?
            );
            let update = if resource == "policies" {
                json!({"name": "Scoped update"})
            } else {
                json!({"label": "Scoped update"})
            };
            let response = ctx.put(&path, update, Some(&token)).await?;
            assert_eq!(
                response.status(),
                if allowed {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                },
                "{path}: {}",
                response.text().await?
            );
        }
    }
    assert_eq!(
        RuleRepository::find_by_ref(&ctx.pool, "component_owned.run")
            .await?
            .unwrap()
            .owner_identity,
        runtime_owner
    );
    for reference in [
        "component_owned.prefix_only",
        "component_ownerless.run",
        "component_owned.adhoc_existing",
    ] {
        assert_eq!(
            ctx.get(&format!("/api/v1/actions/{reference}"), Some(&token))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    for (pack, allowed) in [("component_owned", true), ("component_foreign", false)] {
        let response = ctx.post("/api/v1/policies", json!({
            "ref": format!("{pack}.created"), "name": "Created policy",
            "scope": {"type": "pack", "pack_ref": pack}, "concurrency": {"limit": 1, "method": "enqueue"},
        }), Some(&token)).await?;
        assert_eq!(
            response.status(),
            if allowed {
                StatusCode::CREATED
            } else {
                StatusCode::FORBIDDEN
            },
            "{}",
            response.text().await?
        );
    }
    // Ad hoc creation is not structural ownership, even with an owned association.
    let response = ctx.post("/api/v1/actions", json!({
        "ref": "component_owned.adhoc", "pack_ref": "component_owned", "label": "Ad hoc", "entrypoint": "run.sh",
    }), Some(&token)).await?;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text().await?
    );
    let global = register_pack_index_user(
        &ctx,
        json!([
            {"resource": "policies", "actions": ["read"], "constraints": {"pack_owner": "self"}},
            {"resource": "policies", "actions": ["read"]}
        ]),
    )
    .await?;
    assert_eq!(
        ctx.get("/api/v1/policies/component_foreign.run", Some(&global))
            .await?
            .status(),
        StatusCode::OK
    );
    ctx.cleanup().await?;
    drop(sources);
    Ok(())
}

#[tokio::test]
async fn deployment_capability_rejects_other_actor_pack_and_transaction() -> Result<()> {
    use attune_common::{
        delegation::DelegationAuthority, pack_registry::PackComponentLoader,
        repositories::pack::AuthorizedPackDeployment,
    };
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    let actor = ctx.user.as_ref().unwrap().id;
    let pack = helpers::create_test_pack(&ctx.pool, "capability_target").await?;
    let other_pack = helpers::create_test_pack(&ctx.pool, "capability_other").await?;
    let source = create_test_pack_dir(&pack.r#ref, "1.0.0")?;
    let authority = DelegationAuthority::load(&ctx.pool, actor).await?;
    let mut tx = ctx.pool.begin().await?;
    let mut deployment = AuthorizedPackDeployment::capture(&mut tx, actor, &pack.r#ref).await?;
    assert!(deployment.bind(&mut tx, other_pack.id).await.is_err());
    deployment.bind(&mut tx, pack.id).await?;
    for (id, reference, authority) in [
        (other_pack.id, other_pack.r#ref.as_str(), authority.clone()),
        (
            pack.id,
            pack.r#ref.as_str(),
            DelegationAuthority::new(actor + 1, Default::default(), vec![]),
        ),
    ] {
        let loader = PackComponentLoader::new(
            &ctx.pool,
            id,
            reference,
            &ctx.state.config.cache_admission,
            authority,
        );
        assert!(loader
            .load_authorized_deployment(&mut tx, source.path(), &deployment)
            .await
            .is_err());
    }
    tx.rollback().await?;
    let mut next_tx = ctx.pool.begin().await?;
    let loader = PackComponentLoader::new(
        &ctx.pool,
        pack.id,
        &pack.r#ref,
        &ctx.state.config.cache_admission,
        authority,
    );
    assert!(loader
        .load_authorized_deployment(&mut next_tx, source.path(), &deployment)
        .await
        .is_err());
    next_tx.rollback().await?;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn uninstalled_only_install_authority_survives_atomic_first_upload() -> Result<()> {
    use attune_common::{
        delegation::DelegationAuthority,
        repositories::runtime_authority::RuntimeAuthorityRepository,
    };
    let ctx = namespace_claim_test_context().await?;
    for (reference, constraints) in [
        ("claim_only", json!({"pack_state":"uninstalled"})),
        (
            "claim_scoped",
            json!({"pack_state":"uninstalled", "pack_refs":["claim_scoped"]}),
        ),
    ] {
        let token = register_pack_index_user(
            &ctx,
            json!([{
                "resource":"packs", "actions":["install"], "constraints":constraints,
            }]),
        )
        .await?;
        let actor = validate_token(
            &token,
            &JwtConfig {
                secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
                access_token_expiration: 300,
                refresh_token_expiration: 3600,
            },
        )?
        .sub
        .parse::<i64>()?;
        let source = create_test_pack_dir(reference, "1.0.0")?;
        fs::create_dir(source.path().join("permission_sets"))?;
        fs::write(source.path().join("permission_sets/admin.yaml"), format!(
            "ref: {reference}.admin\nscope: external\ngrants:\n  - resource: permissions\n    actions: [manage]\n"
        ))?;
        fs::create_dir(source.path().join("actions"))?;
        let action_path = source.path().join("actions/run.yaml");
        // Trusted deployment cannot turn an unavailable foreign ref into a grant.
        fs::write(&action_path, format!(
            "ref: {reference}.run\nrunner_type: native\nentry_point: test.py\ndefault_execution_permission_set_refs: [missing_foreign.admin]\n"
        ))?;
        let denied = upload_test_pack_with_token(&ctx, source.path(), false, &token).await?;
        assert_eq!(
            denied.status(),
            StatusCode::FORBIDDEN,
            "{}",
            denied.text().await?
        );
        assert!(PackRepository::find_by_ref(&ctx.pool, reference)
            .await?
            .is_none());

        fs::write(&action_path, format!(
            "ref: {reference}.run\nrunner_type: native\nentry_point: test.py\ndefault_execution_permission_set_refs: [{reference}.admin, core.admin]\n"
        ))?;
        let uploaded = upload_test_pack_with_token(&ctx, source.path(), false, &token).await?;
        assert_eq!(
            uploaded.status(),
            StatusCode::CREATED,
            "{}",
            uploaded.text().await?
        );
        let pack = PackRepository::find_by_ref(&ctx.pool, reference)
            .await?
            .unwrap();
        assert_eq!(pack.installed_by, Some(actor));
        let action = ActionRepository::find_by_ref(&ctx.pool, &format!("{reference}.run"))
            .await?
            .unwrap();
        assert_eq!(
            action.default_execution_permission_set_refs,
            vec![format!("{reference}.admin"), "core.admin".into()]
        );
        let mut connection = ctx.pool.acquire().await?;
        let (approvals, _) =
            RuntimeAuthorityRepository::list_approvals(&mut connection, pack.id, 100, 0).await?;
        assert!(approvals
            .iter()
            .any(|approval| approval.issuer_identity == actor
                && approval.grants.iter().any(|grant| grant.resource
                    == attune_common::rbac::Resource::Permissions
                    && grant.actions.contains(&attune_common::rbac::Action::Manage))));
        drop(connection);
        assert!(!DelegationAuthority::load(&ctx.pool, actor)
            .await?
            .manages_permissions());

        // Primary ownership is attribution, not an implicit replacement grant.
        for force in [false, true] {
            let denied = upload_test_pack_with_token(&ctx, source.path(), force, &token).await?;
            assert_eq!(
                denied.status(),
                if force {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::CONFLICT
                },
                "{}",
                denied.text().await?
            );
        }
        assert_eq!(
            PackRepository::find_by_id(&ctx.pool, pack.id)
                .await?
                .unwrap()
                .active_release,
            pack.active_release
        );
        if reference == "claim_scoped" {
            let outside = create_test_pack_dir("claim_outside", "1.0.0")?;
            let denied = upload_test_pack_with_token(&ctx, outside.path(), false, &token).await?;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            assert!(PackRepository::find_by_ref(&ctx.pool, "claim_outside")
                .await?
                .is_none());
        }
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn editor_claims_fresh_namespace_but_existing_deployments_require_matching_authority(
) -> Result<()> {
    let ctx = namespace_claim_test_context().await?;
    let (owner_token, owner) = register_pack_role_user(&ctx, "core.editor").await?;
    let (other_token, _) = register_pack_role_user(&ctx, "core.editor").await?;
    let source = create_test_pack_dir("editor_claim", "1.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    fs::write(source.path().join("permission_sets/admin.yaml"),
        "ref: editor_claim.admin\nscope: external\ngrants:\n  - resource: permissions\n    actions: [manage]\n")?;
    let request =
        json!({"path": source.path().to_string_lossy(), "force": true, "skip_tests": true});
    let response = upload_registration_fixture(&ctx, request.clone(), Some(&owner_token)).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    for (token, expected) in [
        (&owner_token, StatusCode::CREATED),
        (&other_token, StatusCode::FORBIDDEN),
    ] {
        let response = upload_registration_fixture(&ctx, request.clone(), Some(token)).await?;
        assert_eq!(
            response.status(),
            expected,
            "editor redeployment requires primary ownership or another matching grant: {}",
            response.text().await?
        );
        let response = ctx.get("/api/v1/packs/editor_claim", Some(token)).await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "all editors retain system-wide pack read"
        );
        let response = ctx
            .put(
                "/api/v1/packs/editor_claim",
                json!({"label": "Primary-owner configuration"}),
                Some(token),
            )
            .await?;
        assert_eq!(
            response.status(),
            if expected == StatusCode::CREATED {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "editor configuration requires primary ownership: {}",
            response.text().await?
        );
    }
    let scoped = register_pack_index_user(
        &ctx,
        json!([{
            "resource": "packs", "actions": ["install"], "constraints": {"refs": ["editor_claim"]}
        }]),
    )
    .await?;
    for token in [scoped.as_str(), ctx.token().unwrap()] {
        let response = upload_registration_fixture(&ctx, request.clone(), Some(token)).await?;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "{}",
            response.text().await?
        );
        let pack = PackRepository::find_by_ref(&ctx.pool, "editor_claim")
            .await?
            .unwrap();
        assert_eq!(pack.installed_by, Some(owner));
    }
    let response = ctx
        .get("/api/v1/permissions/assignments", Some(&owner_token))
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "deployment must not assign published grants"
    );
    PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "ownerless_claim".into(),
            label: "Ownerless".into(),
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
    for reference in ["ownerless_claim", "core"] {
        let source = create_test_pack_dir(reference, "1.0.0")?;
        let response = upload_registration_fixture(
            &ctx,
            json!({
                "path": source.path().to_string_lossy(), "force": true, "skip_tests": true,
            }),
            Some(&other_token),
        )
        .await?;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{reference}: {}",
            response.text().await?
        );
    }
    assert_eq!(
        PackRepository::find_by_ref(&ctx.pool, "ownerless_claim")
            .await?
            .unwrap()
            .installed_by,
        None
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn pack_create_cannot_bypass_namespace_claim_authority() -> Result<()> {
    let ctx = namespace_claim_test_context().await?;
    let (editor, identity) = register_pack_role_user(&ctx, "core.editor").await?;
    let create_only =
        register_pack_index_user(&ctx, json!([{"resource": "packs", "actions": ["create"]}]))
            .await?;
    for (reference, token, standard) in [
        ("core", editor.as_str(), false),
        ("standard_claim", editor.as_str(), true),
        ("create_only_claim", create_only.as_str(), false),
    ] {
        let response = ctx
            .post(
                "/api/v1/packs",
                json!({
                    "ref": reference, "label": "Claim", "version": "1.0.0", "is_standard": standard,
                }),
                Some(token),
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{reference}: {}",
            response.text().await?
        );
    }
    let response = ctx
        .post(
            "/api/v1/packs",
            json!({
                "ref": "created_claim", "label": "Claim", "version": "1.0.0",
            }),
            Some(&editor),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "created_claim")
        .await?
        .unwrap();
    assert_eq!(pack.installed_by, Some(identity));
    let (other, _) = register_pack_role_user(&ctx, "core.editor").await?;
    let source = create_test_pack_dir("created_claim", "1.0.0")?;
    let response = upload_test_pack_with_token(&ctx, source.path(), true, &other).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_editor_first_uploads_have_one_primary_owner_and_no_late_overwrite() -> Result<()>
{
    let ctx = namespace_claim_test_context().await?;
    let (first_token, first_identity) = register_pack_role_user(&ctx, "core.editor").await?;
    let (second_token, second_identity) = register_pack_role_user(&ctx, "core.editor").await?;
    let first = create_test_pack_dir("racing_claim", "1.0.0")?;
    let second = create_test_pack_dir("racing_claim", "2.0.0")?;
    let gate = ctx.state.lock_pack_projection("racing_claim").await;
    let release_after_both_preflights = async move {
        // The map and this guard retain two refs. Each waiting upload retains
        // one more, after its last preflight and before activation starts.
        tokio::time::timeout(Duration::from_secs(10), async {
            while std::sync::Arc::strong_count(tokio::sync::OwnedMutexGuard::mutex(&gate)) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both first uploads must reach activation with an absent namespace");
        drop(gate);
    };
    let (first_response, second_response, ()) = tokio::join!(
        upload_registration_fixture(
            &ctx,
            json!({"path": first.path().to_string_lossy(), "force": true, "skip_tests": true}),
            Some(&first_token)
        ),
        upload_registration_fixture(
            &ctx,
            json!({"path": second.path().to_string_lossy(), "force": true, "skip_tests": true}),
            Some(&second_token)
        ),
        release_after_both_preflights,
    );
    let first_status = first_response?.status();
    let second_status = second_response?.status();
    let (owner, version, loser) = if first_status == StatusCode::CREATED {
        (first_identity, "1.0.0", second_status)
    } else {
        assert_eq!(second_status, StatusCode::CREATED);
        (second_identity, "2.0.0", first_status)
    };
    assert_eq!(
        loser,
        StatusCode::FORBIDDEN,
        "the losing upload must reauthorize under the mutation lock"
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "racing_claim")
        .await?
        .unwrap();
    assert_eq!(pack.installed_by, Some(owner));
    assert_eq!(pack.version, version);
    let active_yaml = fs::read_to_string(ctx.test_packs_dir.join("racing_claim/pack.yaml"))?;
    assert!(active_yaml.contains(&format!("version: {version}")));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn scoped_install_authority_admits_only_the_named_fresh_pack() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let identity = ctx.user.as_ref().expect("authenticated installer").id;
    let set = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "fixture.scoped_install".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([{
                "resource": "packs", "actions": ["install"],
                "constraints": {"pack_refs": ["scoped_fresh"]}
            }]),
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
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;

    let allowed = create_test_pack_dir("scoped_fresh", "1.0.0")?;
    fs::create_dir(allowed.path().join("permission_sets"))?;
    fs::write(allowed.path().join("permission_sets/admin.yaml"),
        "ref: scoped_fresh.admin\nscope: external\ngrants:\n  - resource: permissions\n    actions: [manage]\n")?;
    let response = upload_registration_fixture(
        &ctx,
        json!({"path": allowed.path().to_string_lossy(), "skip_tests": true}),
        ctx.token(),
    )
    .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    assert!(PackRepository::find_by_ref(&ctx.pool, "scoped_fresh")
        .await?
        .is_some());
    assert!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "scoped_fresh.admin")
            .await?
            .is_some()
    );
    let response = ctx
        .get("/api/v1/permissions/assignments", ctx.token())
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "publishing must not assign the policy to the uploader"
    );

    let denied = create_test_pack_dir("outside_scope", "1.0.0")?;
    fs::create_dir(denied.path().join("permission_sets"))?;
    fs::write(denied.path().join("permission_sets/admin.yaml"),
        "ref: outside_scope.admin\nscope: external\ngrants:\n  - resource: permissions\n    actions: [manage]\n")?;
    let response = upload_registration_fixture(
        &ctx,
        json!({"path": denied.path().to_string_lossy(), "skip_tests": true}),
        ctx.token(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(PackRepository::find_by_ref(&ctx.pool, "outside_scope")
        .await?
        .is_none());
    assert!(PackInstallRepository::new(ctx.pool.clone())
        .find_latest_by_pack_ref("outside_scope")
        .await?
        .is_none());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn action_visibility_update_checks_workflows_beyond_the_list_page() -> Result<()> {
    let ctx = namespace_claim_test_context().await?;
    let publisher = helpers::create_test_pack(&ctx.pool, "visibility_publisher").await?;
    let consumer = helpers::create_test_pack(&ctx.pool, "visibility_consumer").await?;
    let action_ref = "visibility_publisher.run";
    let action =
        helpers::create_test_action(&ctx.pool, publisher.id, &publisher.r#ref, action_ref).await?;
    // Bulk seed unrelated definitions ahead of an active finite target edge.
    sqlx::query(
        "INSERT INTO workflow_definition (ref, pack, pack_ref, label, version, definition)
         SELECT $2 || '.a' || position, $1, $2, 'Other workflow', '1.0', $3
         FROM generate_series(1, 10000) position",
    )
    .bind(consumer.id)
    .bind(&consumer.r#ref)
    .bind(json!({"version":"1.0","tasks":[]}))
    .execute(&ctx.pool)
    .await?;
    sqlx::query(
        "INSERT INTO workflow_definition (ref, pack, pack_ref, label, version, definition)
         VALUES ($1, $2, $3, 'Referencing workflow', '1.0', $4)",
    )
    .bind("visibility_consumer.zzz")
    .bind(consumer.id)
    .bind(&consumer.r#ref)
    .bind(
        json!({"version":"1.0","tasks":{"nested":{"tasks":{"choose":{
            "action":"{{ parameters.target }}","allowed_action_refs":[action_ref]
        }}}}}),
    )
    .execute(&ctx.pool)
    .await?;
    let url = format!("/api/v1/actions/{action_ref}");
    let response = ctx
        .put(&url, json!({"reference_visibility":"private"}), ctx.token())
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await?;
    assert!(body.to_string().contains("visibility_consumer.zzz"));
    let current = ActionRepository::get_by_id(&ctx.pool, action.id).await?;
    assert_eq!(current.reference_visibility, action.reference_visibility);
    ctx.put(
        &url,
        json!({"reference_visibility":"restricted","reference_allowed_pack_refs":[consumer.r#ref]}),
        ctx.token(),
    )
    .await?
    .assert_status(StatusCode::OK);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn managed_action_api_edit_readmits_metadata_over_the_same_immutable_release() -> Result<()> {
    use attune_common::repositories::{
        executable_snapshot::ExecutableSnapshotRepository,
        managed_executable::ManagedExecutableRepository,
        runtime_authority::RuntimeAuthorityRepository,
    };
    let ctx = TestContext::new().await?.with_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let admin = PermissionSetRepository::find_by_ref(&ctx.pool, "core.admin")
        .await?
        .unwrap();
    let identity = ctx.user.as_ref().unwrap().id;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: admin.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    let source = create_test_pack_dir("metadata_edit", "1.0.0")?;
    fs::create_dir_all(source.path().join("actions"))?;
    fs::write(
        source.path().join("actions/run.yaml"),
        "ref: metadata_edit.run\nrunner_type: native\nentry_point: run.sh\n",
    )?;
    fs::write(source.path().join("actions/run.sh"), "#!/bin/sh\nexit 0\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            source.path().join("actions/run.sh"),
            fs::Permissions::from_mode(0o755),
        )?;
    }
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_string_lossy(),"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "metadata_edit")
        .await?
        .unwrap();
    let mut tx = ctx.pool.begin().await?;
    let before = RuntimeAuthorityRepository::current_policy(&mut tx, pack.id)
        .await?
        .unwrap();
    let binding = before.policy.invocations[0].binding.clone();
    let immutable =
        ManagedExecutableRepository::resolve_invocation(&mut tx, &before.policy, &binding).await?;
    tx.rollback().await?;
    let response = ctx
        .put(
            "/api/v1/actions/metadata_edit.run",
            json!({"entrypoint":"actions/edited.sh"}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::OK,
        "action metadata update should succeed"
    );
    let mut tx = ctx.pool.begin().await?;
    let after = RuntimeAuthorityRepository::current_policy(&mut tx, pack.id)
        .await?
        .unwrap();
    assert_ne!(before.id, after.id);
    assert_eq!(before.policy.release_id, after.policy.release_id);
    let edited =
        ManagedExecutableRepository::resolve_invocation(&mut tx, &after.policy, &binding).await?;
    assert_eq!(
        edited.executable.action.entrypoint.as_deref(),
        Some("actions/edited.sh")
    );
    let old =
        ManagedExecutableRepository::resolve_invocation(&mut tx, &before.policy, &binding).await?;
    assert_eq!(
        old.executable.action.entrypoint,
        immutable.executable.action.entrypoint
    );
    let live =
        ExecutableSnapshotRepository::resolve_for_action(&mut *tx, immutable.executable.action.id)
            .await?;
    assert_eq!(
        live.executable.action.entrypoint,
        edited.executable.action.entrypoint
    );
    tx.rollback().await?;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn fresh_nested_workflows_resolve_later_candidate_action_declarations() -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let source = create_test_pack_dir("nested_candidates", "1.0.0")?;
    fs::create_dir_all(source.path().join("actions/workflows"))?;
    fs::write(
        source.path().join("actions/00_outer.yaml"),
        "ref: nested_candidates.outer\nworkflow_file: workflows/outer.workflow.yaml\n",
    )?;
    fs::write(
        source.path().join("actions/99_inner.yaml"),
        "ref: nested_candidates.inner\nworkflow_file: workflows/inner.workflow.yaml\n",
    )?;
    fs::write(
        source.path().join("actions/leaf.yaml"),
        "ref: nested_candidates.leaf\nrunner_type: native\nentry_point: leaf.sh\n",
    )?;
    fs::write(
        source.path().join("actions/leaf.sh"),
        "#!/bin/sh\nprintf '{}\\n'\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            source.path().join("actions/leaf.sh"),
            fs::Permissions::from_mode(0o755),
        )?;
    }
    fs::write(
        source.path().join("actions/workflows/outer.workflow.yaml"),
        "version: '1.0'\ntasks:\n  - name: inner\n    action: nested_candidates.inner\n",
    )?;
    fs::write(
        source.path().join("actions/workflows/inner.workflow.yaml"),
        "version: '1.0'\ntasks:\n  - name: leaf\n    action: nested_candidates.leaf\n",
    )?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path": source.path().to_string_lossy(), "skip_tests": true}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    for reference in [
        "nested_candidates.outer",
        "nested_candidates.inner",
        "nested_candidates.leaf",
    ] {
        assert!(
            attune_common::repositories::action::ActionRepository::find_by_ref(
                &ctx.pool, reference
            )
            .await?
            .is_some()
        );
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn trusted_upload_publishes_unused_human_iam_without_runtime_grants_or_assignments(
) -> Result<()> {
    use attune_common::{
        delegation::DelegationAuthority,
        repositories::{
            identity::IdentityRoleAssignmentRepository,
            runtime_authority::RuntimeAuthorityRepository,
        },
    };
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    let uploader = ctx.user.as_ref().unwrap().id;
    let assigned_before = PermissionSetRepository::find_by_identity(&ctx.pool, uploader)
        .await?
        .into_iter()
        .map(|set| set.id)
        .collect::<std::collections::BTreeSet<_>>();
    let roles_before = IdentityRoleAssignmentRepository::find_by_identity(&ctx.pool, uploader)
        .await?
        .into_iter()
        .map(|assignment| assignment.id)
        .collect::<std::collections::BTreeSet<_>>();
    let source = create_test_pack_dir("human_iam", "1.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    for (name, scope, constraints) in [
        ("local_maintainer", "pack", json!({"pack_owner":"self"})),
        (
            "global_maintainer",
            "external",
            json!({"pack_owner":"self"}),
        ),
        ("owner_maintainer", "external", json!({"owner":"self"})),
    ] {
        fs::write(
            source.path().join(format!("permission_sets/{name}.yaml")),
            serde_yaml_ng::to_string(&json!({
                "ref":format!("human_iam.{name}"), "scope":scope,
                "grants":[{"resource":"packs","actions":["configure","delete"],"constraints":constraints}]
            }))?,
        )?;
    }
    let response = upload_test_pack(&ctx, source.path(), false).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "human_iam")
        .await?
        .unwrap();
    assert_eq!(pack.installed_by, Some(uploader));
    for (name, selector) in [
        ("local_maintainer", "pack_owner"),
        ("global_maintainer", "pack_owner"),
        ("owner_maintainer", "owner"),
    ] {
        let set = PermissionSetRepository::find_by_ref(&ctx.pool, &format!("human_iam.{name}"))
            .await?
            .unwrap();
        assert_eq!(set.pack, Some(pack.id));
        assert_eq!(set.grants[0]["constraints"][selector], "self");
        let grants = serde_json::from_value::<Vec<attune_common::rbac::Grant>>(set.grants)?;
        assert!(
            !DelegationAuthority::load(&ctx.pool, uploader)
                .await?
                .covers(&grants),
            "publication must not give the uploader its broader human IAM grants"
        );
    }
    let assigned_after = PermissionSetRepository::find_by_identity(&ctx.pool, uploader)
        .await?
        .into_iter()
        .map(|set| set.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(assigned_after, assigned_before);
    let roles_after = IdentityRoleAssignmentRepository::find_by_identity(&ctx.pool, uploader)
        .await?
        .into_iter()
        .map(|assignment| assignment.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(roles_after, roles_before);
    let mut connection = ctx.pool.acquire().await?;
    let policy = RuntimeAuthorityRepository::current_policy(&mut connection, pack.id)
        .await?
        .unwrap();
    assert_eq!(pack.active_release, Some(policy.policy.release_id));
    assert!(policy.policy.invocations.is_empty());
    let (approvals, total) =
        RuntimeAuthorityRepository::list_approvals(&mut connection, pack.id, 100, 0).await?;
    assert_eq!(total, 0);
    assert!(approvals.is_empty());
    drop(connection);
    ctx.cleanup().await?;
    source.close()?;
    Ok(())
}

#[tokio::test]
async fn trusted_uploader_can_register_broad_permission_sets_without_acquiring_them() -> Result<()>
{
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    let source = create_test_pack_dir("delegation_fixture", "1.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    fs::write(source.path().join("permission_sets/escalate.yaml"),
        "ref: delegation_fixture.escalate\nscope: external\ngrants:\n  - resource: identities\n    actions: [read, create, update, delete]\n  - resource: permissions\n    actions: [read, manage]\n")?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({
                "path": source.path().to_str().unwrap(), "force": true, "skip_tests": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "A trusted pack installer may publish broader grants: {}",
        response.text().await?
    );
    assert!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "delegation_fixture.escalate")
            .await?
            .is_some()
    );
    assert!(PackRepository::find_by_ref(&ctx.pool, "delegation_fixture")
        .await?
        .is_some());
    for path in ["/api/v1/identities", "/api/v1/permissions/assignments"] {
        let response = ctx.get(path, ctx.token()).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn core_editor_can_upload_event_pack_and_edit_components_without_admin_delegation(
) -> Result<()> {
    use attune_common::repositories::{
        action::ActionRepository, rule::RuleRepository, trigger::TriggerRepository,
    };
    let ctx = TestContext::new().await?.with_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let editor = PermissionSetRepository::find_by_ref(&ctx.pool, "core.editor")
        .await?
        .unwrap();
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: ctx.user.as_ref().unwrap().id,
            permset: editor.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(
        ctx.user.as_ref().unwrap().id,
    )
    .await;
    let source = create_test_pack_dir("editor_events", "1.0.0")?;
    for directory in ["actions", "triggers", "rules", "permission_sets"] {
        fs::create_dir(source.path().join(directory))?;
    }
    fs::write(source.path().join("actions/emit.yaml"),
        "ref: editor_events.emit\nlabel: Emit\nrunner_type: shell\nentry_point: emit.sh\nparameter_delivery: stdin\nparameter_format: json\noutput_format: text\ndefault_execution_permission_set_refs: []\n")?;
    fs::write(
        source.path().join("actions/emit.sh"),
        "#!/bin/sh\ncat >/dev/null\nprintf 'fixture\\n'\n",
    )?;
    fs::write(
        source.path().join("triggers/start.yaml"),
        "ref: editor_events.start\nlabel: Start\noutput: {}\n",
    )?;
    fs::write(source.path().join("permission_sets/events.yaml"),
        "ref: editor_events.events\nlabel: Emit events\ngrants:\n  - resource: events\n    actions: [create]\n    constraints:\n      refs: [editor_events.start]\n")?;
    fs::write(source.path().join("rules/emit.yaml"),
        "ref: editor_events.emit\nlabel: Emit\ntrigger_ref: editor_events.start\naction_ref: editor_events.emit\npermission_set_refs: [editor_events.events]\n")?;
    let response = upload_test_pack(&ctx, source.path(), false).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let rule = RuleRepository::find_by_ref(&ctx.pool, "editor_events.emit")
        .await?
        .unwrap();
    assert_eq!(
        rule.permission_set_refs,
        Some(vec!["editor_events.events".into()])
    );
    assert!(
        rule.owner_identity.is_some(),
        "pack rule must have an explicit runtime owner"
    );
    let action = ActionRepository::find_by_ref(&ctx.pool, "editor_events.emit")
        .await?
        .unwrap();
    assert!(
        action.default_execution_permission_set_refs.is_empty(),
        "event access must come from the rule, not action defaults"
    );
    let trigger = TriggerRepository::find_by_ref(&ctx.pool, "editor_events.start")
        .await?
        .unwrap();
    for (path, body) in [
        (
            format!("/api/v1/actions/{}", action.r#ref),
            json!({"label":"Editor action update"}),
        ),
        (
            format!("/api/v1/triggers/{}", trigger.r#ref),
            json!({"label":"Editor trigger update"}),
        ),
        (
            format!("/api/v1/rules/{}", rule.r#ref),
            json!({"label":"Editor rule update"}),
        ),
    ] {
        let response = ctx.put(&path, body, ctx.token()).await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{path}: {}",
            response.text().await?
        );
    }
    let source = create_test_pack_dir("editor_escalation", "1.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    fs::write(
        source.path().join("permission_sets/admin.yaml"),
        "ref: editor_escalation.admin\nscope: external\ngrants:\n  - resource: permissions\n    actions: [manage]\n",
    )?;
    let response = upload_test_pack(&ctx, source.path(), false).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "trusted editor may deploy broader policy: {}",
        response.text().await?
    );
    assert!(PackRepository::find_by_ref(&ctx.pool, "editor_escalation")
        .await?
        .is_some());
    assert!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "editor_escalation.admin")
            .await?
            .is_some()
    );
    let response = ctx
        .get("/api/v1/permissions/assignments", ctx.token())
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = ctx
        .post(
            "/api/v1/events",
            json!({"trigger_ref":"editor_events.start", "payload":{}}),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "user tokens must not emit events directly"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn trusted_uploader_can_deploy_broader_permission_refs_on_pack_components() -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    for (index, (folder, content)) in [
        ("actions", "ref: delegation_0.run\nrunner_type: shell\nentry_point: run.sh\ndefault_execution_permission_set_refs: [core.admin]\n"),
        ("rules", "ref: delegation_1.run\ntrigger_ref: core.alert\naction_ref: delegation_1.run\npermission_set_refs: [core.admin]\n"),
        ("queues", "ref: delegation_2.run\nlabel: Run\ndispatch_action: delegation_2.run\npermission_set_refs: [core.admin]\n"),
    ].into_iter().enumerate() {
        let source = create_test_pack_dir(&format!("delegation_{index}"), "1.0.0")?;
        fs::create_dir(source.path().join("actions"))?;
        fs::write(source.path().join("actions/run.sh"), "#!/bin/sh\ncat >/dev/null\nprintf 'fixture\\n'\n")?;
        fs::write(source.path().join("actions/run.yaml"), format!(
            "ref: delegation_{index}.run\nrunner_type: shell\nentry_point: run.sh\n"
        ))?;
        fs::create_dir_all(source.path().join(folder))?;
        fs::write(source.path().join(folder).join("run.yaml"), content)?;
        let response = ctx.post("/api/v1/packs/register", json!({"path":source.path().to_str().unwrap(),"force":true,"skip_tests":true}), ctx.token()).await?;
        assert_eq!(response.status(), StatusCode::CREATED, "{folder}: {}", response.text().await?);
        assert!(PackRepository::find_by_ref(&ctx.pool, &format!("delegation_{index}")).await?.is_some());
    }
    let response = ctx
        .get("/api/v1/permissions/assignments", ctx.token())
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn registration_binds_named_schemas_across_component_kinds() -> Result<()> {
    use attune_common::repositories::{
        action::ActionRepository,
        executable_snapshot::ExecutableSnapshotRepository,
        schema_contract::SchemaContractRepository,
        trigger::{SensorRepository, TriggerRepository},
        work_queue::WorkQueueRepository,
    };
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let source = create_test_pack_dir("named_consumers", "1.0.0")?;
    for directory in [
        "types",
        "actions",
        "actions/workflows",
        "triggers",
        "sensors",
        "queues",
        "rules",
    ] {
        fs::create_dir_all(source.path().join(directory))?;
    }
    fs::write(source.path().join("pack.yaml"), "ref: named_consumers\nlabel: Named consumers\nversion: 1.0.0\nconf_schema:\n  count: {type: named_consumers.count, default: 5}\n")?;
    fs::write(
        source.path().join("types/count.yaml"),
        "ref: named_consumers.count\nlabel: Count\nschema: {type: integer, minimum: 0}\n",
    )?;
    fs::write(source.path().join("actions/run.yaml"), "ref: named_consumers.run\nlabel: Run\nrunner_type: native\nentry_point: test.py\nparameters:\n  count: {type: named_consumers.count, required: true, default: 5}\noutput:\n  count: {type: named_consumers.count}\n")?;
    fs::write(source.path().join("actions/flow.yaml"), "ref: named_consumers.flow\nlabel: Flow\nrunner_type: workflow\nworkflow_file: workflows/flow.workflow.yaml\n")?;
    fs::write(source.path().join("actions/workflows/flow.workflow.yaml"), "ref: named_consumers.flow\nlabel: Flow\nversion: 1.0.0\nparameters:\n  count: {type: named_consumers.count, default: 5}\ntasks:\n  - name: run\n    action: named_consumers.run\n    input:\n      count: '{{ parameters.count }}'\n    next: []\n")?;
    fs::write(source.path().join("triggers/probe.yaml"), "ref: named_consumers.probe\nlabel: Probe\nparameters:\n  count: {type: named_consumers.count, default: 5}\noutput:\n  count: {type: named_consumers.count}\nevent_config_schema:\n  count: {type: named_consumers.count}\n")?;
    fs::write(source.path().join("sensors/probe.yaml"), "ref: named_consumers.sensor\nlabel: Sensor\nrunner_type: native\nentry_point: test.py\nenabled: false\nparameters:\n  count: {type: named_consumers.count, default: 5}\ntrigger_types: [named_consumers.probe]\n")?;
    fs::write(source.path().join("queues/probe.yaml"), "ref: named_consumers.queue\nlabel: Queue\ndispatch_action: named_consumers.run\nitem_schema:\n  count: {type: named_consumers.count, default: 5}\naction_params:\n  count: '{{ queue.item.payload.count }}'\n")?;
    fs::write(source.path().join("rules/probe.yaml"), "ref: named_consumers.rule\nlabel: Rule\ntrigger_ref: named_consumers.probe\naction_ref: named_consumers.run\naction_params: {}\npermission_set_refs: []\n")?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_str().unwrap(),"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    let _: serde_json::Value = response.json().await?;
    let action = ActionRepository::find_by_ref(&ctx.pool, "named_consumers.run")
        .await?
        .unwrap();
    let mut transaction = ctx.pool.begin().await?;
    let snapshot =
        ExecutableSnapshotRepository::resolve_for_action(&mut *transaction, action.id).await?;
    let binding = SchemaContractRepository::materialize_action(&mut transaction, &snapshot).await?;
    let input = attune_common::value_schema::CompiledContract::new(&binding.input)?;
    assert_eq!(input.apply_defaults(&json!({}))?, json!({"count":5}));
    assert!(input.validate(&json!({"count":-1})).is_err());
    assert_eq!(binding.input.dependencies.len(), 1);
    transaction.rollback().await?;
    assert!(
        TriggerRepository::find_by_ref(&ctx.pool, "named_consumers.probe")
            .await?
            .is_some()
    );
    assert!(
        SensorRepository::find_by_ref(&ctx.pool, "named_consumers.sensor")
            .await?
            .is_some()
    );
    assert!(
        WorkQueueRepository::find_by_ref(&ctx.pool, "named_consumers.queue")
            .await?
            .is_some()
    );
    let original_pack = PackRepository::find_by_ref(&ctx.pool, "named_consumers")
        .await?
        .unwrap();
    assert_eq!(original_pack.config["count"], 5);
    // The candidate is valid on its own. Only preserved configuration makes
    // deployment incompatible, so this exercises transactional migration.
    for path in [
        "pack.yaml",
        "actions/run.yaml",
        "actions/workflows/flow.workflow.yaml",
        "triggers/probe.yaml",
        "sensors/probe.yaml",
        "queues/probe.yaml",
    ] {
        let path = source.path().join(path);
        let contents = fs::read_to_string(&path)?
            .replace("default: 5", "default: 7")
            .replace("version: 1.0.0", "version: 1.1.0");
        fs::write(path, contents)?;
    }
    fs::write(
        source.path().join("types/count.yaml"),
        "ref: named_consumers.count\nlabel: Count\nschema: {type: integer, minimum: 6}\n",
    )?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_str().unwrap(),"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    assert!(
        !response.status().is_success(),
        "Incompatible preserved named configuration must reject deployment"
    );
    let unchanged_pack = PackRepository::find_by_ref(&ctx.pool, "named_consumers")
        .await?
        .unwrap();
    assert_eq!(unchanged_pack.active_release, original_pack.active_release);
    assert_eq!(unchanged_pack.version, original_pack.version);
    assert_eq!(unchanged_pack.config, original_pack.config);
    assert_eq!(
        ActionRepository::find_by_ref(&ctx.pool, "named_consumers.run")
            .await?
            .unwrap()
            .param_schema,
        action.param_schema
    );
    let mut transaction = ctx.pool.begin().await?;
    let snapshot =
        ExecutableSnapshotRepository::resolve_for_action(&mut *transaction, action.id).await?;
    let unchanged_binding =
        SchemaContractRepository::materialize_action(&mut transaction, &snapshot).await?;
    assert_eq!(unchanged_binding.input, binding.input);
    transaction.rollback().await?;
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn registered_rule_required_defaults_preserve_authored_parameter_maps() -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let source = create_test_pack_dir("rule_defaults", "1.0.0")?;
    fs::create_dir(source.path().join("actions"))?;
    fs::write(source.path().join("actions/run.yaml"),
        "ref: rule_defaults.run\nlabel: Run\nrunner_type: native\nentry_point: test.py\nparameters:\n  count:\n    type: integer\n    required: true\n    default: 5\n")?;
    fs::create_dir(source.path().join("rules"))?;
    fs::write(source.path().join("rules/run.yaml"),
        "ref: rule_defaults.run\nlabel: Run\ntrigger_ref: core.alert\naction_ref: rule_defaults.run\naction_params: {}\npermission_set_refs: []\n")?;
    ctx.post(
        "/api/v1/packs/register",
        json!({"path":source.path().to_str().unwrap(),"skip_tests":true}),
        ctx.token(),
    )
    .await?
    .assert_status(StatusCode::CREATED);
    let rule = attune_common::repositories::rule::RuleRepository::find_by_ref(
        &ctx.pool,
        "rule_defaults.run",
    )
    .await?
    .unwrap();
    assert_eq!(rule.action_params, json!({}));
    assert_eq!(rule.trigger_params, json!({}));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn registered_pack_keeps_attribution_and_rules_use_system_owned_authority() -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let source = create_test_pack_dir("owned_rules", "1.0.0")?;
    fs::create_dir(source.path().join("actions"))?;
    fs::write(source.path().join("actions/run.yaml"), "ref: owned_rules.run\nlabel: Run\nrunner_type: native\nentry_point: test.py\ndefault_execution_permission_set_refs: [standard]\n")?;
    fs::create_dir(source.path().join("rules"))?;
    fs::write(source.path().join("rules/run.yaml"), "ref: owned_rules.run\nlabel: Run\ntrigger_ref: core.alert\naction_ref: owned_rules.run\npermission_set_refs: []\n")?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_str().unwrap(),"force":true,"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    let _: serde_json::Value = response.json().await?;
    let identity = attune_common::auth::jwt::validate_token(
        ctx.token().unwrap(),
        &JwtConfig {
            secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 300,
            refresh_token_expiration: 3600,
        },
    )?
    .sub
    .parse::<i64>()?;
    let pack = PackRepository::find_by_ref(&ctx.pool, "owned_rules")
        .await?
        .unwrap();
    let rule = attune_common::repositories::rule::RuleRepository::find_by_ref(
        &ctx.pool,
        "owned_rules.run",
    )
    .await?
    .unwrap();
    assert_eq!(pack.installed_by, Some(identity));
    assert_ne!(rule.owner_identity, Some(identity));
    let mut connection = ctx.pool.acquire().await?;
    let authority = attune_common::repositories::rule_authority::RuleAuthorityRepository::current(
        &mut connection,
        &rule,
    )
    .await?
    .unwrap();
    assert_eq!(rule.owner_identity, Some(authority.identity_id));
    assert_eq!(authority.pack_id, pack.id);
    assert!(authority.execution_permission_set_refs.is_empty());
    assert!(authority.input_grants.is_empty());
    drop(connection);
    assert_eq!(rule.permission_set_refs, Some(Vec::new()));
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn assigned_pack_set_cannot_be_broadened_to_authorize_its_own_replacement() -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    let pack = helpers::create_test_pack(&ctx.pool, "self_grant").await?;
    let current = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "self_grant.client".into(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: None,
            description: None,
            grants: json!([{ "resource":"packs", "actions":["read","install"], "constraints":{"pack_refs":["different_pack"]}}]),
        },
    )
    .await?;
    let identity = validate_token(
        ctx.token().unwrap(),
        &JwtConfig {
            secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 300,
            refresh_token_expiration: 3600,
        },
    )?
    .sub
    .parse::<i64>()?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: current.id,
        },
    )
    .await?;
    // Configure does not confer deployment authority for this pack, and the
    // candidate cannot broaden its assigned set to admit its own deployment.
    let configure = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "fixture.configure".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([{ "resource":"packs", "actions":["configure"]}]),
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity,
            permset: configure.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity).await;
    let source = create_test_pack_dir("self_grant", "2.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    fs::write(
        source.path().join("permission_sets/client.yaml"),
        "ref: self_grant.client\ngrants:\n  - resource: permissions\n    actions: [read, manage]\n",
    )?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_str().unwrap(),"force":true,"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let stored = PermissionSetRepository::find_by_id(&ctx.pool, current.id)
        .await?
        .unwrap();
    assert_eq!(stored.grants, current.grants);
    assert_eq!(
        PackRepository::find_by_id(&ctx.pool, pack.id)
            .await?
            .unwrap()
            .version,
        "1.0.0"
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn restricted_uploader_can_publish_grants_it_already_holds() -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    let source = create_test_pack_dir("narrow_grant", "1.0.0")?;
    fs::create_dir(source.path().join("permission_sets"))?;
    fs::write(source.path().join("permission_sets/read.yaml"), "ref: narrow_grant.read\ngrants:\n  - resource: packs\n    actions: [read]\n    constraints:\n      pack_refs: [narrow_grant]\n")?;
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path().to_str().unwrap(),"force":true,"skip_tests":true}),
            ctx.token(),
        )
        .await?;
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "pack registration should succeed"
    );
    let _: serde_json::Value = response.json().await?;
    assert!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "narrow_grant.read")
            .await?
            .is_some()
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn registration_rejects_reserved_environment_metadata_even_when_tests_are_skipped(
) -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    for (index, (file, content)) in [
        ("actions/run.yaml", "ref: run\nrunner_type: shell\nentry_point: run.sh\nenv_vars:\n  ATTUNE_API_TOKEN: hidden-value\n"),
        ("rules/run.yaml", "ref: run\ntrigger_ref: core.timer\naction_ref: core.echo\nenv_vars:\n  ATTUNE_RULE: hidden-value\n"),
        ("queues/run.yaml", "ref: run\naction_ref: core.echo\nenv_vars:\n  ATTUNE_EXEC_ID: hidden-value\n"),
        ("actions/workflows/run.workflow.yaml", "version: '1.0'\ntasks:\n  - name: run\n    action: core.echo\n    env_vars:\n      ATTUNE_PACK_REF: hidden-value\n"),
        ("runtimes/run.yaml", "ref: run\nname: Custom\nexecution_config: {}\nversions:\n  - version: '1.0.0'\n    execution_config:\n      env_vars:\n        ATTUNE_API_URL: hidden-value\n"),
    ].into_iter().enumerate() {
        let pack_ref = format!("env_check_{index}");
        let source = create_test_pack_dir(&pack_ref, "1.0.0")?;
        let metadata_path = source.path().join(file);
        fs::create_dir_all(metadata_path.parent().unwrap())?;
        fs::write(&metadata_path, content)?;
        let response = ctx.post("/api/v1/packs/register", json!({
            "path":source.path().to_str().unwrap(), "force":true, "skip_tests":true
        }), ctx.token()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await?;
        let error = body["error"].as_str().expect("visible API error");
        assert!(error.contains(file), "{error}");
        assert!(error.contains("ATTUNE_"), "{error}");
        assert!(!error.contains("hidden-value"));
        assert!(PackRepository::find_by_ref(&ctx.pool, &pack_ref).await?.is_none());
        assert!(!ctx.test_packs_dir.join(pack_ref).exists());
    }
    Ok(())
}

#[tokio::test]
async fn delete_pack_rejects_non_access_tokens_before_pack_lookup() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let jwt_config = JwtConfig {
        secret: "test-secret-for-testing-only-not-secure".to_string(),
        access_token_expiration: 300,
        refresh_token_expiration: 3600,
    };
    let access_claims = validate_token(ctx.token().unwrap(), &jwt_config)?;

    let response = ctx
        .delete("/api/v1/packs/missing_pack", ctx.token())
        .await?;
    response.assert_status(StatusCode::NOT_FOUND);

    for token_type in [
        TokenType::Worker,
        TokenType::Sensor,
        TokenType::Execution,
        TokenType::Refresh,
    ] {
        let token = generate_token(
            access_claims.sub.parse()?,
            &access_claims.login,
            &jwt_config,
            token_type.clone(),
        )?;
        let response = ctx
            .delete("/api/v1/packs/missing_pack", Some(&token))
            .await?;
        assert!(
            matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
            ),
            "{token_type:?} token reached pack lookup"
        );
    }

    Ok(())
}

#[tokio::test]
async fn delete_pack_commit_failure_restores_active_projection() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let pack = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "delete_commit_failure".to_string(),
            label: "Delete commit failure".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    let projection = ctx.test_packs_dir.join(&pack.r#ref);
    let runtime_environment = std::path::Path::new(&ctx.state.config.runtime_envs_dir)
        .join(&pack.r#ref)
        .join("python");
    fs::create_dir(&projection)?;
    fs::write(projection.join("pack.yaml"), "ref: delete_commit_failure\n")?;
    fs::create_dir_all(&runtime_environment)?;
    fs::write(runtime_environment.join("installed"), "true")?;

    sqlx::raw_sql(
        r#"
        CREATE SEQUENCE pack_delete_commit_probe;
        CREATE FUNCTION reject_pack_delete_commit() RETURNS trigger AS $$
        BEGIN
            IF OLD.ref = 'delete_commit_failure' THEN
                PERFORM nextval('pack_delete_commit_probe');
                RAISE EXCEPTION 'injected pack delete commit failure';
            END IF;
            RETURN OLD;
        END;
        $$ LANGUAGE plpgsql;
        CREATE CONSTRAINT TRIGGER reject_pack_delete_commit
            AFTER DELETE ON pack
            DEFERRABLE INITIALLY DEFERRED
            FOR EACH ROW
            EXECUTE FUNCTION reject_pack_delete_commit();
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let response = ctx
        .delete("/api/v1/packs/delete_commit_failure", ctx.token())
        .await?;
    let response = response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    let error: serde_json::Value = response.json().await?;
    assert_eq!(
        error,
        json!({"error":"Database operation temporarily unavailable; please retry", "code":"RETRYABLE_DATABASE_ERROR"})
    );
    // Sequence advancement survives rollback. This proves the deferred COMMIT
    // trigger actually ran, without weakening conservative commit classification
    // or exposing raw database diagnostics in the public response.
    let probe: (i64, bool) =
        sqlx::query_as("SELECT last_value,is_called FROM pack_delete_commit_probe")
            .fetch_one(&ctx.pool)
            .await?;
    assert_eq!(
        probe,
        (1, true),
        "must exercise exactly the deferred commit failure"
    );
    assert!(PackRepository::find_by_ref(&ctx.pool, &pack.r#ref)
        .await?
        .is_some());
    assert_eq!(
        fs::read_to_string(projection.join("pack.yaml"))?,
        "ref: delete_commit_failure\n"
    );
    assert_eq!(
        fs::read_to_string(runtime_environment.join("installed"))?,
        "true"
    );

    Ok(())
}

#[tokio::test]
async fn delete_pack_removes_projection_and_runtime_environments() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let pack_ref = format!("delete_cleanup_{}", &suffix[..8]);
    let pack = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: pack_ref.clone(),
            label: "Delete cleanup".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    let projection = ctx.test_packs_dir.join(&pack_ref);
    let runtime_environment = std::path::Path::new(&ctx.state.config.runtime_envs_dir)
        .join(&pack_ref)
        .join("python");
    fs::create_dir_all(&projection)?;
    fs::write(projection.join("pack.yaml"), format!("ref: {pack_ref}\n"))?;
    fs::create_dir_all(&runtime_environment)?;
    fs::write(runtime_environment.join("installed"), "true")?;

    let response = ctx
        .delete(&format!("/api/v1/packs/{pack_ref}"), ctx.token())
        .await?;

    response.assert_status(StatusCode::OK);
    assert!(PackRepository::find_by_ref(&ctx.pool, &pack.r#ref)
        .await?
        .is_none());
    assert!(!projection.exists());
    assert!(!runtime_environment.exists());

    Ok(())
}

/// Helper to create a pack with dependencies
fn create_pack_with_deps(name: &str, deps: &[&str]) -> Result<TempDir> {
    let temp_dir = TempDir::new()?;
    let deps_yaml = deps
        .iter()
        .map(|d| format!("  - {}", d))
        .collect::<Vec<_>>()
        .join("\n");

    let pack_yaml = format!(
        r#"
ref: {}
name: Test Pack {}
version: 1.0.0
description: Test pack with dependencies
author: Test Author
dependencies:
{}
python: "3.8"
actions:
  test_action:
    entry_point: test.py
    runner_type: python-script
"#,
        name, name, deps_yaml
    );

    fs::write(temp_dir.path().join("pack.yaml"), pack_yaml)?;
    fs::write(temp_dir.path().join("test.py"), "print('test')")?;

    Ok(temp_dir)
}

/// Helper to create a pack with specific runtime requirements
fn create_pack_with_runtime(
    name: &str,
    python: Option<&str>,
    nodejs: Option<&str>,
) -> Result<TempDir> {
    let temp_dir = TempDir::new()?;

    let python_line = python
        .map(|v| format!("python: \"{}\"", v))
        .unwrap_or_default();
    let nodejs_line = nodejs
        .map(|v| format!("nodejs: \"{}\"", v))
        .unwrap_or_default();

    let pack_yaml = format!(
        r#"
ref: {}
name: Test Pack {}
version: 1.0.0
description: Test pack with runtime requirements
author: Test Author
{}
{}
actions:
  test_action:
    entry_point: test.py
    runner_type: python-script
"#,
        name, name, python_line, nodejs_line
    );

    fs::write(temp_dir.path().join("pack.yaml"), pack_yaml)?;
    fs::write(temp_dir.path().join("test.py"), "print('test')")?;

    Ok(temp_dir)
}

#[tokio::test]
async fn global_pack_permissions_override_installer_ownership_without_bypassing_scopes(
) -> Result<()> {
    let ctx = TestContext::new().await?.with_auth().await?;
    PlatformCatalogRepository::reconcile(&ctx.pool).await?;
    let editor = PermissionSetRepository::find_by_ref(&ctx.pool, "core.editor")
        .await?
        .unwrap();
    let installer = ctx.user.as_ref().unwrap().id;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: installer,
            permset: editor.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(installer).await;
    let source = create_test_pack_dir("shared_visibility", "1.0.0")?;
    let response = upload_test_pack(&ctx, source.path(), false).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await?
    );
    let pack = PackRepository::find_by_ref(&ctx.pool, "shared_visibility")
        .await?
        .unwrap();
    assert_eq!(pack.installed_by, Some(installer));

    for permission_ref in ["core.editor", "core.admin"] {
        let login = format!("pack_visibility_{}", uuid::Uuid::new_v4().simple());
        let response = ctx.post("/auth/register", json!({
            "login": login, "password": "TestPassword123!", "display_name": "Pack visibility reader",
        }), None).await?;
        assert!(response.status().is_success());
        let body: serde_json::Value = response.json().await?;
        let token = body["data"]["access_token"].as_str().unwrap();
        let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
            .await?
            .unwrap();
        let set = PermissionSetRepository::find_by_ref(&ctx.pool, permission_ref)
            .await?
            .unwrap();
        PermissionAssignmentRepository::create(
            &ctx.pool,
            CreatePermissionAssignmentInput {
                identity: identity.id,
                permset: set.id,
            },
        )
        .await?;
        attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
        let me: serde_json::Value = ctx.get("/auth/me", Some(token)).await?.json().await?;
        assert_eq!(
            me["data"]["assigned_permission_set_refs"],
            json!([permission_ref])
        );
        let response = ctx
            .get("/api/v1/packs/shared_visibility", Some(token))
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{permission_ref}");
        let response = ctx
            .get("/api/v1/packs?q=shared_visibility", Some(token))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await?;
        assert_eq!(
            body["items"].as_array().unwrap().len(),
            1,
            "{permission_ref}"
        );
        assert_eq!(body["items"][0]["ref"], "shared_visibility");
        assert_eq!(body["pagination"]["total_items"], 1);
        let response = ctx
            .put(
                "/api/v1/packs/shared_visibility",
                json!({"label": format!("Configured by {permission_ref}")}),
                Some(token),
            )
            .await?;
        assert_eq!(
            response.status(),
            if permission_ref == "core.admin" {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{permission_ref}: {}",
            response.text().await?
        );
    }

    for (grants, visible) in [
        (json!([{"resource":"packs","actions":["read"]}]), true),
        (
            json!([{"resource":"packs","actions":["read"],"constraints":{"pack_state":"uninstalled"}}]),
            false,
        ),
        (
            json!([{"resource":"packs","actions":["read"],"constraints":{"refs":["shared_visibility"]}}]),
            true,
        ),
        (
            json!([{"resource":"packs","actions":["read"],"constraints":{"owner":"self"}}]),
            false,
        ),
        (
            json!([{"resource":"packs","actions":["read"],"constraints":{"refs":["different_pack"]}}]),
            false,
        ),
        (json!([{"resource":"packs","actions":["configure"]}]), false),
        (json!([]), false),
    ] {
        let token = register_pack_index_user(&ctx, grants).await?;
        let response = ctx
            .get("/api/v1/packs/shared_visibility", Some(&token))
            .await?;
        assert_eq!(
            response.status(),
            if visible {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            }
        );
        let response = ctx
            .get("/api/v1/packs?q=shared_visibility", Some(&token))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await?;
        assert_eq!(
            body["items"].as_array().unwrap().len(),
            usize::from(visible)
        );
        assert_eq!(body["pagination"]["total_items"], u64::from(visible));
        if visible {
            let response = ctx
                .put(
                    "/api/v1/packs/shared_visibility",
                    json!({"label":"Read access must not grant configure"}),
                    Some(&token),
                )
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    let after = PackRepository::find_by_ref(&ctx.pool, "shared_visibility")
        .await?
        .unwrap();
    assert_eq!(
        after.installed_by,
        Some(installer),
        "RBAC access must not transfer pack ownership"
    );
    ctx.cleanup().await?;
    Ok(())
}

async fn register_pack_index_user(ctx: &TestContext, grants: serde_json::Value) -> Result<String> {
    let login = format!("pack_index_{}", uuid::Uuid::new_v4().simple());
    let response = ctx
        .post(
            "/auth/register",
            json!({
                "login": login,
                "password": "TestPassword123!",
                "display_name": "Pack index authorization test",
            }),
            None,
        )
        .await?;
    assert!(response.status().is_success());
    let body: serde_json::Value = response.json().await?;
    let token = body["data"]["access_token"]
        .as_str()
        .expect("registration access token")
        .to_string();
    let identity = IdentityRepository::find_by_login(&ctx.pool, &login)
        .await?
        .expect("registered identity");
    let permission_set = PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: format!("test.pack_index_{}", uuid::Uuid::new_v4().simple()),
            pack: None,
            pack_ref: None,
            label: Some("Pack index authorization test".to_string()),
            description: None,
            grants,
        },
    )
    .await?;
    PermissionAssignmentRepository::create(
        &ctx.pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: permission_set.id,
        },
    )
    .await?;
    attune_api::authz::AuthorizationService::invalidate_identity_authz_cache(identity.id).await;
    attune_api::authz::AuthorizationService::invalidate_permission_set_caches().await;
    Ok(token)
}

#[tokio::test]
async fn constrained_pack_grants_cannot_read_or_administer_global_pack_indices() -> Result<()> {
    let ctx = TestContext::new().await?;
    let token = register_pack_index_user(
        &ctx,
        json!([
            {"resource": "packs", "actions": ["read"], "constraints": {"pack_refs": ["core"]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"owner": "any"}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"owner": "none"}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"owner": "self"}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"pack_refs": ["core"]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"owner_types": ["pack"]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"owner_refs": ["core"]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"refs": ["core"]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"ids": [1]}},
            {"resource": "packs", "actions": ["configure"], "constraints": {"attributes": {"team": "platform"}}}
        ]),
    )
    .await?;

    let standard_id: i64 =
        sqlx::query_scalar("SELECT id FROM pack_registry_index WHERE is_standard")
            .fetch_one(&ctx.pool)
            .await?;

    let list = ctx.get("/api/v1/pack-indices", Some(&token)).await?;
    assert_eq!(list.status(), axum::http::StatusCode::FORBIDDEN);
    let browse = ctx.get("/api/v1/pack-indices/packs", Some(&token)).await?;
    assert_eq!(browse.status(), axum::http::StatusCode::FORBIDDEN);
    let get = ctx
        .get("/api/v1/pack-indices/packs/core", Some(&token))
        .await?;
    assert_eq!(get.status(), axum::http::StatusCode::FORBIDDEN);

    let include_disabled = ctx
        .get(
            "/api/v1/pack-indices/packs?include_disabled=true",
            Some(&token),
        )
        .await?;
    assert_eq!(include_disabled.status(), axum::http::StatusCode::FORBIDDEN);
    let create = ctx
        .post(
            "/api/v1/pack-indices",
            json!({"url": "https://raw.githubusercontent.com/example/index.json"}),
            Some(&token),
        )
        .await?;
    assert_eq!(create.status(), axum::http::StatusCode::FORBIDDEN);
    let update = ctx
        .put(
            &format!("/api/v1/pack-indices/{standard_id}"),
            json!({"name": "Unauthorized update"}),
            Some(&token),
        )
        .await?;
    assert_eq!(update.status(), axum::http::StatusCode::FORBIDDEN);
    let delete = ctx
        .delete(&format!("/api/v1/pack-indices/{standard_id}"), Some(&token))
        .await?;
    assert_eq!(delete.status(), axum::http::StatusCode::FORBIDDEN);

    let mut denial_details: Option<serde_json::Value> = None;
    for _ in 0..40 {
        denial_details = sqlx::query_scalar(
            "SELECT details FROM audit_event WHERE event_type = 'rbac.denied' AND details ->> 'scope' = 'global_pack_index' ORDER BY created DESC LIMIT 1",
        )
        .fetch_optional(&ctx.pool)
        .await?;
        if denial_details.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        denial_details.expect("global pack index denial audit")["reason"],
        "unconstrained_grant_required"
    );

    Ok(())
}

#[tokio::test]
async fn pack_index_update_waits_for_the_mutation_advisory_lock() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let standard_id: i64 =
        sqlx::query_scalar("SELECT id FROM pack_registry_index WHERE is_standard")
            .fetch_one(&ctx.pool)
            .await?;
    let mut lock_tx = ctx.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("pack_registry_index_mutation")
        .execute(&mut *lock_tx)
        .await?;

    let blocked = tokio::time::timeout(
        Duration::from_millis(200),
        ctx.put(
            &format!("/api/v1/pack-indices/{standard_id}"),
            json!({"name": "Serialized update"}),
            None,
        ),
    )
    .await;
    assert!(
        blocked.is_err(),
        "update bypassed the mutation advisory lock"
    );
    lock_tx.rollback().await?;

    let response = ctx
        .put(
            &format!("/api/v1/pack-indices/{standard_id}"),
            json!({"name": "Serialized update"}),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    Ok(())
}

#[tokio::test]
async fn standard_index_without_headers_does_not_require_encryption_key() -> Result<()> {
    let ctx = TestContext::new_without_registry_encryption_key()
        .await?
        .with_admin_auth()
        .await?;

    let standard_url: String =
        sqlx::query_scalar("SELECT url FROM pack_registry_index WHERE is_standard")
            .fetch_one(&ctx.pool)
            .await?;
    let response = ctx.get("/api/v1/pack-indices", None).await?;
    assert!(response.status().is_success());
    let body: serde_json::Value = response.json().await?;
    let standard = body["data"]
        .as_array()
        .and_then(|indices| indices.iter().find(|index| index["url"] == standard_url))
        .expect("standard index response");
    assert_eq!(standard["headers"], json!({}));

    let persisted: serde_json::Value =
        sqlx::query_scalar("SELECT headers FROM pack_registry_index WHERE is_standard")
            .fetch_one(&ctx.pool)
            .await?;
    assert_eq!(persisted, json!({}));

    Ok(())
}

#[tokio::test]
async fn selected_index_fetch_failures_are_visible_and_disabled_preview_requires_configure(
) -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let index = PackRegistryIndexRepository::create(
        &ctx.pool,
        CreatePackRegistryIndexInput {
            name: Some("Blocked local index".to_string()),
            url: "https://127.0.0.1:1/index.json".to_string(),
            position: None,
            enabled: false,
            headers: json!({}),
            source_headers: json!({}),
        },
    )
    .await?;
    let target = format!(
        "/api/v1/pack-indices/packs?registry_id={}&include_disabled=true",
        index.id
    );
    let response = ctx.get(&target, ctx.token()).await?;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: serde_json::Value = response.json().await?;
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Failed to fetch or validate"));
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("outbound-access policy"));
    assert!(
        body.get("data").is_none(),
        "fetch failure must not be reported as an empty successful index"
    );

    let response = ctx
        .get(
            &format!("/api/v1/pack-indices/packs?registry_id={}", index.id),
            ctx.token(),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let reader =
        register_pack_index_user(&ctx, json!([{"resource":"packs", "actions":["read"]}])).await?;
    let response = ctx.get(&target, Some(&reader)).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn successful_pack_index_mutations_emit_redacted_audits() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let create_secret = "create-registry-secret";
    let update_secret = "update-registry-secret";
    let source_secret = "source-registry-secret";
    let response = ctx
        .post(
            "/api/v1/pack-indices",
            json!({
                "name": "Audit registry",
                "url": "https://raw.githubusercontent.com/attune-system/index/audit-test/index.json",
                "headers": {"Authorization": create_secret},
                "source_headers": {
                    "https://artifacts.example.com": {"Authorization": source_secret}
                }
            }),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let body: serde_json::Value = response.json().await?;
    let id = body["data"]["id"].as_i64().expect("created registry id");
    assert_eq!(
        body["data"]["source_headers"]["https://artifacts.example.com"]["Authorization"],
        "[REDACTED]"
    );
    let stored = PackRegistryIndexRepository::find_by_id(&ctx.pool, id)
        .await?
        .unwrap();
    assert!(stored.source_headers["https://artifacts.example.com"].is_string());
    assert!(!stored.source_headers.to_string().contains(source_secret));
    assert!(
        body["data"]["headers"]["Authorization"] == "[REDACTED]",
        "registry authorization header was not redacted"
    );
    assert_eq!(
        body["data"]["url"],
        "https://raw.githubusercontent.com/attune-system/index/audit-test/index.json"
    );

    let response = ctx
        .put(
            &format!("/api/v1/pack-indices/{id}"),
            json!({
                "name": "Updated audit registry",
                "headers": {
                    "Authorization": "[REDACTED]",
                    "X-Api-Key": update_secret
                },
                "source_headers": {
                    "https://artifacts.example.com": {
                        "Authorization": "[REDACTED]",
                        "X-Api-Key": update_secret
                    }
                }
            }),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["data"]["source_headers"]["https://artifacts.example.com"]["Authorization"],
        "[REDACTED]"
    );
    assert_eq!(
        body["data"]["source_headers"]["https://artifacts.example.com"]["X-Api-Key"],
        "[REDACTED]"
    );
    let response = ctx
        .delete(&format!("/api/v1/pack-indices/{id}"), None)
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    ctx.flush_audit().await?;
    let events: Vec<(String, serde_json::Value)> = sqlx::query_as(
        r#"
        SELECT event_type, details
        FROM audit_event
        WHERE resource_type = 'pack_registry_index' AND resource_id = $1
        ORDER BY created, id
        "#,
    )
    .bind(id)
    .fetch_all(&ctx.pool)
    .await?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.0.as_str())
            .collect::<Vec<_>>(),
        vec![
            "pack.registry_index.created",
            "pack.registry_index.updated",
            "pack.registry_index.deleted"
        ]
    );
    for (_, details) in events {
        let serialized = details.to_string();
        assert!(!serialized.contains(create_secret));
        assert!(!serialized.contains(update_secret));
        assert!(!serialized.contains(source_secret));
        assert!(details.get("source_headers").is_none());
        assert!(details.get("headers").is_none());
        assert_eq!(details["headers_configured"], true);
        assert_eq!(details["url"], "https://raw.githubusercontent.com");
    }

    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn registry_id_only_loads_the_selected_enabled_managed_row() -> Result<()> {
    let ctx = TestContext::new_without_registry_encryption_key()
        .await?
        .with_admin_auth()
        .await?;
    let selected_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO pack_registry_index (name, url, position, enabled, headers)
        VALUES ('Selected', 'https://registry.attune.example.com/index.json', 10, TRUE, '{}'::jsonb)
        RETURNING id
        "#,
    )
    .fetch_one(&ctx.pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO pack_registry_index (name, url, position, enabled, headers)
        VALUES ('Unrelated broken secret', 'not-a-valid-url', 11, TRUE, '"not-ciphertext"'::jsonb)
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": "definitely_missing_pack",
                "registry_id": selected_id,
                "skip_tests": true,
                "skip_deps": true
            }),
            None,
        )
        .await?;
    let body = response.text().await?;
    assert!(!body.contains("encryption_key"));
    assert!(!body.contains("not-a-valid-url"));

    let browse = ctx
        .get(
            &format!("/api/v1/pack-indices/packs?registry_id={selected_id}"),
            None,
        )
        .await?;
    let browse_body = browse.text().await?;
    assert!(!browse_body.contains("encryption_key"));
    assert!(!browse_body.contains("not-a-valid-url"));

    let disabled_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO pack_registry_index (name, url, position, enabled, headers)
        VALUES ('Disabled', 'https://registry.attune.example.com/disabled.json', 12, FALSE, '{}'::jsonb)
        RETURNING id
        "#,
    )
    .fetch_one(&ctx.pool)
    .await?;
    let disabled = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": "missing", "registry_id": disabled_id}),
            None,
        )
        .await?;
    assert_eq!(disabled.status(), axum::http::StatusCode::BAD_REQUEST);
    let unknown = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": "missing", "registry_id": i64::MAX}),
            None,
        )
        .await?;
    assert_eq!(unknown.status(), axum::http::StatusCode::BAD_REQUEST);

    Ok(())
}

#[tokio::test]
async fn disabled_registry_preserves_outbound_host_denial_for_direct_installs() -> Result<()> {
    let ctx = TestContext::new_with_disabled_pack_registry()
        .await?
        .with_admin_auth()
        .await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": "https://github.com/attune-packs/ansible.git"}),
            None,
        )
        .await?;
    assert!(!response.status().is_success());
    let body: serde_json::Value = response.json().await?;
    assert!(body.to_string().contains("not explicitly approved"));

    Ok(())
}

#[tokio::test]
async fn direct_remote_install_requires_explicit_deployment_opt_in() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": "https://github.com/attacker/pack.git"}),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await?;
    assert!(body
        .to_string()
        .contains("allow_unverified_direct_remote_installs"));

    Ok(())
}

#[tokio::test]
async fn direct_remote_query_credentials_are_rejected_without_echo() -> Result<()> {
    let ctx = TestContext::new_with_unverified_direct_remote_installs()
        .await?
        .with_admin_auth()
        .await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": "https://github.com/attacker/pack.git?token=super-secret"}),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let body = response.text().await?;
    assert!(!body.contains("super-secret"));

    Ok(())
}

#[tokio::test]
async fn test_install_pack_from_local_directory() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create a test pack directory
    let pack_dir = create_test_pack_dir("local-test", "1.0.0")?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    // Install pack from local directory
    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    let status = response.status();
    let body_text = response.text().await?;

    if status != 200 {
        eprintln!("Pack installation failed with status {status}");
    }
    assert_eq!(status, 200, "Installation should succeed");

    let body: serde_json::Value = serde_json::from_str(&body_text)?;
    assert_eq!(body["data"]["pack"]["ref"], "local-test");
    assert_eq!(body["data"]["pack"]["version"], "1.0.0");
    assert_eq!(body["data"]["tests_skipped"], true);

    Ok(())
}

#[tokio::test]
async fn test_install_pack_with_dependency_validation_success() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // First, install a dependency pack
    let dep_pack_dir = create_test_pack_dir("core", "1.0.0")?;
    let dep_path = dep_pack_dir.path().to_string_lossy().to_string();

    ctx.post(
        "/api/v1/packs/install",
        json!({
            "source": dep_path,
            "force": false,
            "skip_tests": true,
            "skip_deps": true
        }),
        Some(token),
    )
    .await?;

    // Now install a pack that depends on it
    let pack_dir = create_pack_with_deps("dependent-pack", &["core"])?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": false  // Enable dependency validation
            }),
            Some(token),
        )
        .await?;

    assert_eq!(
        response.status(),
        200,
        "Installation should succeed when dependencies are met"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["data"]["pack"]["ref"], "dependent-pack");

    Ok(())
}

#[tokio::test]
async fn test_install_pack_with_missing_dependency_fails() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create a pack with an unmet dependency
    let pack_dir = create_pack_with_deps("dependent-pack", &["missing-pack"])?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": false  // Enable dependency validation
            }),
            Some(token),
        )
        .await?;

    let status = response.status();
    let diagnostic: serde_json::Value = response.json().await?;
    // Dependency validation uses the same 422 boundary as metadata validation.
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "Installation should fail when dependencies are missing"
    );

    let body = diagnostic;
    let error_msg = body["error"].as_str().unwrap();
    assert!(
        error_msg.contains("dependency validation failed") || error_msg.contains("missing-pack"),
        "Error should mention dependency validation failure"
    );

    Ok(())
}

#[tokio::test]
async fn test_register_pack_rolls_back_when_component_loading_fails() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pack_load_failure");

    // Confirm that the default temporary-source fixture policy rejects this
    // repository source before malformed component metadata is read.
    let denied = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path": fixture, "skip_tests": true}),
            ctx.token(),
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied: serde_json::Value = denied.json().await?;
    assert_eq!(
        denied["error"],
        "Local pack source is outside operator-approved roots"
    );
    // Trust only this immutable repository fixture, never the repository root.
    let ctx = ctx.with_local_source_roots(vec![fixture.clone()]).await?;

    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({
                "path": fixture.to_string_lossy(),
                "force": false,
                "skip_tests": true
            }),
            ctx.token(),
        )
        .await?;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await?;
    assert!(body["details"]["diagnostics"]
        .as_array()
        .is_some_and(|diagnostics| diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "metadata.invalid_yaml"
                && diagnostic["path"] == "caches/broken.yaml")));
    assert!(
        PackRepository::find_by_ref(&ctx.pool, "test_pack_load_failure")
            .await?
            .is_none(),
        "a failed component load must not leave a registered pack"
    );
    assert!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "test_pack_load_failure.preflight")
            .await?
            .is_none(),
        "cache definition preflight must run before any pack component mutation"
    );

    let existing_pack = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "test_pack_load_failure".to_string(),
            label: "Existing Pack".to_string(),
            description: None,
            version: "0.9.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    PermissionSetRepository::create(
        &ctx.pool,
        CreatePermissionSetInput {
            r#ref: "test_pack_load_failure.preflight".to_string(),
            pack: Some(existing_pack.id),
            pack_ref: Some(existing_pack.r#ref.clone()),
            label: Some("Existing Sentinel".to_string()),
            description: None,
            grants: json!([]),
        },
    )
    .await?;

    let reinstall_response = ctx
        .post(
            "/api/v1/packs/register",
            json!({
                "path": fixture.to_string_lossy(),
                "force": true,
                "skip_tests": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        reinstall_response.status(),
        axum::http::StatusCode::BAD_REQUEST
    );
    let persisted = PackRepository::find_by_ref(&ctx.pool, "test_pack_load_failure")
        .await?
        .expect("existing pack remains");
    assert_eq!(
        persisted.version, "0.9.0",
        "failed component loading must not publish staged pack metadata"
    );
    assert_eq!(
        persisted.active_release, None,
        "failed component loading must not activate a release"
    );
    assert!(
        PackReleaseRepository::list_by_pack(&ctx.pool, persisted.id)
            .await?
            .is_empty(),
        "release metadata and component projection must roll back together"
    );
    assert_eq!(
        PermissionSetRepository::find_by_ref(&ctx.pool, "test_pack_load_failure.preflight")
            .await?
            .expect("existing permission set remains")
            .label
            .as_deref(),
        Some("Existing Sentinel"),
        "cache definition preflight must prevent partial existing-pack component updates"
    );

    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn release_activation_failure_preserves_database_and_projection() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let first = create_test_pack_dir("activation_failure", "1.0.0")?;
    let installed = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": first.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(installed.status(), axum::http::StatusCode::OK);
    let before = PackRepository::find_by_ref(&ctx.pool, "activation_failure")
        .await?
        .expect("installed pack");
    let projection = ctx.test_packs_dir.join("activation_failure");
    let before_projection = fs::read_to_string(projection.join("pack.yaml"))?;

    sqlx::raw_sql(
        r#"
        CREATE FUNCTION reject_release_activation() RETURNS trigger AS $$
        BEGIN
            IF NEW.ref = 'activation_failure' THEN
                RAISE EXCEPTION 'injected release activation failure';
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER reject_release_activation
            BEFORE UPDATE OF active_release ON pack
            FOR EACH ROW EXECUTE FUNCTION reject_release_activation();
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let second = create_test_pack_dir("activation_failure", "2.0.0")?;
    let failed = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": second.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert!(!failed.status().is_success());

    let after = PackRepository::find_by_ref(&ctx.pool, "activation_failure")
        .await?
        .expect("previous pack remains");
    assert_eq!(after.version, before.version);
    assert_eq!(after.active_release, before.active_release);
    assert_eq!(
        fs::read_to_string(projection.join("pack.yaml"))?,
        before_projection
    );

    Ok(())
}

#[tokio::test]
async fn commit_failure_preserves_database_and_projection() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let first = create_test_pack_dir("commit_failure", "1.0.0")?;
    let installed = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": first.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(installed.status(), axum::http::StatusCode::OK);
    let before = PackRepository::find_by_ref(&ctx.pool, "commit_failure")
        .await?
        .expect("installed pack");
    let projection = ctx.test_packs_dir.join("commit_failure");
    let before_projection = fs::read_to_string(projection.join("pack.yaml"))?;

    sqlx::raw_sql(
        r#"
        CREATE FUNCTION reject_pack_activation_commit() RETURNS trigger AS $$
        BEGIN
            IF NEW.ref = 'commit_failure' THEN
                RAISE EXCEPTION 'injected pack activation commit failure';
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE CONSTRAINT TRIGGER reject_pack_activation_commit
            AFTER UPDATE ON pack
            DEFERRABLE INITIALLY DEFERRED
            FOR EACH ROW
            EXECUTE FUNCTION reject_pack_activation_commit();
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let second = create_test_pack_dir("commit_failure", "2.0.0")?;
    let failed = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": second.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert!(!failed.status().is_success());

    let after = PackRepository::find_by_ref(&ctx.pool, "commit_failure")
        .await?
        .expect("previous pack remains");
    assert_eq!(after.version, before.version);
    assert_eq!(after.active_release, before.active_release);
    assert_eq!(
        fs::read_to_string(projection.join("pack.yaml"))?,
        before_projection
    );

    Ok(())
}

#[tokio::test]
async fn test_install_pack_skip_deps_bypasses_validation() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create a pack with an unmet dependency
    let pack_dir = create_pack_with_deps("dependent-pack", &["missing-pack"])?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true  // Skip dependency validation
            }),
            Some(token),
        )
        .await?;

    // Should succeed because validation is skipped
    assert_eq!(
        response.status(),
        200,
        "Installation should succeed when validation is skipped"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["data"]["pack"]["ref"], "dependent-pack");

    Ok(())
}

#[tokio::test]
async fn test_install_pack_with_runtime_validation() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create a pack with reasonable runtime requirements
    let pack_dir = create_pack_with_runtime("runtime-test", Some("3.8"), None)?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": false  // Enable validation
            }),
            Some(token),
        )
        .await?;

    // Result depends on whether Python 3.8+ is available in test environment
    // We just verify the response is well-formed
    let status = response.status();
    assert!(
        status == 200 || status == 400,
        "Should either succeed or fail gracefully"
    );

    Ok(())
}

#[tokio::test]
async fn test_install_pack_metadata_tracking() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Install a pack
    let pack_dir = create_test_pack_dir("metadata-test", "1.0.0")?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();
    let original_checksum = calculate_directory_checksum(pack_dir.path())?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true,
                "absent_metadata_policy": "retain"
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await?;
    let pack_id = body["data"]["pack"]["id"].as_i64().unwrap();
    let install_id = body["data"]["install_id"].as_i64().unwrap();
    assert_eq!(body["data"]["install_status"], "succeeded");
    let provenance = &body["data"]["provenance"];
    assert_eq!(provenance["artifact_type"], "local_directory");
    assert_eq!(provenance["artifact_url"], pack_path);
    assert_eq!(provenance["registry_id"], serde_json::Value::Null);
    assert_eq!(provenance["registry_url"], serde_json::Value::Null);
    assert_eq!(provenance["fallback_occurred"], false);
    assert_eq!(provenance["checksum_verified"], false);

    let install_response = ctx
        .get(&format!("/api/v1/packs/install/{install_id}"), Some(token))
        .await?;
    assert_eq!(install_response.status(), 200);
    let install_body: serde_json::Value = install_response.json().await?;
    assert_eq!(install_body["data"]["status"], "succeeded");
    assert_eq!(install_body["data"]["absent_metadata_policy"], "retain");

    // Verify installation metadata was created
    let pack = PackRepository::find_by_id(&ctx.pool, pack_id)
        .await?
        .expect("Should have pack record");

    assert_eq!(pack.id, pack_id);
    assert_eq!(pack.source_type.as_deref(), Some("local_directory"));
    assert!(pack.source_url.is_some());
    assert!(pack.checksum.is_some());
    assert!(pack.installed_at.is_some());

    // Verify checksum matches
    let stored_checksum = pack.checksum.as_ref().unwrap();
    let canonical_checksum = format!("sha256:{original_checksum}");
    assert_eq!(stored_checksum, &canonical_checksum);
    assert_eq!(
        pack.installers["installation_provenance"]["artifact_url"],
        pack_path
    );
    assert_eq!(
        pack.installers["installation_provenance"]["checksum"],
        canonical_checksum
    );

    let mut audit_details = None;
    for _ in 0..40 {
        audit_details = sqlx::query_scalar(
            "SELECT details FROM audit_event WHERE event_type = 'pack.installed' AND resource_id = $1 ORDER BY created DESC LIMIT 1",
        )
        .bind(pack_id)
        .fetch_optional(&ctx.pool)
        .await?;
        if audit_details.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let audit_details: serde_json::Value = audit_details.expect("pack install audit event");
    assert_eq!(
        audit_details["provenance"]["artifact_type"],
        "local_directory"
    );
    assert_eq!(audit_details["provenance"]["checksum"], canonical_checksum);
    assert!(audit_details.get("headers").is_none());

    Ok(())
}

#[tokio::test]
async fn test_install_pack_force_reinstall() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    let pack_dir = create_test_pack_dir("force-test", "1.0.0")?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    // Install once
    let response1 = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": &pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response1.status(), 200);

    // Try to install again without force - should work but might replace
    let response2 = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": &pack_path,
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response2.status(), 200, "Force reinstall should succeed");

    // Verify pack exists
    let packs = PackRepository::list(&ctx.pool).await?;
    let force_test_packs: Vec<&Pack> = packs.iter().filter(|p| p.r#ref == "force-test").collect();
    assert_eq!(
        force_test_packs.len(),
        1,
        "Should have exactly one force-test pack"
    );

    Ok(())
}

#[tokio::test]
async fn force_install_still_attempts_candidate_tests() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let pack_dir = create_test_pack_dir("force-tested", "1.0.0")?;
    let mut pack_yaml = fs::read_to_string(pack_dir.path().join("pack.yaml"))?;
    pack_yaml.push_str(
        r#"
testing:
  enabled: true
  discovery:
    method: directory
    path: tests
  runners:
    shell:
      type: script
      entry_point: tests/run.sh
"#,
    );
    fs::write(pack_dir.path().join("pack.yaml"), pack_yaml)?;
    write_candidate_test_entrypoint(pack_dir.path())?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_dir.path().to_string_lossy(),
                "force": true,
                "skip_tests": false,
                "skip_deps": true
            }),
            None,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(PackRepository::find_by_ref(&ctx.pool, "force-tested")
        .await?
        .is_none());
    let installs = PackInstallRepository::new(ctx.pool.clone())
        .list_by_pack_ref("force-tested", 10, 0)
        .await?;
    assert_eq!(
        installs.first().map(|install| install.status.as_str()),
        Some("failed")
    );
    let failed_test_attempt = installs
        .iter()
        .find(|install| install.status == "failed")
        .expect("force install should retain its failed candidate test attempt");
    assert!(failed_test_attempt
        .error_message
        .as_deref()
        .is_some_and(|message| message.contains("publisher unavailable")));

    Ok(())
}

#[tokio::test]
async fn register_candidate_dispatch_failure_leaves_pack_unregistered() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let pack_dir = create_test_pack_dir("register-candidate", "1.0.0")?;
    let mut pack_yaml = fs::read_to_string(pack_dir.path().join("pack.yaml"))?;
    pack_yaml.push_str(
        r#"
testing:
  enabled: true
  discovery:
    method: directory
    path: tests
  runners:
    shell:
      type: script
      entry_point: tests/run.sh
"#,
    );
    fs::write(pack_dir.path().join("pack.yaml"), pack_yaml)?;
    write_candidate_test_entrypoint(pack_dir.path())?;

    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({
                "path": pack_dir.path().to_string_lossy(),
                "force": false,
                "skip_tests": false
            }),
            None,
        )
        .await?;

    assert_eq!(
        response.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(PackRepository::find_by_ref(&ctx.pool, "register-candidate")
        .await?
        .is_none());

    let install = PackInstallRepository::new(ctx.pool.clone())
        .find_latest_by_pack_ref("register-candidate")
        .await?
        .expect("candidate failure must be recorded");
    assert_eq!(install.status, "failed");
    assert!(install
        .error_message
        .as_deref()
        .unwrap()
        .contains("publisher unavailable"));
    let object = ctx
        .state
        .blob_store
        .head_version(
            &ObjectKey::new(install.candidate_object_key.unwrap())?,
            &attune_common::blob_store::ProviderVersion::from_stored(
                install.candidate_provider_version.unwrap(),
            )?,
        )
        .await?
        .expect("candidate object must be durable before dispatch");
    assert_eq!(Some(object.size as i64), install.candidate_archive_size);
    assert!(!ctx
        .test_packs_dir
        .join(format!(".pack-test-{}", install.id))
        .exists());

    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn candidate_archive_requires_active_assigned_attempt_credentials() -> Result<()> {
    let mut ctx = TestContext::new().await?;
    let backend = ctx.state.blob_store.clone();
    let result = exercise_candidate_archive_contract(&mut ctx, backend).await;
    ctx.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "requires PostgreSQL and the owned versioned S3 test harness"]
async fn candidate_archive_distributes_components_across_s3_api_replicas() -> Result<()> {
    use attune_common::blob_store::{ProviderVersion, S3BlobStore};
    let endpoint = std::env::var("ATTUNE_TEST_S3_ENDPOINT")?;
    let bucket = std::env::var("ATTUNE_TEST_S3_BUCKET")?;
    let owner_prefix = std::env::var("ATTUNE_TEST_S3_PREFIX")?;
    let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into());
    let prefix = format!("{owner_prefix}/pack-candidates/{}", uuid::Uuid::new_v4());
    let first = std::sync::Arc::new(S3BlobStore::new(
        &bucket,
        &region,
        &prefix,
        Some(&endpoint),
        None,
    )?);
    let second = std::sync::Arc::new(S3BlobStore::new(
        &bucket,
        &region,
        &prefix,
        Some(&endpoint),
        None,
    )?);
    first.preflight().await?;
    second.preflight().await?;
    let mut ctx = TestContext::new().await?;
    let mut source = (*ctx.state).clone();
    source.blob_store = first.clone();
    ctx.state = std::sync::Arc::new(source);
    let result = exercise_candidate_archive_contract(&mut ctx, second).await;
    // Delete only exact versions created in this test's unique object prefix.
    let cleanup: Result<()> = async {
        let installs = PackInstallRepository::new(ctx.pool.clone())
            .list_by_pack_ref("candidate-auth", 10, 0)
            .await?;
        for install in installs {
            if let (Some(key), Some(version)) = (
                install.candidate_object_key,
                install.candidate_provider_version,
            ) {
                first
                    .delete(
                        &ObjectKey::new(key)?,
                        &ProviderVersion::from_stored(version)?,
                    )
                    .await?;
            }
        }
        Ok(())
    }
    .await;
    ctx.cleanup().await?;
    cleanup?;
    result
}

async fn exercise_candidate_archive_contract(
    ctx: &mut TestContext,
    replica_backend: std::sync::Arc<dyn BlobStore>,
) -> Result<()> {
    let repo = PackInstallRepository::new(ctx.pool.clone());
    let attempt_secret = "candidate-attempt-secret";
    let install = repo
        .create("candidate-auth", "1.0.0", "install", None, None)
        .await?;
    let candidate_dir = ctx
        .test_packs_dir
        .join(format!(".pack-test-{}", install.id));
    fs::create_dir_all(&candidate_dir)?;
    fs::write(
        candidate_dir.join("pack.yaml"),
        "ref: candidate-auth\nversion: 1.0.0\n",
    )?;
    fs::create_dir(candidate_dir.join("actions"))?;
    fs::write(
        candidate_dir.join("actions/echo.py"),
        "print('candidate')\n",
    )?;
    let storage = attune_common::pack_registry::PackStorage::new(&ctx.test_packs_dir);
    let release = storage.publish_release(&candidate_dir, "candidate-auth", "1.0.0")?;
    let key = ObjectKey::new(format!("packs/candidates/{}.tar.gz", install.id))?;
    let (size, digest) = attune_common::blob_store::hash_file(&release.archive_path).await?;
    let object = ctx
        .state
        .blob_store
        .put(&key, body_from_file(&release.archive_path).await?, digest)
        .await?;
    let mut tx = ctx.pool.begin().await?;
    attune_common::repositories::object_maintenance::ObjectMaintenanceRepository::reserve_upload(
        &mut *tx,
        key.as_str(),
        "pack",
    )
    .await?;
    attune_common::repositories::object_maintenance::ObjectMaintenanceRepository::record_uploaded(
        &mut *tx,
        key.as_str(),
        object.provider_version.as_stored(),
        size as i64,
    )
    .await?;
    assert!(PackInstallRepository::attach_candidate_object(&mut tx, install.id, &object).await?);
    assert!(!PackInstallRepository::attach_candidate_object(&mut tx, install.id, &object).await?);
    tx.commit().await?;
    repo.claim_worker(
        install.id,
        42,
        Some(&hash_integration_token(attempt_secret)),
    )
    .await?
    .expect("pending attempt should be claimable");

    // Replica B shares only the database and object backend, not staging files.
    let replica_root = TempDir::new()?;
    let mut replica = (*ctx.state).clone();
    replica.blob_store = replica_backend;
    let mut config = (*replica.config).clone();
    config.packs_base_dir = replica_root.path().to_string_lossy().into_owned();
    replica.config = std::sync::Arc::new(config);
    ctx.app = attune_api::server::Server::new(std::sync::Arc::new(replica)).router();
    fs::remove_dir_all(&candidate_dir)?;

    let jwt = JwtConfig {
        secret: "test-secret-for-testing-only-not-secure".to_string(),
        access_token_expiration: 300,
        refresh_token_expiration: 3600,
    };
    let assigned_worker = generate_worker_token(1, "42", &jwt, None)?;
    let wrong_worker = generate_worker_token(1, "43", &jwt, None)?;
    let path = format!("/api/v1/internal/pack-installs/{}/archive", install.id);
    let candidate_headers = |secret: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-attune-pack-candidate-token",
            secret.parse().expect("valid test header"),
        );
        headers
    };

    ctx.get_with_headers(
        &path,
        Some(&assigned_worker),
        candidate_headers(attempt_secret),
    )
    .await?
    .assert_status(axum::http::StatusCode::OK);

    // Exercise both worker modes against replica B; neither may read staging.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let app = ctx.app.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
    });
    let workers = TempDir::new()?;
    let downloads: Result<()> = async {
        for mode in ["api", "volume"] {
            use attune_common::{
                artifact_transport::TransportMode, auth::WorkerTokenProvider,
                pack_transport::build_pack_transport_with_worker_token_provider,
            };
            let root = workers.path().join(mode);
            let candidates = root.join("runtime");
            let releases = root.join("packs");
            let mode = if mode == "volume" {
                TransportMode::Volume
            } else {
                TransportMode::Api
            };
            let transport = build_pack_transport_with_worker_token_provider(
                releases.to_str().unwrap(),
                candidates.to_str().unwrap(),
                Some(&url),
                Some(std::sync::Arc::new(WorkerTokenProvider::new(
                    1,
                    "42",
                    jwt.clone(),
                ))),
                &mode,
            )?;
            let candidate = transport
                .sync_pack_test_candidate("candidate-auth", install.id, Some(attempt_secret))
                .await?;
            assert_eq!(
                fs::read_to_string(candidate.join("actions/echo.py"))?,
                "print('candidate')\n"
            );
            assert!(candidate.starts_with(candidates.join(".pack-test-attempts")));
            assert!(!releases.exists());
        }
        Ok(())
    }
    .await;
    stop_tx.send(()).expect("server shutdown receiver");
    server.await??;
    downloads?;
    ctx.get_with_headers(
        &path,
        Some(&wrong_worker),
        candidate_headers(attempt_secret),
    )
    .await?
    .assert_status(axum::http::StatusCode::NOT_FOUND);
    ctx.get(&path, Some(&assigned_worker))
        .await?
        .assert_status(axum::http::StatusCode::FORBIDDEN);
    ctx.get_with_headers(
        &path,
        Some(&assigned_worker),
        candidate_headers("wrong-secret"),
    )
    .await?
    .assert_status(axum::http::StatusCode::NOT_FOUND);

    // A local staging tree without a durable object must never be a fallback.
    let missing = repo
        .create("missing-object", "1.0.0", "install", None, None)
        .await?;
    repo.claim_worker(
        missing.id,
        42,
        Some(&hash_integration_token(attempt_secret)),
    )
    .await?
    .expect("missing-object attempt is claimable");
    let local_only = replica_root
        .path()
        .join(format!(".pack-test-{}", missing.id));
    fs::create_dir(&local_only)?;
    fs::write(
        local_only.join("pack.yaml"),
        "ref: missing-object\nversion: 1.0.0\n",
    )?;
    ctx.get_with_headers(
        &format!("/api/v1/internal/pack-installs/{}/archive", missing.id),
        Some(&assigned_worker),
        candidate_headers(attempt_secret),
    )
    .await?
    .assert_status(axum::http::StatusCode::NOT_FOUND);

    sqlx::query("UPDATE pack_install SET started_at = NOW() - INTERVAL '8 hours' WHERE id = $1")
        .bind(install.id)
        .execute(&ctx.pool)
        .await?;
    ctx.get_with_headers(
        &path,
        Some(&assigned_worker),
        candidate_headers(attempt_secret),
    )
    .await?
    .assert_status(axum::http::StatusCode::NOT_FOUND);
    sqlx::query("UPDATE pack_install SET started_at = NOW() WHERE id = $1")
        .bind(install.id)
        .execute(&ctx.pool)
        .await?;

    repo.finish_running(
        install.id,
        attune_common::models::PackInstallStatus::Succeeded,
        None,
        None,
        None,
    )
    .await?
    .expect("running attempt should finish");
    ctx.get_with_headers(
        &path,
        Some(&assigned_worker),
        candidate_headers(attempt_secret),
    )
    .await?
    .assert_status(axum::http::StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn create_placement_write_failure_rolls_back_the_pack_row() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    sqlx::raw_sql(
        r#"
        CREATE FUNCTION reject_pack_placement_update() RETURNS trigger AS $$
        BEGIN
            RAISE EXCEPTION 'injected placement write failure';
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER reject_pack_placement_update
            BEFORE UPDATE OF worker_selector, worker_tolerations, worker_affinity ON pack
            FOR EACH ROW EXECUTE FUNCTION reject_pack_placement_update();
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let response = ctx
        .post(
            "/api/v1/packs",
            json!({
                "ref": "failed_create_placement",
                "label": "Failed placement",
                "version": "1.0.0",
                "worker_selector": {"region": "test"}
            }),
            None,
        )
        .await?;

    let status = response.status();
    let body = response.text().await?;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert!(body.contains("injected placement write failure"));
    assert!(
        PackRepository::find_by_ref(&ctx.pool, "failed_create_placement")
            .await?
            .is_none()
    );

    Ok(())
}

#[tokio::test]
async fn update_placement_write_failure_rolls_back_metadata() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "failed_update_placement".to_string(),
            label: "Original label".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    sqlx::raw_sql(
        r#"
        CREATE FUNCTION reject_pack_placement_update() RETURNS trigger AS $$
        BEGIN
            RAISE EXCEPTION 'injected placement write failure';
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER reject_pack_placement_update
            BEFORE UPDATE OF worker_selector, worker_tolerations, worker_affinity ON pack
            FOR EACH ROW EXECUTE FUNCTION reject_pack_placement_update();
        "#,
    )
    .execute(&ctx.pool)
    .await?;

    let response = ctx
        .put(
            "/api/v1/packs/failed_update_placement",
            json!({
                "label": "Changed label",
                "worker_selector": {"region": "test"}
            }),
            None,
        )
        .await?;

    let status = response.status();
    let body = response.text().await?;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert!(body.contains("injected placement write failure"));
    let pack = PackRepository::find_by_ref(&ctx.pool, "failed_update_placement")
        .await?
        .expect("existing pack");
    assert_eq!(pack.label, "Original label");

    Ok(())
}

#[tokio::test]
async fn install_only_permission_can_replace_another_users_pack_without_transferring_ownership(
) -> Result<()> {
    let ctx = TestContext::new().await?.with_pack_install_auth().await?;
    let pack_dir = create_test_pack_dir("replacement_guard", "2.0.0")?;
    let mut pack_yaml = fs::read_to_string(pack_dir.path().join("pack.yaml"))?;
    pack_yaml.push_str(
        r#"
testing:
  enabled: true
  discovery:
    method: directory
    path: tests
  runners:
    shell:
      type: script
      entry_point: tests/run.sh
"#,
    );
    fs::write(pack_dir.path().join("pack.yaml"), pack_yaml)?;
    write_candidate_test_entrypoint(pack_dir.path())?;
    let existing = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "replacement_guard".to_string(),
            label: "Existing pack".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;

    let owner_login = format!("primary_owner_{}", uuid::Uuid::new_v4().simple());
    let response = ctx.post("/auth/register", json!({
        "login": owner_login, "password": "TestPassword123!", "display_name": "Primary pack owner",
    }), None).await?;
    assert!(response.status().is_success());
    let owner = IdentityRepository::find_by_login(&ctx.pool, &owner_login)
        .await?
        .unwrap();
    PackRepository::set_installed_by(&ctx.pool, existing.id, owner.id).await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_dir.path().to_string_lossy(),
                "force": true,
                "skip_tests": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await?
    );
    let persisted = PackRepository::find_by_ref(&ctx.pool, "replacement_guard")
        .await?
        .expect("existing pack");
    assert_eq!(persisted.version, "2.0.0");
    assert_eq!(persisted.installed_by, Some(owner.id));
    ctx.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn register_activates_an_immutable_source_snapshot() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let pack_dir = create_test_pack_dir("register_snapshot", "1.0.0")?;

    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({
                "path": pack_dir.path().to_string_lossy(),
                "force": false,
                "skip_tests": false
            }),
            None,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);

    fs::write(
        pack_dir.path().join("pack.yaml"),
        "ref: register_snapshot\nversion: 9.9.9\n",
    )?;
    let active_yaml = fs::read_to_string(
        ctx.test_packs_dir
            .join("register_snapshot")
            .join("pack.yaml"),
    )?;
    assert!(active_yaml.contains("version: 1.0.0"));
    assert!(!active_yaml.contains("version: 9.9.9"));

    Ok(())
}

#[tokio::test]
async fn force_reinstall_attributes_previously_ownerless_pack_to_the_caller() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let pack_dir = create_test_pack_dir("ownership_guard", "2.0.0")?;
    PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "ownership_guard".to_string(),
            label: "Existing ownerless pack".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({"custom_installer": {"enabled": true}}),
        },
    )
    .await?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_dir.path().to_string_lossy(),
                "force": true,
                "skip_tests": true
            }),
            None,
        )
        .await?;
    assert!(response.status().is_success());
    let persisted = PackRepository::find_by_ref(&ctx.pool, "ownership_guard")
        .await?
        .expect("reinstalled pack");
    assert_eq!(persisted.version, "2.0.0");
    let identity = validate_token(
        ctx.token().unwrap(),
        &JwtConfig {
            secret: ctx.state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 300,
            refresh_token_expiration: 3600,
        },
    )?
    .sub
    .parse::<i64>()?;
    assert_eq!(persisted.installed_by, Some(identity));
    assert_eq!(persisted.installers["custom_installer"]["enabled"], true);
    assert!(persisted.installers["installation_provenance"].is_object());
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn test_install_pack_storage_path_created() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    let pack_dir = create_test_pack_dir("storage-test", "2.3.4")?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await?;
    let pack_id = body["data"]["pack"]["id"].as_i64().unwrap();

    // Verify installation metadata has storage path
    let pack = PackRepository::find_by_id(&ctx.pool, pack_id)
        .await?
        .expect("Should have pack record");

    let storage_path = pack
        .storage_path
        .as_ref()
        .expect("Should have storage path");
    assert!(
        storage_path.contains("/.releases/sha256/"),
        "Storage path should identify an immutable release"
    );
    assert!(
        storage_path.ends_with("/pack"),
        "Storage path should point to the release file tree"
    );

    // Note: We can't verify the actual filesystem without knowing the config path
    // but we verify the path structure is correct

    Ok(())
}

#[tokio::test]
async fn test_install_pack_invalid_source() -> Result<()> {
    let approved = TempDir::new()?;
    let ctx = TestContext::new()
        .await?
        .with_admin_auth()
        .await?
        .with_local_source_roots(vec![approved.path().into()])
        .await?;
    let token = ctx.token().unwrap();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": approved.path().join("missing"),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "A path must resolve inside an approved root"
    );

    let body: serde_json::Value = response.json().await?;
    assert!(body["error"].is_string(), "Should have error message");

    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn test_install_pack_missing_pack_yaml() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create directory without pack.yaml
    let temp_dir = TempDir::new()?;
    fs::write(temp_dir.path().join("readme.txt"), "No pack.yaml here")?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": temp_dir.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response.status(), 400, "Should fail with bad request");

    let body: serde_json::Value = response.json().await?;
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("pack.yaml"),
        "Error should mention pack.yaml"
    );

    Ok(())
}

#[tokio::test]
async fn test_install_pack_invalid_pack_yaml() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Create pack.yaml with invalid content
    let temp_dir = TempDir::new()?;
    fs::write(temp_dir.path().join("pack.yaml"), "invalid: yaml: content:")?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": temp_dir.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    // Should fail with error status
    assert!(response.status().is_client_error() || response.status().is_server_error());

    Ok(())
}

#[tokio::test]
async fn test_install_pack_without_auth_fails() -> Result<()> {
    let ctx = TestContext::new().await?; // No auth

    let pack_dir = create_test_pack_dir("auth-test", "1.0.0")?;
    let pack_path = pack_dir.path().to_string_lossy().to_string();

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_path,
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            None, // No token
        )
        .await?;

    assert_eq!(response.status(), 401, "Should require authentication");

    Ok(())
}

#[tokio::test]
async fn test_multiple_pack_installations() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Install multiple packs
    for i in 1..=3 {
        let pack_dir = create_test_pack_dir(&format!("multi-pack-{}", i), "1.0.0")?;
        let pack_path = pack_dir.path().to_string_lossy().to_string();

        let response = ctx
            .post(
                "/api/v1/packs/install",
                json!({
                    "source": pack_path,
                    "force": false,
                    "skip_tests": true,
                    "skip_deps": true
                }),
                Some(token),
            )
            .await?;

        assert_eq!(
            response.status(),
            200,
            "Pack {} installation should succeed",
            i
        );
    }

    // Verify all packs are installed
    let packs = <PackRepository as List>::list(&ctx.pool).await?;
    let multi_packs: Vec<&Pack> = packs
        .iter()
        .filter(|p| p.r#ref.starts_with("multi-pack-"))
        .collect();

    assert_eq!(
        multi_packs.len(),
        3,
        "Should have 3 multi-pack installations"
    );

    Ok(())
}

#[tokio::test]
async fn test_install_pack_version_upgrade() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let token = ctx.token().unwrap();

    // Install version 1.0.0
    let pack_dir_v1 = create_test_pack_dir("version-test", "1.0.0")?;
    let response1 = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_dir_v1.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response1.status(), 200);

    // Install version 2.0.0 with force
    let pack_dir_v2 = create_test_pack_dir("version-test", "2.0.0")?;
    let response2 = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": pack_dir_v2.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            Some(token),
        )
        .await?;

    assert_eq!(response2.status(), 200);

    let body: serde_json::Value = response2.json().await?;
    assert_eq!(
        body["data"]["pack"]["version"], "2.0.0",
        "Should be upgraded to version 2.0.0"
    );

    Ok(())
}

#[tokio::test]
async fn pack_releases_reject_conflicting_versions_and_preserve_previous_bytes() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let first = create_test_pack_dir("immutable-version", "1.0.0")?;

    let response = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": first.path().to_string_lossy(),
                "force": false,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let pack = PackRepository::find_by_ref(&ctx.pool, "immutable-version")
        .await?
        .expect("installed pack");
    let first_release =
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "immutable-version")
            .await?
            .expect("active release");
    assert_eq!(pack.active_release, Some(first_release.id));
    assert_eq!(first_release.digest.len(), 64);
    assert_eq!(first_release.manifest["version"], "1.0.0");
    assert_eq!(
        first_release.object_key.as_deref(),
        Some(format!("packs/blobs/sha256/{}.tar.gz", first_release.digest).as_str())
    );
    assert!(first_release
        .provider_version
        .as_deref()
        .is_some_and(|version| version.starts_with("e:")));
    assert!(first_release.archive_size > 0);

    let jwt = JwtConfig {
        secret: "test-secret-for-testing-only-not-secure".to_string(),
        access_token_expiration: 300,
        refresh_token_expiration: 3600,
    };
    let worker = generate_worker_token(1, "42", &jwt, None)?;
    let archive = ctx
        .get(
            &format!(
                "/api/v1/internal/pack-releases/{}/archive",
                first_release.id
            ),
            Some(&worker),
        )
        .await?;
    assert_eq!(archive.status(), axum::http::StatusCode::OK);
    let archive = archive.bytes().await?;
    assert_eq!(archive.len() as i64, first_release.archive_size);
    assert_eq!(hex::encode(Sha256::digest(&archive)), first_release.digest);

    let republished = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": first.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(republished.status(), axum::http::StatusCode::OK);
    assert_eq!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "immutable-version")
            .await?
            .expect("republished active release")
            .id,
        first_release.id,
        "moving identical bytes must not change release selection"
    );

    fs::write(first.path().join("test.py"), "print('different bytes')\n")?;
    let conflict = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": first.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(conflict.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(
        PackRepository::find_by_ref(&ctx.pool, "immutable-version")
            .await?
            .expect("pack remains active")
            .active_release,
        Some(first_release.id)
    );

    let second = create_test_pack_dir("immutable-version", "2.0.0")?;
    fs::write(second.path().join("test.py"), "print('second release')\n")?;
    let upgraded = ctx
        .post(
            "/api/v1/packs/install",
            json!({
                "source": second.path().to_string_lossy(),
                "force": true,
                "skip_tests": true,
                "skip_deps": true
            }),
            ctx.token(),
        )
        .await?;
    assert_eq!(upgraded.status(), axum::http::StatusCode::OK);

    let releases = PackReleaseRepository::list_by_pack(&ctx.pool, pack.id).await?;
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].object_key, first_release.object_key);
    assert!(std::path::Path::new(&first_release.content_path)
        .join("pack.yaml")
        .is_file());
    assert_ne!(releases[0].digest, releases[1].digest);

    Ok(())
}

// Scoped deployment tests supply their own archive bytes. Local host reads have
// separate operator authority and are covered by local_source_ingestion_*.
async fn upload_registration_fixture(
    ctx: &TestContext,
    request: serde_json::Value,
    token: Option<&str>,
) -> Result<helpers::TestResponse> {
    upload_test_pack_with_token(
        ctx,
        std::path::Path::new(request["path"].as_str().unwrap()),
        request["force"].as_bool().unwrap_or(false),
        token.unwrap(),
    )
    .await
}

async fn upload_test_pack(
    ctx: &TestContext,
    source: &std::path::Path,
    force: bool,
) -> Result<helpers::TestResponse> {
    upload_test_pack_with_token(ctx, source, force, ctx.token().unwrap()).await
}

async fn upload_test_pack_with_token(
    ctx: &TestContext,
    source: &std::path::Path,
    force: bool,
    token: &str,
) -> Result<helpers::TestResponse> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut archive = tar::Builder::new(gzip);
    archive.append_dir_all(".", source)?;
    let archive = archive.into_inner()?.finish()?;
    let boundary = "attune-dev-version-test";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"force\"\r\n\r\n{force}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"skip_tests\"\r\n\r\ntrue\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"republish\"\r\n\r\n{{\"mode\":\"on\"}}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"pack\"; filename=\"pack.tar.gz\"\r\n\
         Content-Type: application/gzip\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&archive);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/packs/upload")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::from(body))?;
    Ok(helpers::TestResponse::new(
        ctx.app.clone().oneshot(request).await?,
    ))
}

#[tokio::test]
async fn dev_version_republish_applies_to_install_upload_and_registration() -> Result<()> {
    let ctx = TestContext::new_with_dev_version_republish()
        .await?
        .with_admin_auth()
        .await?;
    let source = create_test_pack_dir("dev-version", "1.2.3-dev")?;
    let installed = ctx.post(
        "/api/v1/packs/install",
        json!({"source": source.path().to_str().unwrap(), "skip_tests": true, "skip_deps": true}),
        ctx.token(),
    ).await?;
    assert_eq!(installed.status(), StatusCode::OK);
    let first = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "dev-version")
        .await?
        .unwrap();

    fs::write(
        source.path().join("test.py"),
        "print('second dev release')\n",
    )?;
    let no_force = upload_test_pack(&ctx, source.path(), false).await?;
    assert_eq!(no_force.status(), StatusCode::CONFLICT);
    let uploaded = upload_test_pack(&ctx, source.path(), true).await?;
    assert_eq!(uploaded.status(), StatusCode::CREATED);
    let second = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "dev-version")
        .await?
        .unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.digest, second.digest);
    assert_eq!(first.version, second.version);

    let repeated = upload_test_pack(&ctx, source.path(), true).await?;
    assert_eq!(repeated.status(), StatusCode::CREATED);
    assert_eq!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "dev-version")
            .await?
            .unwrap()
            .id,
        second.id,
    );

    fs::write(
        source.path().join("test.py"),
        "print('third dev release')\n",
    )?;
    let registered = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path": source.path().to_str().unwrap(), "force": true, "skip_tests": true}),
            ctx.token(),
        )
        .await?;
    assert_eq!(registered.status(), StatusCode::CREATED);
    let third = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "dev-version")
        .await?
        .unwrap();
    assert_ne!(second.id, third.id);
    assert_eq!(third.version, "1.2.3-dev");
    assert_eq!(
        PackReleaseRepository::list_by_pack(&ctx.pool, first.pack)
            .await?
            .len(),
        3
    );
    assert_eq!(
        fs::read_to_string(std::path::Path::new(&second.content_path).join("test.py"))?,
        "print('second dev release')\n",
    );
    let original = PackReleaseRepository::find_by_id(&ctx.pool, first.id)
        .await?
        .unwrap();
    assert_eq!(original.digest, first.digest);
    assert_eq!(original.content_path, first.content_path);
    let mut stored = ctx
        .state
        .blob_store
        .get_pinned(
            &ObjectKey::new(first.object_key.unwrap())?,
            &attune_common::blob_store::ProviderVersion::from_stored(
                first.provider_version.unwrap(),
            )?,
            first.archive_size as u64,
            hex::decode(&first.digest)?.try_into().unwrap(),
            None,
        )
        .await?;
    let mut archive = Vec::new();
    while let Some(chunk) = stored.next().await {
        archive.extend_from_slice(&chunk?);
    }
    assert_eq!(archive.len() as i64, first.archive_size);
    assert_eq!(hex::encode(Sha256::digest(&archive)), first.digest);
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn dev_version_republish_cannot_be_enabled_by_an_upload_or_force() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let source = create_test_pack_dir("strict-dev-version", "1.2.3-dev")?;
    assert_eq!(
        upload_test_pack(&ctx, source.path(), false).await?.status(),
        StatusCode::CREATED
    );
    let original = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "strict-dev-version")
        .await?
        .unwrap();
    fs::write(
        source.path().join("test.py"),
        "print('changed dev bytes')\n",
    )?;
    let conflict = upload_test_pack(&ctx, source.path(), true).await?;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "strict-dev-version")
            .await?
            .unwrap()
            .id,
        original.id,
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn dev_version_republish_still_rejects_other_duplicate_versions() -> Result<()> {
    let ctx = TestContext::new_with_dev_version_republish()
        .await?
        .with_admin_auth()
        .await?;
    for (index, version) in ["1.2.3", "1.2.3-rc", "1.2.3-dev.1", "1.2.3-dev+build"]
        .iter()
        .enumerate()
    {
        let pack_ref = format!("strict-other-version-{index}");
        let source = create_test_pack_dir(&pack_ref, version)?;
        assert_eq!(
            upload_test_pack(&ctx, source.path(), false).await?.status(),
            StatusCode::CREATED
        );
        fs::write(source.path().join("test.py"), "print('changed bytes')\n")?;
        let conflict = upload_test_pack(&ctx, source.path(), true).await?;
        assert_eq!(conflict.status(), StatusCode::CONFLICT, "{version}");
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn pack_republish_on_allows_changed_stable_versions() -> Result<()> {
    let ctx = TestContext::new_with_pack_republish(PackRepublishConfig {
        mode: PackRepublishMode::On,
        ..Default::default()
    })
    .await?
    .with_admin_auth()
    .await?;
    let source = create_test_pack_dir("republish-stable", "1.2.3")?;
    assert_eq!(
        upload_test_pack(&ctx, source.path(), false).await?.status(),
        StatusCode::CREATED
    );
    let first = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "republish-stable")
        .await?
        .unwrap();
    fs::write(
        source.path().join("test.py"),
        "print('changed stable bytes')\n",
    )?;
    assert_eq!(
        upload_test_pack(&ctx, source.path(), true).await?.status(),
        StatusCode::CREATED
    );
    let second = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "republish-stable")
        .await?
        .unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.digest, second.digest);
    assert_eq!(second.version, "1.2.3");
    assert_eq!(
        PackReleaseRepository::find_by_id(&ctx.pool, first.id)
            .await?
            .unwrap()
            .digest,
        first.digest,
    );
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn pack_republish_custom_suffix_replaces_the_default_suffix() -> Result<()> {
    let ctx = TestContext::new_with_pack_republish(PackRepublishConfig {
        mode: PackRepublishMode::Suffix,
        suffix: "-snapshot".to_string(),
    })
    .await?
    .with_admin_auth()
    .await?;
    for (index, version, allowed) in [
        (0, "1.2.3-snapshot", true),
        (1, "1.2.3-dev", false),
        (2, "1.2.3", false),
    ] {
        let pack_ref = format!("custom-suffix-{index}");
        let source = create_test_pack_dir(&pack_ref, version)?;
        assert_eq!(
            upload_test_pack(&ctx, source.path(), false).await?.status(),
            StatusCode::CREATED
        );
        let first = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, &pack_ref)
            .await?
            .unwrap();
        fs::write(
            source.path().join("test.py"),
            "print('changed custom suffix bytes')\n",
        )?;
        let republished = upload_test_pack(&ctx, source.path(), true).await?;
        assert_eq!(
            republished.status(),
            if allowed {
                StatusCode::CREATED
            } else {
                StatusCode::CONFLICT
            },
            "{version}"
        );
        let active = PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, &pack_ref)
            .await?
            .unwrap();
        assert_eq!(active.id != first.id, allowed, "{version}");
        assert_eq!(active.version, version);
    }
    ctx.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn legacy_pack_upgrade_requires_api_readmission_without_blocking_platform_readiness(
) -> Result<()> {
    let ctx = TestContext::new().await?;
    attune_common::repositories::platform_catalog::PlatformCatalogRepository::reconcile(&ctx.pool)
        .await?;
    let source = ctx.test_packs_dir.join("core");
    fs::create_dir(&source)?;
    fs::write(
        source.join("pack.yaml"),
        "ref: core\nname: Core\nversion: 1.2.3\n",
    )?;
    fs::write(source.join("run.sh"), "#!/bin/sh\necho legacy\n")?;

    let pack = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "core".to_string(),
            label: "Core".to_string(),
            description: None,
            version: "1.2.3".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    let runtime = RuntimeRepository::create(
        &ctx.pool,
        CreateRuntimeInput {
            r#ref: "core.legacy_native".to_string(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            description: None,
            name: "native".to_string(),
            aliases: Vec::new(),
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
            r#ref: "core.legacy_timer".to_string(),
            pack: Some(pack.id),
            pack_ref: Some(pack.r#ref.clone()),
            label: "Legacy timer".to_string(),
            description: None,
            entrypoint: "run.sh".to_string(),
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
    let metadata_only_ready = ctx.get("/health/ready", None).await?;
    assert_eq!(metadata_only_ready.status(), axum::http::StatusCode::OK);

    let blob_store = FilesystemBlobStore::new(ctx.test_packs_dir.join("blobs"))?;
    let report =
        upgrade_legacy_pack_releases(&ctx.pool, &blob_store, ctx.test_packs_dir.as_path()).await?;
    assert!(report.upgraded.is_empty());
    assert_eq!(report.failures.len(), 1);
    assert!(report.failures[0].error.contains("readmission"));
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "core")
            .await?
            .is_none()
    );
    assert_eq!(
        PlatformCatalogRepository::origin_by_id(
            &ctx.pool,
            ManagedComponentKind::Sensor,
            sensor.id,
        )
        .await?,
        Some(ManagementOrigin::Pack {
            pack_id: pack.id,
            release_id: None,
        })
    );

    let ready = ctx.get("/health/ready", None).await?;
    assert_eq!(ready.status(), axum::http::StatusCode::OK);

    fs::write(
        source.join("pack.yaml"),
        "ref: core\nname: Core\nversion: 1.2.4\n",
    )?;
    fs::write(source.join("run.sh"), "#!/bin/sh\necho upgraded\n")?;
    sqlx::query("UPDATE pack SET version = '1.2.4' WHERE ref = 'core'")
        .execute(&ctx.pool)
        .await?;
    let stale_release_ready = ctx.get("/health/ready", None).await?;
    assert_eq!(stale_release_ready.status(), axum::http::StatusCode::OK);

    let report =
        upgrade_legacy_pack_releases(&ctx.pool, &blob_store, ctx.test_packs_dir.as_path()).await?;
    assert!(report.upgraded.is_empty());
    assert_eq!(report.failures.len(), 1);
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "core")
            .await?
            .is_none()
    );

    let upgraded_ready = ctx.get("/health/ready", None).await?;
    assert_eq!(upgraded_ready.status(), axum::http::StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn missing_legacy_pack_bytes_fail_closed_without_a_fake_release() -> Result<()> {
    let ctx = TestContext::new().await?;
    attune_common::repositories::platform_catalog::PlatformCatalogRepository::reconcile(&ctx.pool)
        .await?;
    let pack = PackRepository::create(
        &ctx.pool,
        CreatePackInput {
            r#ref: "missing-legacy".to_string(),
            label: "Missing Legacy".to_string(),
            description: None,
            version: "1.0.0".to_string(),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: Vec::new(),
            runtime_deps: Vec::new(),
            dependencies: Vec::new(),
            is_standard: false,
            installers: json!({}),
        },
    )
    .await?;
    PackRepository::update_installation_metadata(
        &ctx.pool,
        pack.id,
        "local".to_string(),
        None,
        None,
        None,
        false,
        None,
        "api".to_string(),
        ctx.test_packs_dir
            .join("missing-legacy")
            .to_string_lossy()
            .into_owned(),
    )
    .await?;
    let blob_store = FilesystemBlobStore::new(ctx.test_packs_dir.join("blobs"))?;
    let report =
        upgrade_legacy_pack_releases(&ctx.pool, &blob_store, ctx.test_packs_dir.as_path()).await?;
    assert!(report.upgraded.is_empty());
    assert_eq!(report.failures.len(), 1);
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "missing-legacy")
            .await?
            .is_none()
    );

    let response = ctx.get("/health/ready", None).await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn local_source_ingestion_requires_operator_roots_and_global_authority() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let source = create_test_pack_dir("local_confinement", "1.0.0")?;
    assert!(attune_common::config::PacksConfig::default()
        .local_source_roots
        .is_empty());
    let ctx = ctx.with_local_source_roots(Vec::new()).await?;
    assert_eq!(
        ctx.post(
            "/api/v1/packs/register",
            json!({"path": source.path(), "skip_tests": true}),
            ctx.token()
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let archive_root = TempDir::new()?;
    let archive_path = archive_root.path().join("local.tar.gz");
    let gzip = flate2::write::GzEncoder::new(
        fs::File::create(&archive_path)?,
        flate2::Compression::default(),
    );
    let mut archive = tar::Builder::new(gzip);
    archive.append_dir_all(".", source.path())?;
    archive.into_inner()?.finish()?;
    assert_eq!(
        ctx.post(
            "/api/v1/packs/install",
            json!({"source":archive_path, "skip_tests":true}),
            ctx.token()
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let approved = TempDir::new()?;
    let ctx = ctx
        .with_local_source_roots(vec![approved.path().into()])
        .await?;
    let token = ctx.token.as_deref();
    for (route, body) in [
        (
            "/api/v1/packs/register",
            json!({"path": source.path(), "skip_tests": true}),
        ),
        (
            "/api/v1/packs/register-batch",
            json!({"pack_paths": [source.path()], "skip_tests": true}),
        ),
        (
            "/api/v1/packs/install",
            json!({"source": source.path(), "skip_tests": true}),
        ),
    ] {
        assert_eq!(
            ctx.post(route, body, token).await?.status(),
            StatusCode::FORBIDDEN,
            "{route}"
        );
    }
    let missing = approved.path().join("missing");
    let denied = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": missing, "no_registry": true}),
            token,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let downloaded: serde_json::Value = ctx
        .post(
            "/api/v1/packs/download",
            json!({"packs":[source.path(), missing]}),
            token,
        )
        .await?
        .json()
        .await?;
    assert_eq!(downloaded["data"]["success_count"], 0);
    assert_eq!(downloaded["data"]["failure_count"], 2);
    let failures = downloaded["data"]["failed_packs"].as_array().unwrap();
    assert_eq!(failures[0]["error"], failures[1]["error"]);
    assert!(failures[0]["error"]
        .as_str()
        .unwrap()
        .contains("operator-approved roots"));
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "local_confinement")
            .await?
            .is_none()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source.path(), approved.path().join("escape"))?;
        assert_eq!(
            ctx.post(
                "/api/v1/packs/register",
                json!({"path": approved.path().join("escape"), "skip_tests":true}),
                token
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    let ctx = ctx
        .with_local_source_roots(vec![source.path().into()])
        .await?;
    let editor = register_pack_index_user(&ctx, json!([{"resource":"packs", "actions":["install"], "constraints":{"refs":["local_confinement"]}}])).await?;
    for path in [source.path(), &source.path().join("missing")] {
        let denied = ctx
            .post(
                "/api/v1/packs/install",
                json!({"source": path}),
                Some(&editor),
            )
            .await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(denied.text().await?.contains("unconstrained"));
    }
    assert_eq!(
        ctx.post(
            "/api/v1/packs/register",
            json!({"path":source.path(), "skip_tests":true}),
            Some(&editor)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "local_confinement")
            .await?
            .is_none()
    );
    let response = ctx
        .post(
            "/api/v1/packs/register",
            json!({"path":source.path(), "skip_tests":true}),
            ctx.token.as_deref(),
        )
        .await?;
    assert!(response.status().is_success(), "{}", response.text().await?);
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "local_confinement")
            .await?
            .is_some()
    );
    let ctx = ctx
        .with_local_source_roots(vec![archive_root.path().into()])
        .await?;
    let installed = ctx
        .post(
            "/api/v1/packs/install",
            json!({"source": archive_path, "force":true, "skip_tests":true, "skip_deps":true}),
            ctx.token(),
        )
        .await?;
    assert!(
        installed.status().is_success(),
        "{}",
        installed.text().await?
    );
    // Reinstalling identical archive bytes reuses the immutable release.
    let pack = PackRepository::find_by_ref(&ctx.pool, "local_confinement")
        .await?
        .unwrap();
    assert_eq!(
        PackReleaseRepository::list_by_pack(&ctx.pool, pack.id)
            .await?
            .len(),
        1
    );
    ctx.cleanup().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn host_pack_inspection_confines_all_paths_and_preserves_read_authority() -> Result<()> {
    let ctx = TestContext::new().await?.with_admin_auth().await?;
    let approved = TempDir::new()?;
    let outside = create_test_pack_dir("outside_inspection", "1.0.0")?;
    let allowed = approved.path().join("allowed");
    fs::create_dir(&allowed)?;
    fs::write(allowed.join("pack.yaml"), "ref: allowed_inspection\nversion: 1.0.0\npython: '3.11'\ndependencies: [missing_inspection@1.0.0]\n")?;
    fs::write(allowed.join("requirements.txt"), "")?;
    let reader =
        register_pack_index_user(&ctx, json!([{"resource":"packs","actions":["read"]}])).await?;
    let installer =
        register_pack_index_user(&ctx, json!([{"resource":"packs","actions":["install"]}])).await?;
    let ctx = ctx.with_local_source_roots(Vec::new()).await?;
    for (route, token) in [("dependencies", &reader), ("build-envs", &installer)] {
        assert_eq!(
            ctx.post(
                &format!("/api/v1/packs/{route}"),
                json!({"pack_paths":[allowed]}),
                Some(token)
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    let ctx = ctx
        .with_local_source_roots(vec![approved.path().into()])
        .await?;
    std::os::unix::fs::symlink(outside.path(), approved.path().join("escape"))?;
    let manifest_escape = approved.path().join("manifest-escape");
    fs::create_dir(&manifest_escape)?;
    std::os::unix::fs::symlink(
        outside.path().join("pack.yaml"),
        manifest_escape.join("pack.yaml"),
    )?;
    let traversal = approved
        .path()
        .join("..")
        .join(outside.path().file_name().unwrap());
    for (route, token) in [("dependencies", &reader), ("build-envs", &installer)] {
        for paths in [
            json!([outside.path()]), // Absolute outside path.
            json!([traversal]),
            json!([approved.path().join("escape")]),
            json!([manifest_escape]),
            json!([allowed, outside.path()]), // No partial success/probes.
            json!([outside.path(), allowed]),
        ] {
            let response = ctx
                .post(
                    &format!("/api/v1/packs/{route}"),
                    json!({"pack_paths":paths}),
                    Some(token),
                )
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{route}");
            let body: serde_json::Value = response.json().await?;
            assert!(
                body.get("data").is_none(),
                "no partial metadata or detection result"
            );
        }
        for name in ["requirements.txt", "package.json", "venv", "node_modules"] {
            let probe = approved.path().join(format!("{route}-link-{name}"));
            fs::create_dir(&probe)?;
            fs::write(
                probe.join("pack.yaml"),
                fs::read(allowed.join("pack.yaml"))?,
            )?;
            std::os::unix::fs::symlink(outside.path(), probe.join(name))?;
            assert_eq!(
                ctx.post(
                    &format!("/api/v1/packs/{route}"),
                    json!({"pack_paths":[probe]}),
                    Some(token)
                )
                .await?
                .status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    let response = ctx
        .post(
            "/api/v1/packs/dependencies",
            json!({"pack_paths":[allowed]}),
            Some(&reader),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["data"]["analyzed_packs"][0]["pack_ref"],
        "allowed_inspection"
    );
    assert_eq!(
        body["data"]["missing_dependencies"][0]["pack_ref"],
        "missing_inspection"
    );
    assert_eq!(
        ctx.post(
            "/api/v1/packs/build-envs",
            json!({"pack_paths":[allowed]}),
            Some(&reader)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ctx.post(
            "/api/v1/packs/dependencies",
            json!({"pack_paths":[allowed]}),
            Some(&installer)
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let response = ctx
        .post(
            "/api/v1/packs/build-envs",
            json!({"pack_paths":[allowed], "skip_nodejs":true}),
            Some(&installer),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["data"]["built_environments"][0]["pack_ref"],
        "allowed_inspection"
    );
    // Detection only: no environment installation or release publication.
    assert!(!allowed.join("venv").exists());
    assert!(!allowed.join("node_modules").exists());
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "allowed_inspection")
            .await?
            .is_none()
    );
    assert!(
        PackReleaseRepository::find_active_by_pack_ref(&ctx.pool, "outside_inspection")
            .await?
            .is_none()
    );

    // Upload remains independent of source approval. An operator may then
    // explicitly approve its installed projection for metadata inspection.
    let uploaded = create_test_pack_dir("uploaded_inspection", "1.0.0")?;
    let response = upload_test_pack(&ctx, uploaded.path(), false).await?;
    assert!(response.status().is_success(), "{}", response.text().await?);
    let projection = ctx.test_packs_dir.join("uploaded_inspection");
    let projection_root = ctx.test_packs_dir.clone();
    let ctx = ctx.with_local_source_roots(vec![projection_root]).await?;
    for (route, token) in [("dependencies", &reader), ("build-envs", &installer)] {
        let response = ctx
            .post(
                &format!("/api/v1/packs/{route}"),
                json!({"pack_paths":[projection], "skip_python":true, "skip_nodejs":true}),
                Some(token),
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{route}: {}",
            response.text().await?
        );
    }
    ctx.cleanup().await?;
    Ok(())
}
