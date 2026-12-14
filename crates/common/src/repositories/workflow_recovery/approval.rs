//! Prove when a guarded task can obtain a fresh decision by rerunning its original inquiry creator.
use super::*;
use crate::{
    models::{InquiryStatus, WorkflowTaskWaitState, WorkflowTaskWaitTarget},
    repositories::{
        inquiry::InquiryRepository, inquiry_schema::InquirySchemaRepository,
        workflow_task_wait::WorkflowTaskWaitRepository,
    },
    workflow::TaskWaitFor,
};

pub(super) struct Boundary<'a> {
    pub creator: &'a str,
    pub guarded: &'a str,
}

pub(super) fn boundary<'a>(
    graph: &TaskGraph,
    ordered: &[&'a str],
) -> std::result::Result<Option<Boundary<'a>>, RecoveryProofError> {
    let mut guards = ordered.iter().enumerate().filter_map(|(index, name)| {
        graph.nodes[*name]
            .wait_for
            .as_ref()
            .map(|wait| (index, *name, wait))
    });
    let Some((index, guarded, TaskWaitFor::Inquiry(_))) = guards.next() else {
        return Ok(None);
    };
    let creator = index.checked_sub(1).map(|index| ordered[index]);
    let Some(creator) = creator.filter(|creator| {
        let node = &graph.nodes[*creator];
        static_action(node) && node.transitions.iter().all(|edge| edge.publish.is_empty())
    }) else {
        return Err(RecoveryUnavailable::UnsupportedGraph.into());
    };
    if guards.next().is_some() {
        return Err(RecoveryUnavailable::UnsupportedGraph.into());
    }
    Ok(Some(Boundary { creator, guarded }))
}

#[derive(Serialize)]
pub(super) struct Restart {
    wait: Id,
    wait_updated: DateTime<Utc>,
    inquiry: Id,
    inquiry_updated: DateTime<Utc>,
    pub creator_attempt: Id,
    pub guard_dispatch: Option<Id>,
}

#[derive(Serialize)]
pub(super) struct Released {
    wait: Id,
    pub released_at: DateTime<Utc>,
    pub creator_attempt: Id,
    contract_digest: String,
    pub context: RecoveryInquiryContext,
}

pub(super) enum WaitProof {
    Restart(Restart),
    Released(Released),
}

pub(super) async fn prove(
    conn: &mut PgConnection,
    workflow: &WorkflowExecution,
    boundary: &Boundary<'_>,
    from_cancellation: bool,
    restart_guard: Option<&Execution>,
) -> std::result::Result<Option<WaitProof>, RecoveryProofError> {
    use RecoveryUnavailable::IncompleteAttempts;
    let Some(wait) = WorkflowTaskWaitRepository::find_by_workflow_task_for_update(
        conn,
        workflow.id,
        boundary.guarded,
    )
    .await?
    else {
        return Ok(None);
    };
    let WorkflowTaskWaitTarget::Inquiry(id) = wait.target()? else {
        return Err(IncompleteAttempts.into());
    };
    let inquiry = InquiryRepository::find_by_id_for_update(conn, id)
        .await?
        .ok_or(IncompleteAttempts)?;
    if inquiry.workflow_execution != Some(workflow.id)
        || inquiry.workflow_task_name.as_deref() != Some(boundary.creator)
    {
        return Err(IncompleteAttempts.into());
    }
    if wait.state == WorkflowTaskWaitState::Released {
        let released_at = wait.released_at.ok_or(IncompleteAttempts)?;
        let responded_at = inquiry.responded_at.ok_or(IncompleteAttempts)?;
        let responder = inquiry.responded_by.ok_or(IncompleteAttempts)?;
        if inquiry.status != InquiryStatus::Responded
            || responded_at > released_at
            || inquiry
                .timeout_at
                .is_some_and(|deadline| responded_at >= deadline)
            || inquiry
                .assigned_to
                .is_some_and(|assigned| assigned != responder)
        {
            return Err(IncompleteAttempts.into());
        }
        let response = inquiry.response.as_ref().ok_or(IncompleteAttempts)?;
        let snapshot = json!({
            "id": id, "status": inquiry.status, "response": response,
            "assigned_to": inquiry.assigned_to, "responded_by": responder,
            "responded_at": responded_at, "timeout_at": inquiry.timeout_at,
        });
        if wait.result.as_ref() != Some(&snapshot) {
            return Err(IncompleteAttempts.into());
        }
        if let Some(guard) = restart_guard {
            if guard.created != released_at {
                return Err(IncompleteAttempts.into());
            }
            // This released decision is only evidence of why the original
            // guarded dispatch exists. The recovery obtains a fresh response.
            return Ok(Some(WaitProof::Restart(Restart {
                wait: wait.id,
                wait_updated: wait.updated,
                inquiry: inquiry.id,
                inquiry_updated: inquiry.updated,
                creator_attempt: inquiry.created_by_execution,
                guard_dispatch: Some(guard.id),
            })));
        }
        let stored = InquirySchemaRepository::find(&mut *conn, id)
            .await?
            .ok_or(RecoveryUnavailable::UnavailableBinding)?;
        let contract = CompiledContract::new(&stored.binding.contract)
            .map_err(|_| RecoveryUnavailable::UnavailableBinding)?;
        contract
            .validate(response)
            .map_err(|_| RecoveryUnavailable::UnavailableValues)?;
        if !contract
            .secret_paths(response)
            .map_err(|_| RecoveryUnavailable::UnavailableValues)?
            .is_empty()
            || contains_secrets(conn, id, crate::secret_values::ENTITY_INQUIRY_RESPONSE).await?
            || !public_variable_state(response)
        {
            return Err(RecoveryUnavailable::UnavailableValues.into());
        }
        let contract_digest = crate::value_schema::digest(&stored.binding)
            .map_err(|_| RecoveryUnavailable::UnavailableBinding)?;
        return Ok(Some(WaitProof::Released(Released {
            wait: wait.id,
            released_at,
            creator_attempt: inquiry.created_by_execution,
            contract_digest,
            context: RecoveryInquiryContext {
                task: boundary.guarded.to_owned(),
                snapshot,
            },
        })));
    }
    let settled = match wait.state {
        WorkflowTaskWaitState::TimedOut => inquiry.status == InquiryStatus::Timeout,
        WorkflowTaskWaitState::Failed => inquiry.status == InquiryStatus::Cancelled,
        WorkflowTaskWaitState::Cancelled => {
            from_cancellation
                && matches!(
                    inquiry.status,
                    InquiryStatus::Cancelled | InquiryStatus::Timeout
                )
        }
        WorkflowTaskWaitState::Waiting | WorkflowTaskWaitState::Released => false,
    };
    if !settled
        || inquiry.responded_by.is_some()
        || inquiry.responded_at.is_some()
        || inquiry.response.is_some()
        || wait.released_at.is_some()
    {
        return Err(IncompleteAttempts.into());
    }
    Ok(Some(WaitProof::Restart(Restart {
        wait: wait.id,
        wait_updated: wait.updated,
        inquiry: inquiry.id,
        inquiry_updated: inquiry.updated,
        creator_attempt: inquiry.created_by_execution,
        guard_dispatch: None,
    })))
}
