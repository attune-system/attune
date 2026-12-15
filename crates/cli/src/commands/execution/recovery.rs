use anyhow::{ensure, Context, Result};
use attune_common::repositories::workflow_recovery::{
    ReconciliationChallenge, RecoveryAttempt, RecoveryTask, RecoveryUnavailable,
    RecoveryUncertainty,
};
use chrono::{DateTime, Utc};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::{io::IsTerminal, path::PathBuf};

use crate::{
    client::ApiClient,
    config::CliConfig,
    execution_disclosure::export_private_json,
    output::{self, OutputFormat},
};

#[derive(Args)]
pub struct RecoveryOptions {
    /// Failed or cancelled workflow execution ID
    execution_id: i64,

    /// Show the proposed recovery without starting it
    #[arg(long, conflicts_with = "yes")]
    preview: bool,

    /// Start the linked run without interactive confirmation
    #[arg(long)]
    yes: bool,

    /// Acknowledge a replay attempt whose possible effects you checked. Repeat for each attempt.
    #[arg(long, requires = "yes", value_name = "EXECUTION_ID")]
    acknowledge_attempt: Vec<i64>,

    /// File containing signed provider outcomes, one per line
    #[arg(long, value_name = "PATH")]
    reconciliation_file: Option<PathBuf>,

    /// Export full reconciliation challenges to a new private JSON file (Unix)
    #[arg(long, requires = "preview", value_name = "PATH")]
    export_challenges: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
struct Preview {
    #[serde(skip_serializing)]
    preview_token: Option<String>,
    #[serde(skip_serializing)]
    idempotency_key: Option<String>,
    unavailable_reason: Option<RecoveryUnavailable>,
    selected_task: Option<String>,
    workflow_release_id: Option<i64>,
    workflow_release_digest: Option<String>,
    active_release_id: Option<i64>,
    queue_lease_expires_at: Option<DateTime<Utc>>,
    reused_input_paths: Vec<String>,
    tasks: Vec<RecoveryTask>,
    retry_count: Option<u32>,
    uncertain_attempts: Vec<RecoveryAttempt>,
    #[serde(serialize_with = "serialize_challenge_refs")]
    reconciliation_challenges: Vec<ReconciliationChallenge>,
}

#[derive(Serialize)]
struct ChallengeRef<'a> {
    execution_id: i64,
    item_index: Option<i32>,
    challenge: &'a str,
}

fn serialize_challenge_refs<S: serde::Serializer>(
    challenges: &[ReconciliationChallenge],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_seq(challenges.iter().map(|challenge| ChallengeRef {
        execution_id: challenge.execution_id,
        item_index: challenge.item_index,
        challenge: &challenge.challenge,
    }))
}

#[derive(Serialize)]
struct PreviewRequest<'a> {
    #[serde(skip_serializing_if = "slice_is_empty")]
    reconciliation: &'a [String],
}

#[derive(Serialize)]
struct Confirmation<'a> {
    task: &'a str,
    preview_token: &'a str,
    idempotency_key: &'a str,
    acknowledged_attempts: &'a [i64],
    #[serde(skip_serializing_if = "slice_is_empty")]
    reconciliation: &'a [String],
}

fn slice_is_empty<T>(slice: &&[T]) -> bool {
    slice.is_empty()
}

#[derive(Deserialize, Serialize)]
struct Admission {
    execution_id: i64,
}

pub(super) async fn handle(
    profile: &Option<String>,
    options: RecoveryOptions,
    api_url: &Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let reconciliation = options
        .reconciliation_file
        .as_ref()
        .map(|path| {
            let contents = std::fs::read_to_string(path).with_context(|| {
                format!("Could not read signed outcomes from {}", path.display())
            })?;
            Ok::<_, anyhow::Error>(contents.split_whitespace().map(str::to_owned).collect())
        })
        .transpose()?
        .unwrap_or_else(Vec::new);
    let config = CliConfig::load_with_profile(profile.as_deref())?;
    let mut client = ApiClient::from_config(&config, api_url)?;
    let path = format!("/executions/{}/workflow-recovery", options.execution_id);
    let preview: Preview = client
        .post(
            &format!("{path}/preview"),
            &PreviewRequest {
                reconciliation: &reconciliation,
            },
        )
        .await?;

    if let Some(path) = &options.export_challenges {
        ensure!(
            !preview.reconciliation_challenges.is_empty(),
            "The preview returned no reconciliation challenges"
        );
        export_private_json(path, &preview.reconciliation_challenges).await?;
        if format == OutputFormat::Table {
            output::print_success("Reconciliation challenges exported");
        }
    }
    if format == OutputFormat::Table {
        print_preview(options.execution_id, &preview);
    } else if options.preview || preview.unavailable_reason.is_some() {
        output::print_output(&preview, format)?;
    }
    if options.preview {
        if let (OutputFormat::Table, Some(reason)) = (format, preview.unavailable_reason) {
            println!("{}", unavailable_message(reason));
        }
        return Ok(());
    }
    if let Some(reason) = preview.unavailable_reason {
        return Err(output::ReportedFailure(unavailable_message(reason).into()).into());
    }

    let task = preview
        .selected_task
        .as_deref()
        .context("Recovery preview did not select a task")?;
    let preview_token = preview
        .preview_token
        .as_deref()
        .context("Recovery preview cannot be confirmed")?;
    let idempotency_key = preview
        .idempotency_key
        .as_deref()
        .context("Recovery preview is missing its idempotency key")?;
    let mut required: Vec<_> = preview
        .uncertain_attempts
        .iter()
        .filter(|attempt| attempt.will_retry_task)
        .map(|attempt| attempt.execution_id)
        .collect();
    required.sort_unstable();
    required.dedup();
    if options.yes {
        let mut acknowledged = options.acknowledge_attempt;
        acknowledged.sort_unstable();
        acknowledged.dedup();
        ensure!(
            acknowledged == required,
            "The --acknowledge-attempt IDs must match the replay attempts in the preview. Required IDs: {required:?}"
        );
    } else {
        ensure!(
            format == OutputFormat::Table && std::io::stdin().is_terminal(),
            "Use --preview to inspect recovery or --yes to confirm non-interactively"
        );
        if !required.is_empty() {
            let acknowledged = dialoguer::Confirm::new()
                .with_prompt(
                    "Have you checked the possible external effects of the replay attempts?",
                )
                .default(false)
                .interact()?;
            if !acknowledged {
                return Ok(());
            }
        }
        if !dialoguer::Confirm::new()
            .with_prompt("Start the linked workflow?")
            .default(false)
            .interact()?
        {
            return Ok(());
        }
    }

    let request = Confirmation {
        task,
        preview_token,
        idempotency_key,
        acknowledged_attempts: &required,
        reconciliation: &reconciliation,
    };
    let admitted: Admission = match client.post(&path, &request).await {
        Err(error) if error.is::<reqwest::Error>() => client
            .post(&path, &request)
            .await
            .context("Recovery confirmation could not be verified. Check the source workflow for a linked run")?,
        response => response?,
    };
    if format == OutputFormat::Table {
        output::print_success(&format!(
            "Linked workflow execution #{}",
            admitted.execution_id
        ));
    } else {
        output::print_output(&admitted, format)?;
    }
    Ok(())
}

fn print_preview(execution_id: i64, preview: &Preview) {
    output::print_section(&format!("Workflow recovery preview for #{execution_id}"));
    if let Some(release_id) = preview.workflow_release_id {
        println!("Use pinned workflow release #{release_id} and its saved inputs. Tasks read live dependencies when they run.");
        if let Some(active) = preview.active_release_id.filter(|id| *id != release_id) {
            println!("Active release #{active}");
        }
    }
    if let Some(deadline) = preview.queue_lease_expires_at {
        println!("The entry task must be admitted before the queue lease expires at {deadline}.");
    }
    if !preview.reused_input_paths.is_empty() {
        println!(
            "Saved input paths {}",
            preview.reused_input_paths.join(", ").escape_debug()
        );
    }
    if let Some(task) = &preview.selected_task {
        println!("Selected task {}", task.escape_debug());
    }
    for task in &preview.tasks {
        let disposition = if task.externally_verified {
            "Use verified provider result"
        } else if task.reused_execution_id.is_some() {
            "Reuse completed result"
        } else if task.startup_retry_count.is_some() {
            "Runs at startup"
        } else {
            "Remaining task"
        };
        println!(
            "  {} · {disposition} · {} · Release #{}",
            task.task.escape_debug(),
            task.action_ref.escape_debug(),
            task.release_id
        );
        if let Some(attempt) = task.reused_execution_id {
            println!(
                "    Source attempt #{attempt} {}",
                task.output_paths.join(", ").escape_debug()
            );
        }
        if let Some(attempt) = task.transition_execution_id {
            println!(
                "    Transition attempt #{attempt} {}",
                task.transition_output_paths.join(", ").escape_debug()
            );
        }
        if let Some(retries) = task.startup_retry_count {
            println!("    Up to {} attempts", u64::from(retries) + 1);
        }
        if let Some(count) = task.startup_batch_count {
            println!("    {count} item or batch executions");
        }
        if let Some(count) = task.reused_batch_count.filter(|count| *count > 0) {
            println!("    Skip {count} completed items or batches");
        }
    }
    for attempt in &preview.uncertain_attempts {
        let effect = match attempt.reason {
            RecoveryUncertainty::TimedOut => "A remote service may have accepted the request",
            RecoveryUncertainty::Abandoned => "Completion could not be verified",
            RecoveryUncertainty::OutcomeUnverified => {
                "The action may have produced effects before stopping"
            }
            RecoveryUncertainty::ApprovalRequestReissued => {
                "The linked run will require a fresh approval"
            }
        };
        let disposition = if attempt.will_retry_task {
            "Will run again"
        } else {
            "Uses completed results"
        };
        println!(
            "  {} #{}{} · {:?} · {} · {effect} · {disposition}",
            attempt.task.escape_debug(),
            attempt.execution_id,
            item_label(attempt.item_index),
            attempt.status,
            attempt.updated
        );
    }
    for challenge in &preview.reconciliation_challenges {
        println!(
            "  Attempt #{}{}\n    Challenge {}",
            challenge.execution_id,
            item_label(challenge.item_index),
            challenge.challenge.escape_debug()
        );
    }
}

fn item_label(index: Option<i32>) -> String {
    index
        .map(|index| format!(" item or batch {}", i64::from(index) + 1))
        .unwrap_or_default()
}

fn unavailable_message(reason: RecoveryUnavailable) -> &'static str {
    use RecoveryUnavailable::*;
    match reason {
        NotFailed => "Recovery requires a failed or cancelled workflow.",
        Cancelled => "This failed run has cancellation history that prevents recovery.",
        CancellationPending => "Wait for cancellation and running tasks to finish.",
        CancellationBoundaryUnproven => "Attune could not verify a safe place to continue.",
        QueueLeaseUnavailable => "The original queue item lease expired or was released.",
        AttemptStillUnsettled => "Attune could not verify that an earlier attempt stopped.",
        ReconciliationRequired => {
            "Provide a signed provider outcome for each listed attempt with --reconciliation-file."
        }
        InvalidReconciliation => "The signed outcomes could not be verified for this run.",
        NoRemainingTasks => "Every task has a completed result.",
        UnsupportedSource => "This workflow source is outside the supported recovery scope.",
        UnsupportedGraph => {
            "This workflow shape or transition is outside the supported recovery scope."
        }
        FailureBeforeDispatch => "The workflow failed before it created a task to retry.",
        IncompleteAttempts => "Attune could not verify the complete attempt history.",
        UnavailableBinding => "The original workflow or action release is unavailable.",
        UnavailableValues => {
            "The original inputs, results, or published variables could not be reused."
        }
        AuthorityUnavailable => {
            "Recovery authority or the original execution authority is unavailable."
        }
        AlreadyAdmitted => "A recovery has already been admitted for this run.",
        WrongTask => "Recovery must start at the task identified by the preview.",
        EvidenceNotVisible => {
            "This identity cannot read the execution records needed to confirm recovery."
        }
    }
}
