//! Integration tests for Action repository
//!
//! These tests verify CRUD operations, queries, and constraints
//! for the Action repository.

mod helpers;

use attune_common::repositories::{
    action::{ActionRepository, CreateActionInput, UpdateActionInput},
    execution::{CreateExecutionInput, ExecutionRepository},
    Create, Delete, FindById, FindByRef, List, PackRepository, Patch,
};
use helpers::*;
use serde_json::json;

#[tokio::test]
async fn admission_snapshots_the_action_stdout_log_threshold() {
    use attune_common::models::ExecutionStatus;

    let mut tx = create_test_transaction().await.unwrap();
    let pack = PackFixture::new_unique("stdout_threshold")
        .create(&mut *tx)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "action")
        .create(&mut *tx)
        .await
        .unwrap();
    assert_eq!(action.stdout_log_inline_max_bytes, None);
    let execution_input = || CreateExecutionInput {
        action: Some(action.id),
        action_ref: action.r#ref.clone(),
        status: ExecutionStatus::Requested,
        ..Default::default()
    };
    let inherited = ExecutionRepository::create(&mut *tx, execution_input())
        .await
        .unwrap();
    assert_eq!(inherited.stdout_log_inline_max_bytes, 4096);
    for value in [1048576, 0] {
        let updated = ActionRepository::update(
            &mut *tx,
            action.id,
            UpdateActionInput {
                stdout_log_inline_max_bytes: Some(Patch::Set(value)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(updated.stdout_log_inline_max_bytes, Some(value));
        let execution = ExecutionRepository::create(&mut *tx, execution_input())
            .await
            .unwrap();
        assert_eq!(execution.stdout_log_inline_max_bytes, value);
    }
    let original = ExecutionRepository::find_by_id(&mut *tx, inherited.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.stdout_log_inline_max_bytes, 4096);
    let cleared = ActionRepository::update(
        &mut *tx,
        action.id,
        UpdateActionInput {
            stdout_log_inline_max_bytes: Some(Patch::Clear),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(cleared.stdout_log_inline_max_bytes, None);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn inline_schema_validation_precedes_action_create_and_update() {
    let mut tx = create_test_transaction().await.unwrap();
    let pack = PackFixture::new_unique("schema_guard")
        .create(&mut *tx)
        .await
        .unwrap();
    let malformed = json!({"count":{"type":"integer","default":"wrong type"}});
    let rejected =
        ActionFixture::new_unique(pack.id, &pack.r#ref, "rejected").with_param_schema(malformed);
    let rejected_ref = rejected.r#ref.clone();
    assert!(rejected.create(&mut *tx).await.is_err());
    assert!(ActionRepository::find_by_ref(&mut *tx, &rejected_ref)
        .await
        .unwrap()
        .is_none());
    let valid = json!({"count":{"type":"integer","required":true,"default":5}});
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "valid")
        .with_param_schema(valid.clone())
        .create(&mut *tx)
        .await
        .unwrap();
    let error = ActionRepository::update(
        &mut *tx,
        action.id,
        UpdateActionInput {
            label: Some("Must not persist".into()),
            out_schema: Some(json!({"token":{"type":"string","secret":true,
            "default":"private-schema-fixture"}})),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(!error.to_string().contains("private-schema-fixture"));
    let unchanged = ActionRepository::find_by_id(&mut *tx, action.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.label, action.label);
    assert_eq!(unchanged.param_schema, Some(valid));
    assert!(unchanged.out_schema.is_none());
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn test_create_action() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    assert_eq!(action.pack, pack.id);
    assert_eq!(action.pack_ref, pack.r#ref);
    assert!(action.r#ref.contains("test_pack_"));
    assert!(action.r#ref.contains(".test_action_"));
    assert!(action.created.timestamp() > 0);
    assert!(action.updated.timestamp() > 0);
}

#[tokio::test]
async fn test_create_action_with_optional_fields() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "full_action")
        .with_label("Full Test Action")
        .with_description("Action with all optional fields")
        .with_entrypoint("custom.py")
        .with_param_schema(json!({
            "name": {"type": "string"}
        }))
        .with_out_schema(json!({
            "result": {"type": "string"}
        }))
        .create(&mut *tx)
        .await
        .unwrap();

    assert_eq!(action.label, "Full Test Action");
    assert_eq!(
        action.description,
        Some("Action with all optional fields".to_string())
    );
    assert_eq!(action.entrypoint.as_deref(), Some("custom.py"));
    assert!(action.param_schema.is_some());
    assert!(action.out_schema.is_some());
}

#[tokio::test]
async fn test_find_action_by_id() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();
    let created = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    let found = ActionRepository::find_by_id(&mut *tx, created.id)
        .await
        .unwrap();

    assert!(found.is_some());
    let action = found.unwrap();
    assert_eq!(action.id, created.id);
    assert_eq!(action.r#ref, created.r#ref);
    assert_eq!(action.pack, pack.id);
}

#[tokio::test]
async fn test_find_action_by_id_not_found() {
    let mut tx = create_test_transaction().await.unwrap();

    let found = ActionRepository::find_by_id(&mut *tx, 99999).await.unwrap();

    assert!(found.is_none());
}

#[tokio::test]
async fn test_find_action_by_ref() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();
    let created = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    let found = ActionRepository::find_by_ref(&mut *tx, &created.r#ref)
        .await
        .unwrap();

    assert!(found.is_some());
    let action = found.unwrap();
    assert_eq!(action.id, created.id);
    assert_eq!(action.r#ref, created.r#ref);
}

#[tokio::test]
async fn test_find_action_by_ref_not_found() {
    let mut tx = create_test_transaction().await.unwrap();

    let found = ActionRepository::find_by_ref(&mut *tx, "nonexistent.action")
        .await
        .unwrap();

    assert!(found.is_none());
}

#[tokio::test]
async fn test_list_actions() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    // Create multiple actions
    ActionFixture::new_unique(pack.id, &pack.r#ref, "action1")
        .create(&mut *tx)
        .await
        .unwrap();
    ActionFixture::new_unique(pack.id, &pack.r#ref, "action2")
        .create(&mut *tx)
        .await
        .unwrap();
    ActionFixture::new_unique(pack.id, &pack.r#ref, "action3")
        .create(&mut *tx)
        .await
        .unwrap();

    let actions = ActionRepository::list(&mut *tx).await.unwrap();

    // Should contain at least our created actions
    assert!(actions.len() >= 3);
}

#[tokio::test]
async fn test_list_actions_empty() {
    let mut tx = create_test_transaction().await.unwrap();

    let actions = ActionRepository::list(&mut *tx).await.unwrap();
    // May have actions from other tests, just verify we can list without error
    drop(actions);
}

#[tokio::test]
async fn test_update_action() {
    let pool = create_test_pool().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&pool)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&pool)
        .await
        .unwrap();

    let original_updated = action.updated - chrono::Duration::seconds(1);
    set_updated_for_test(&pool, "action", action.id, original_updated).await;

    let update = UpdateActionInput {
        label: Some("Updated Label".to_string()),
        description: Some(attune_common::repositories::Patch::Set(
            "Updated description".to_string(),
        )),
        ..Default::default()
    };

    let updated = ActionRepository::update(&pool, action.id, update)
        .await
        .unwrap();

    assert_eq!(updated.id, action.id);
    assert_eq!(updated.label, "Updated Label");
    assert_eq!(updated.description, Some("Updated description".to_string()));
    assert_eq!(updated.entrypoint, action.entrypoint); // Unchanged
    assert!(updated.updated > original_updated);
}

#[tokio::test]
async fn test_update_action_not_found() {
    let mut tx = create_test_transaction().await.unwrap();

    let update = UpdateActionInput {
        label: Some("New Label".to_string()),
        ..Default::default()
    };

    let result = ActionRepository::update(&mut *tx, 99999, update).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_update_action_partial() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .with_label("Original")
        .with_description("Original description")
        .create(&mut *tx)
        .await
        .unwrap();

    // Update only the label
    let update = UpdateActionInput {
        label: Some("Updated Label Only".to_string()),
        ..Default::default()
    };

    let updated = ActionRepository::update(&mut *tx, action.id, update)
        .await
        .unwrap();

    assert_eq!(updated.label, "Updated Label Only");
    assert_eq!(updated.description, action.description); // Unchanged
}

#[tokio::test]
async fn test_delete_action() {
    let mut tx = create_test_transaction().await.unwrap();
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx).await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    let deleted = ActionRepository::delete(&mut *tx, action.id).await.unwrap();

    assert!(deleted);

    // Verify it's gone
    let found = ActionRepository::find_by_id(&mut *tx, action.id)
        .await
        .unwrap();
    assert!(found.is_none());
}

#[tokio::test]
async fn test_delete_action_not_found() {
    let mut tx = create_test_transaction().await.unwrap();

    let deleted = ActionRepository::delete(&mut *tx, 99999).await.unwrap();

    assert!(!deleted);
}

#[tokio::test]
async fn test_actions_cascade_delete_with_pack() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    // Delete the pack
    PackRepository::delete(&mut *tx, pack.id).await.unwrap();

    // Action should be cascade deleted
    let found = ActionRepository::find_by_id(&mut *tx, action.id)
        .await
        .unwrap();
    assert!(found.is_none());
}

#[tokio::test]
async fn test_action_foreign_key_constraint() {
    let mut tx = create_test_transaction().await.unwrap();

    // Try to create action with non-existent pack
    let input = CreateActionInput {
        launch: None,
        parameter_delivery: None,
        parameter_format: None,
        output_policy: Default::default(),
        output_format: Default::default(),
        r#ref: "test.action".to_string(),
        pack: 99999,
        pack_ref: "nonexistent.pack".to_string(),
        label: "Test Action".to_string(),
        description: Some("Test".to_string()),
        entrypoint: Some("main.py".to_string()),
        runtime: None,
        enabled: true,
        runtime_version_constraint: None,
        required_worker_runtimes: serde_json::json!({}),
        worker_selector: serde_json::json!({}),
        worker_tolerations: serde_json::json!([]),
        worker_affinity: serde_json::json!({}),
        param_schema: None,
        out_schema: None,
        is_adhoc: false,
        accesses_mcp: false,
        default_execution_permission_set_refs: Vec::new(),
        reference_visibility: Default::default(),
        reference_allowed_pack_refs: Vec::new(),
        artifact_retention_policy: None,
        artifact_retention_limit: None,
        log_retention_policy: None,
        log_retention_limit: None,
        stdout_log_inline_max_bytes: None,
        timeout_seconds: None,
    };

    let result = ActionRepository::create(&mut *tx, input).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_multiple_actions_same_pack() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    // Create multiple actions in the same pack
    let action1 = ActionFixture::new_unique(pack.id, &pack.r#ref, "action1")
        .create(&mut *tx)
        .await
        .unwrap();
    let action2 = ActionFixture::new_unique(pack.id, &pack.r#ref, "action2")
        .create(&mut *tx)
        .await
        .unwrap();

    assert_eq!(action1.pack, pack.id);
    assert_eq!(action2.pack, pack.id);
    assert_ne!(action1.id, action2.id);
}

#[tokio::test]
async fn test_action_unique_ref_constraint() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    // Create first action - use non-unique name since we're testing duplicate detection
    let action_name = helpers::unique_action_name("duplicate");
    ActionFixture::new(pack.id, &pack.r#ref, &action_name)
        .create(&mut *tx)
        .await
        .unwrap();

    // Try to create another action with same ref (should fail)
    let result = ActionFixture::new(pack.id, &pack.r#ref, &action_name)
        .create(&mut *tx)
        .await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_action_with_json_schemas() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    let param_schema = json!({
        "input": {"type": "string", "required": true},
        "count": {"type": "integer"}
    });

    let out_schema = json!({
        "output": {"type": "string"},
        "status": {"type": "string"}
    });

    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "schema_action")
        .with_param_schema(param_schema.clone())
        .with_out_schema(out_schema.clone())
        .create(&mut *tx)
        .await
        .unwrap();

    assert_eq!(action.param_schema, Some(param_schema));
    assert_eq!(action.out_schema, Some(out_schema));
}

#[tokio::test]
async fn test_action_timestamps_auto_populated() {
    let mut tx = create_test_transaction().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&mut *tx)
        .await
        .unwrap();

    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&mut *tx)
        .await
        .unwrap();

    assert!(action.created.timestamp() > 0);
    assert!(action.updated.timestamp() > 0);
    assert!(action.created <= action.updated);
}

#[tokio::test]
async fn test_action_updated_changes_on_update() {
    let pool = create_test_pool().await.unwrap();

    let pack = PackFixture::new_unique("test_pack")
        .create(&pool)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "test_action")
        .create(&pool)
        .await
        .unwrap();

    let original_created = action.created;
    let original_updated = action.updated - chrono::Duration::seconds(1);
    set_updated_for_test(&pool, "action", action.id, original_updated).await;

    let update = UpdateActionInput {
        label: Some("Updated".to_string()),
        ..Default::default()
    };

    let updated = ActionRepository::update(&pool, action.id, update)
        .await
        .unwrap();

    assert_eq!(updated.created, original_created); // Created unchanged
    assert!(updated.updated > original_updated); // Updated changed
}

#[tokio::test]
async fn output_policy_roundtrips_and_rejects_secret_stdout_duplicates_atomically() {
    use attune_common::output_policy::{OutputPolicy, OutputVisibility, StdoutPolicy};

    let mut tx = create_test_transaction().await.unwrap();
    let pack = PackFixture::new_unique("output_policy")
        .create(&mut *tx)
        .await
        .unwrap();
    let action = ActionFixture::new_unique(pack.id, &pack.r#ref, "classify")
        .with_param_schema(json!({"password":{"type":"string","secret":true}}))
        .create(&mut *tx)
        .await
        .unwrap();
    assert_eq!(action.output_policy, OutputPolicy::default());

    let selected = OutputPolicy {
        stdout: Some(StdoutPolicy::Sanitized),
        stderr: Some(OutputVisibility::Secret),
        error: Some(OutputVisibility::Public),
    };
    let updated = ActionRepository::update(
        &mut *tx,
        action.id,
        UpdateActionInput {
            output_format: Some("json".into()),
            out_schema: Some(
                json!({"status":{"type":"string"}, "token":{"type":"string","secret":true}}),
            ),
            output_policy: Some(selected.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.output_policy, selected);
    let rejected = ActionRepository::update(
        &mut *tx,
        action.id,
        UpdateActionInput {
            label: Some("Must not persist".into()),
            output_policy: Some(OutputPolicy {
                stdout: Some(StdoutPolicy::Public),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await;
    assert!(rejected.is_err());
    let persisted = ActionRepository::find_by_id(&mut *tx, action.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.output_policy, selected);
    assert_eq!(persisted.label, updated.label);
    tx.rollback().await.unwrap();
}
