//! Retain the accepted authority and inputs of a recorded root at a clean entry boundary.
use super::*;
use crate::{
    repositories::{
        accepted_batch_dependency::QueueDispatchRebinding,
        accepted_execution_source::prepare_observation, accepted_input::AcceptedInputRepository,
        declared_input_materialization::DeclaredInputMaterializationRepository as Inputs,
        execution_admission::ExecutionAdmissionRepository as Admissions,
        execution_secret_value::ExecutionSecretValueRepository as Secrets,
        recorded_input_authority::RecordedInputAuthorityRepository,
        rule_authority::RuleAuthorityRepository, runtime_authority::RuntimeOwner,
    },
    runtime_authority::{InvocationBinding, RequestAttribution},
};

#[derive(Serialize)]
pub(super) struct RecordedStartup {
    pub sponsor: Id,
    admission: Id,
    digest: String,
}

pub(super) async fn task_binding(
    conn: &mut PgConnection,
    parent: Id,
    task: &str,
    action: &str,
) -> std::result::Result<(ExecutionExecutableSnapshot, StaticActionSchemaBinding), RecoveryProofError>
{
    // Recorded roots retain their task bindings in the admitted policy. The
    // root value-schema binding can legitimately contain only its own contract.
    let snapshot = Admissions::resolve_workflow_snapshot(conn, parent, task, action)
        .await
        .map_err(task_binding_error)?;
    let binding = Admissions::workflow_schema(conn, parent, &snapshot)
        .await
        .map_err(task_binding_error)?;
    // Ordinary recorded scheduling resolves external named types through the
    // active dependency release. Recovery requires a provable immutable pin.
    if std::iter::once(&binding.input)
        .chain(binding.output.iter())
        .flat_map(|contract| &contract.dependencies)
        .any(|dependency| {
            !matches!(&dependency.source, crate::value_schema::SourceIdentity::Released {
                release_id, release_digest, ..
            } if *release_id == snapshot.release.id && release_digest == &snapshot.release.digest)
        })
    {
        return Err(RecoveryUnavailable::UnavailableBinding.into());
    }
    let executable_snapshot = serde_json::to_value(&snapshot).map_err(Error::from)?;
    Ok((
        snapshot,
        StaticActionSchemaBinding {
            input: binding.input,
            output: binding.output,
            output_policy: binding.output_policy,
            output_format: binding.output_format,
            executable_snapshot,
        },
    ))
}

fn task_binding_error(error: Error) -> RecoveryProofError {
    match error {
        Error::Validation(_) | Error::NotFound { .. } => {
            RecoveryUnavailable::UnavailableBinding.into()
        }
        other => authority_error(other),
    }
}

pub(super) async fn prove(
    conn: &mut PgConnection,
    source: &Execution,
    key: &str,
    dispatch: Option<&crate::models::WorkQueueDispatch>,
    admitted_queue: Option<&super::queue::QueueRecoverySource>,
) -> std::result::Result<
    (RecordedStartup, Option<super::queue::QueueRecoverySource>),
    RecoveryProofError,
> {
    use RecoveryUnavailable::{AuthorityUnavailable, UnsupportedSource};
    let admission = Admissions::require(conn, RuntimeOwner::Execution(source.id))
        .await
        .map_err(authority_error)?;
    let authority = &admission.authority;
    if authority.binding.action_ref() != source.action_ref
        || Some(authority.target_release_id) != source.pack_release
        || Some(&authority.target_release_digest) != source.pack_release_digest.as_ref()
        || authority.selected_refs != source.permission_set_refs
    {
        return Err(AuthorityUnavailable.into());
    }
    let queue = match (&authority.binding, &authority.attribution) {
        (InvocationBinding::Queue { .. }, RequestAttribution::QueueBatch { .. })
            if dispatch.is_some() || admitted_queue.is_some() =>
        {
            Some(
                super::queue::prove(conn, source, dispatch, admitted_queue, &admission, key)
                    .await?,
            )
        }
        (InvocationBinding::Action { .. }, RequestAttribution::Human { actor })
            if source.enforcement.is_none() && source.executor == Some(actor.identity_id) =>
        {
            None
        }
        (
            InvocationBinding::Rule { rule_ref, .. },
            RequestAttribution::Rule { rule_ref: original },
        ) if rule_ref == original => {
            let origin = RuleAuthorityRepository::runtime(conn, "execution", source.id)
                .await?
                .ok_or(AuthorityUnavailable)?;
            let rule = RuleRepository::find_by_id_for_share(conn, origin.rule_id)
                .await?
                .ok_or(AuthorityUnavailable)?;
            if rule.is_adhoc
                || &rule.r#ref != rule_ref
                || rule.r#ref != origin.rule_ref
                || rule.pack != origin.pack_id
                || origin.pack_id != authority.owner.pack_id
                || source.executor != Some(origin.identity_id)
            {
                return Err(AuthorityUnavailable.into());
            }
            None
        }
        _ => return Err(UnsupportedSource.into()),
    };
    AcceptedInputRepository::revalidate_execution(conn, source.id, key)
        .await
        .map_err(authority_error)?;
    Ok((
        RecordedStartup {
            sponsor: authority.owner.sponsor_identity_id,
            admission: admission.id,
            digest: admission.authority_digest,
        },
        queue,
    ))
}

pub(super) async fn attach(
    conn: &mut PgConnection,
    candidate: &RecoveryCandidate,
    execution: &Execution,
    key: &str,
    queue_dispatch: Option<QueueDispatchRebinding<'_>>,
) -> Result<()> {
    let source = &candidate.source;
    let retained = Admissions::inherit_for_entry_recovery(
        conn,
        source,
        &candidate.snapshot,
        candidate.selected_attempt,
        candidate.queue_source.is_some(),
    )
    .await?;
    let (_, observed) = prepare_observation(conn, source, &candidate.binding, key).await?;
    retained
        .attach_with_queue_dispatch(conn, RuntimeOwner::Execution(execution.id), queue_dispatch)
        .await?;
    RuleAuthorityRepository::copy_execution(conn, source.id, execution.id).await?;
    RecordedInputAuthorityRepository::copy(conn, "execution", source.id, "execution", execution.id)
        .await?;
    Secrets::copy_entity(
        &mut *conn,
        ENTITY_EXECUTION_CONFIG,
        source.id,
        ENTITY_EXECUTION_CONFIG,
        execution.id,
    )
    .await?;
    let accepted = Inputs::seal_execution_inputs(conn, execution.id, key).await?;
    for receipt in observed.iter().chain(&accepted) {
        receipt.ensure_fresh_on(conn).await?;
    }
    retained.ensure_fresh_on(conn).await
}
