//! Verify final outcomes signed by the verifier pinned in the workflow release.
use super::*;
use crate::workflow::ExternalRecoveryPolicy;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;

const DOMAIN: &[u8] = b"attune:workflow-recovery:outcome:v1\0";
pub const MAX_STATEMENTS: usize = 64;
pub const MAX_STATEMENT_BYTES: usize = 16 * 1024;
const MAX_LIFETIME_SECONDS: i64 = 900;

#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReconciliationChallenge {
    pub execution_id: Id,
    /// Zero-based ordinal when the statement covers an item or a whole batch.
    pub item_index: Option<i32>,
    pub account: String,
    pub operation: String,
    pub challenge: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReconciledAttempt {
    pub execution_id: Id,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_index: Option<i32>,
    pub outcome: &'static str,
    pub statement_digest: String,
}

pub(super) struct RequiredStatement {
    pub challenge: ReconciliationChallenge,
    pub earliest_observation: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    challenge: String,
    account: String,
    operation: String,
    issued_at: i64,
    expires_at: i64,
    outcome: Outcome,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Outcome {
    NotApplied,
    Succeeded { data: Value },
}

pub(super) struct Verified {
    pub facts: Vec<ReconciledAttempt>,
    pub successes: BTreeMap<Option<i32>, (Id, Value)>,
    pub expires_at: i64,
}

pub(super) struct ItemScope<'a> {
    pub index: i32,
    pub membership_digest: &'a str,
}

pub(super) async fn requirements<'a>(
    conn: &mut PgConnection,
    attempts: impl IntoIterator<Item = &'a RecoveryAttempt>,
    children: &[Execution],
    policy: &ExternalRecoveryPolicy,
    bound: &super::super::schema_contract::StaticActionSchemaBinding,
    membership_digest: Option<&str>,
) -> std::result::Result<Vec<RequiredStatement>, RecoveryProofError> {
    use RecoveryUnavailable::IncompleteAttempts;
    let mut required = Vec::new();
    for attempt in attempts {
        let child = children
            .iter()
            .find(|child| child.id == attempt.execution_id)
            .ok_or(IncompleteAttempts)?;
        let binding = checked_child_binding(conn, child.id, bound).await?;
        let item = match (attempt.item_index, membership_digest) {
            (Some(index), Some(membership_digest)) => Some(ItemScope {
                index,
                membership_digest,
            }),
            (None, None) => None,
            _ => return Err(IncompleteAttempts.into()),
        };
        required.push(challenge(conn, child, policy, &binding, item).await?);
    }
    Ok(required)
}

pub(super) fn submitted_by_challenge(
    statements: &[String],
) -> std::result::Result<BTreeMap<String, &str>, RecoveryProofError> {
    use RecoveryUnavailable::InvalidReconciliation;
    if statements.len() > MAX_STATEMENTS {
        return Err(InvalidReconciliation.into());
    }
    let mut submitted = BTreeMap::new();
    for statement in statements {
        if statement.len() > MAX_STATEMENT_BYTES {
            return Err(InvalidReconciliation.into());
        }
        let (encoded, _) = statement.split_once('.').ok_or(InvalidReconciliation)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| InvalidReconciliation)?;
        let parsed: Statement =
            serde_json::from_slice(&bytes).map_err(|_| InvalidReconciliation)?;
        if submitted
            .insert(parsed.challenge, statement.as_str())
            .is_some()
        {
            return Err(InvalidReconciliation.into());
        }
    }
    Ok(submitted)
}

pub(super) async fn challenge(
    conn: &mut PgConnection,
    child: &Execution,
    policy: &ExternalRecoveryPolicy,
    binding: &ActionSchemaBinding,
    item: Option<ItemScope<'_>>,
) -> std::result::Result<RequiredStatement, RecoveryProofError> {
    use RecoveryUnavailable::{AttemptStillUnsettled, UnavailableValues};
    let (attempt, settled): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "SELECT attempt, recovery_settled_at FROM delegated_execution_attempt
         WHERE execution=$1 AND worker=$2 AND producer_kind='worker' AND closed
           AND recovery_settled FOR SHARE",
    )
    .bind(child.id)
    .bind(child.worker)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(AttemptStillUnsettled)?;
    let input = child.config.as_ref().ok_or(UnavailableValues)?;
    let contract = CompiledContract::new(&binding.input).map_err(|_| UnavailableValues)?;
    if !policy.is_valid()
        || !input.is_object()
        || !redacted_paths(input).is_empty()
        || !contract
            .secret_paths(input)
            .map_err(|_| UnavailableValues)?
            .is_empty()
        || contains_secrets(conn, child.id, ENTITY_EXECUTION_CONFIG).await?
    {
        return Err(UnavailableValues.into());
    }
    let operation = input
        .pointer(&policy.operation_input)
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty() && key.len() <= 255)
        .ok_or(UnavailableValues)?;
    let mut challenge = json!({
        "execution": child.id, "attempt": attempt, "settled": settled,
        "account": policy.account, "operation": operation,
        "input": input, "release": child.pack_release_digest, "action": child.action_ref,
    });
    if let Some(item) = item.as_ref() {
        let metadata = child
            .workflow_task
            .as_ref()
            .filter(|metadata| metadata.task_index == Some(item.index))
            .ok_or(RecoveryUnavailable::IncompleteAttempts)?;
        challenge["item"] = json!({
            "workflow": metadata.workflow_execution, "task": metadata.task_name,
            "index": item.index, "retry": child.retry_count, "membership": item.membership_digest,
        });
    }
    let digest = crate::value_schema::digest(&challenge).map_err(|_| UnavailableValues)?;
    Ok(RequiredStatement {
        challenge: ReconciliationChallenge {
            execution_id: child.id,
            item_index: item.map(|item| item.index),
            account: policy.account.clone(),
            operation: operation.to_owned(),
            challenge: digest,
        },
        earliest_observation: settled.max(child.updated),
    })
}

pub(super) fn verify(
    policy: &ExternalRecoveryPolicy,
    requirements: &[RequiredStatement],
    submitted: &BTreeMap<String, &str>,
    now: i64,
    binding: &ActionSchemaBinding,
) -> std::result::Result<Verified, RecoveryProofError> {
    use RecoveryUnavailable::{InvalidReconciliation, UnavailableValues};
    let key = URL_SAFE_NO_PAD
        .decode(&policy.public_key)
        .map_err(|_| InvalidReconciliation)?;
    let verifier = UnparsedPublicKey::new(&ED25519, key);
    let mut facts = Vec::new();
    let mut successes = BTreeMap::new();
    let mut expires_at = i64::MAX;
    for expected in requirements {
        let signed = submitted
            .get(&expected.challenge.challenge)
            .ok_or(InvalidReconciliation)?;
        let (encoded, signature) = signed.split_once('.').ok_or(InvalidReconciliation)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| InvalidReconciliation)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| InvalidReconciliation)?;
        let mut message = Vec::with_capacity(DOMAIN.len() + bytes.len());
        message.extend_from_slice(DOMAIN);
        message.extend_from_slice(&bytes);
        verifier
            .verify(&message, &signature)
            .map_err(|_| InvalidReconciliation)?;
        let statement: Statement =
            serde_json::from_slice(&bytes).map_err(|_| InvalidReconciliation)?;
        if statement.account != expected.challenge.account
            || statement.operation != expected.challenge.operation
            || statement.issued_at < expected.earliest_observation.timestamp()
            || statement.issued_at > now
            || statement.expires_at <= now
            || statement.expires_at > statement.issued_at.saturating_add(MAX_LIFETIME_SECONDS)
        {
            return Err(InvalidReconciliation.into());
        }
        expires_at = expires_at.min(statement.expires_at);
        let execution_id = expected.challenge.execution_id;
        let item_index = expected.challenge.item_index;
        let outcome = match statement.outcome {
            Outcome::NotApplied => "not_applied",
            Outcome::Succeeded { data } => {
                if successes.contains_key(&item_index) {
                    return Err(InvalidReconciliation.into());
                }
                if binding.output.is_none()
                    || binding.output_format == crate::models::OutputFormat::Text
                    || !checked_bound_output(&data, binding)
                    || !public_variable_state(&json!({"data": &data}))
                {
                    return Err(UnavailableValues.into());
                }
                // Import only the schema-bound data channel. Provider evidence
                // cannot impersonate worker logs, errors or a child completion.
                successes.insert(
                    item_index,
                    (
                        execution_id,
                        workflow_result_view(&json!({"succeeded":true, "data":data})),
                    ),
                );
                "succeeded"
            }
        };
        facts.push(ReconciledAttempt {
            execution_id,
            item_index,
            outcome,
            statement_digest: crate::value_schema::digest(signed)
                .map_err(|_| InvalidReconciliation)?,
        });
    }
    facts.sort_by_key(|fact| fact.execution_id);
    Ok(Verified {
        facts,
        successes,
        expires_at,
    })
}
