use super::{Command, TestFixture};
use predicates::prelude::*;
use serde_json::{json, Value};
use wiremock::{
    matchers::{body_json, method, path},
    Mock, ResponseTemplate,
};

const RECOVERY: &str = "/api/v1/executions/123/workflow-recovery";
const PREVIEW: &str = "/api/v1/executions/123/workflow-recovery/preview";
const KEY: &str = "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51";

fn command(fixture: &TestFixture) -> Command {
    let mut command = Command::cargo_bin("attune").unwrap();
    command
        .env("XDG_CONFIG_HOME", fixture.config_dir_path())
        .env("HOME", fixture.config_dir_path())
        .args(["--api-url", &fixture.server_url()]);
    command
}

fn preview() -> Value {
    json!({
        "preview_token": "fixture-preview",
        "idempotency_key": KEY,
        "selected_task": "upload",
        "workflow_release_id": 184,
        "retry_count": 1,
        "reused_input_paths": ["/version"],
        "tasks": [{
            "task": "prepare", "action_ref": "releases.prepare",
            "release_id": 184, "release_digest": "digest",
            "reused_execution_id": 124, "externally_verified": false,
            "output_paths": ["/manifest"]
        }, {
            "task": "upload", "action_ref": "releases.upload",
            "release_id": 184, "release_digest": "digest",
            "startup_retry_count": 1, "externally_verified": false,
            "output_paths": []
        }],
        "uncertain_attempts": [{
            "task": "prepare", "execution_id": 120, "status": "failed",
            "updated": "2026-12-14T01:00:00Z", "reason": "outcome_unverified",
            "will_retry_task": false
        }, {
            "task": "upload", "execution_id": 125, "status": "timeout",
            "updated": "2026-12-14T01:05:00Z", "reason": "timed_out",
            "will_retry_task": true
        }],
        "reconciliation_challenges": []
    })
}

async fn mock_preview(fixture: &TestFixture, result: Value, request: Value, count: u64) {
    Mock::given(method("POST"))
        .and(path(PREVIEW))
        .and(body_json(request))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": result})))
        .expect(count)
        .mount(&fixture.mock_server)
        .await;
}

#[tokio::test]
async fn workflow_recovery_preview_and_noninteractive_defaults_never_confirm() {
    let fixture = TestFixture::new().await;
    fixture.write_authenticated_config("valid_token", "refresh_token");
    mock_preview(&fixture, preview(), json!({}), 4).await;
    Mock::given(method("POST"))
        .and(path(RECOVERY))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&fixture.mock_server)
        .await;

    command(&fixture)
        .args(["--json", "execution", "recover", "123", "--preview"])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""selected_task": "upload""#))
        .stdout(predicate::str::contains("fixture-preview").not())
        .stdout(predicate::str::contains(KEY).not());
    command(&fixture)
        .args(["--json", "execution", "recover", "123"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("confirm non-interactively"));
    command(&fixture)
        .args(["execution", "recover", "123", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Required IDs: [125]"));
    command(&fixture)
        .args([
            "execution",
            "recover",
            "123",
            "--yes",
            "--acknowledge-attempt",
            "125",
            "--acknowledge-attempt",
            "120",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Required IDs: [125]"));
}

#[tokio::test]
async fn workflow_recovery_confirms_only_the_acknowledged_replay_attempt() {
    let fixture = TestFixture::new().await;
    fixture.write_authenticated_config("valid_token", "refresh_token");
    mock_preview(&fixture, preview(), json!({}), 1).await;
    Mock::given(method("POST"))
        .and(path(RECOVERY))
        .and(body_json(json!({
            "task": "upload", "preview_token": "fixture-preview",
            "idempotency_key": KEY, "acknowledged_attempts": [125]
        })))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(json!({"data":{"execution_id":129}})),
        )
        .expect(1)
        .mount(&fixture.mock_server)
        .await;

    command(&fixture)
        .args([
            "--json",
            "execution",
            "recover",
            "123",
            "--yes",
            "--acknowledge-attempt",
            "125",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""execution_id": 129"#))
        .stdout(predicate::str::contains("fixture-preview").not());
}

#[tokio::test]
async fn workflow_recovery_resume_previews_and_forwards_signed_outcomes() {
    let fixture = TestFixture::new().await;
    fixture.write_authenticated_config("valid_token", "refresh_token");
    let mut challenge = preview();
    challenge["unavailable_reason"] = json!("reconciliation_required");
    challenge["preview_token"] = Value::Null;
    challenge["idempotency_key"] = Value::Null;
    let full_challenges = json!([{
        "execution_id": 125, "item_index": null,
        "account": "fixture-provider-account", "operation": "fixture-provider-operation",
        "challenge": "fixture-challenge"
    }]);
    challenge["reconciliation_challenges"] = full_challenges.clone();
    mock_preview(
        &fixture,
        challenge,
        json!({}),
        if cfg!(unix) { 3 } else { 2 },
    )
    .await;

    for output in ["table", "json"] {
        command(&fixture)
            .args([
                "--output",
                output,
                "execution",
                "resume",
                "123",
                "--preview",
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("fixture-challenge"))
            .stdout(predicate::str::contains("fixture-provider-").not())
            .stderr(predicate::str::contains("fixture-provider-").not());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = fixture.config_dir_path().join("challenges.json");
        command(&fixture)
            .args([
                "execution",
                "resume",
                "123",
                "--preview",
                "--export-challenges",
            ])
            .arg(&path)
            .assert()
            .success()
            .stdout(predicate::str::contains("fixture-provider-").not())
            .stderr(predicate::str::contains("fixture-provider-").not());
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
            full_challenges
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let outcomes = fixture.config_dir_path().join("outcomes.txt");
    std::fs::write(&outcomes, "fixture.statement\n").unwrap();
    let mut eligible = preview();
    eligible["uncertain_attempts"] = json!([]);
    mock_preview(
        &fixture,
        eligible,
        json!({"reconciliation":["fixture.statement"]}),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(path(RECOVERY))
        .and(body_json(json!({
            "task": "upload", "preview_token": "fixture-preview",
            "idempotency_key": KEY, "acknowledged_attempts": [],
            "reconciliation": ["fixture.statement"]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":{"execution_id":129}})),
        )
        .expect(1)
        .mount(&fixture.mock_server)
        .await;

    command(&fixture)
        .args([
            "execution",
            "resume",
            "123",
            "--yes",
            "--reconciliation-file",
        ])
        .arg(outcomes)
        .assert()
        .success()
        .stdout(predicate::str::contains("Linked workflow execution #129"))
        .stdout(predicate::str::contains("fixture.statement").not());
}
