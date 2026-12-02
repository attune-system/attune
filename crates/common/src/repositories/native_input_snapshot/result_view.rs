//! Genuine persisted-child result observations. No caller data, aliases or
//! pointer assertions can construct this finite native projection.
use super::*;
use std::collections::BTreeSet;

type ApprovalAvailabilityRow = (
    Id,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeResultContractKind {
    Workflow,
    Action { format: crate::models::OutputFormat },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeResultPointerMapping {
    view: String,
    source: String,
    decoded: Option<String>,
}
impl NativeResultPointerMapping {
    pub fn view_path(&self) -> &str {
        &self.view
    }
    pub fn source_path(&self) -> &str {
        &self.source
    }
    pub fn decoded_path(&self) -> Option<&str> {
        self.decoded.as_deref()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultFieldDisclosure {
    pub(super) path: String,
    pub(super) parents: Vec<(Id, InputSite)>,
    pub(super) origins: Vec<SecretOrigin>,
    pub(super) contributors: Vec<super::super::accepted_input::AcceptedContributorManifest>,
    pub(super) deadline: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultViewSource {
    pub(super) execution: Id,
    pub(super) admission: Id,
    pub(super) workflow: Id,
    pub(super) task_name: String,
    pub(super) status: String,
    pub(super) timed_out: bool,
    pub(super) target: BoundRuntimeTarget,
    pub(super) read_owner: super::super::runtime_read::RuntimeReadOwner,
    pub(super) transaction: String,
    pub(super) raw: Value,
    pub(super) version: Value,
    pub(super) contract: Option<Value>,
    pub(super) contract_kind: NativeResultContractKind,
    pub(super) output_policy: crate::output_policy::ResolvedOutputPolicy,
    pub(super) channel_fields: Vec<ArchivedField>,
    pub(super) binding_digest: String,
    pub(super) fields: Vec<ArchivedField>,
    pub(super) field_disclosures: Vec<ResultFieldDisclosure>,
    unavailable_fields: BTreeSet<String>,
    pub(super) contributors: Vec<super::super::accepted_input::AcceptedContributorManifest>,
    pub(super) parents: Vec<(Id, InputSite)>,
    pub(super) origins: Vec<SecretOrigin>,
    pub(super) mappings: Vec<NativeResultPointerMapping>,
}

pub(super) fn convert_encryption_metadata(
    source: &mut ResultViewSource,
    conversion: &crate::repositories::encryption_conversion::VerifierConversion<'_>,
) -> Result<()> {
    validate_storage(source)?;
    for contributor in &source.contributors {
        contributor.validate()?;
    }
    super::encryption_conversion::fields(&mut source.fields, conversion)?;
    super::encryption_conversion::fields(&mut source.channel_fields, conversion)?;
    source.version["channel_ciphertext_digest"] =
        json!(hash(&serde_json::to_value(&source.channel_fields)?)?);
    source.version["ciphertext_digest"] = json!(hash(&serde_json::to_value(&source.fields)?)?);
    validate_storage(source)
}

/// Private selection guard copied only from an authenticated prepared view.
pub(crate) struct NativeResultSelectionGuard {
    task: String,
    mappings: Vec<NativeResultPointerMapping>,
    unavailable: BTreeSet<String>,
}
impl NativeResultSelectionGuard {
    pub(crate) fn allows(&self, path: &str) -> bool {
        available_selection_path(&self.task, &self.mappings, &self.unavailable, path).is_some()
    }
}

pub struct PreparedNativeResultView {
    pub(crate) transaction: String,
    pub(crate) renderer: Id,
    pub(crate) snapshot: Id,
    pub(crate) value: Value,
    pub(crate) task_name: String,
    pub(crate) fence: ApprovalEffectFence,
    unavailable_fields: BTreeSet<String>,
    pub(super) source: ResultViewSource,
    pub(super) archived: bool,
}
impl PreparedNativeResultView {
    pub(crate) fn selection_guard(&self) -> NativeResultSelectionGuard {
        NativeResultSelectionGuard {
            task: self.source.task_name.clone(),
            mappings: self.source.mappings.clone(),
            unavailable: self.unavailable_fields.clone(),
        }
    }
    pub fn snapshot(&self) -> Id {
        self.snapshot
    }
    pub fn value(&self) -> &Value {
        &self.value
    }
    pub fn source_execution(&self) -> Id {
        self.source.execution
    }
    pub fn workflow(&self) -> Id {
        self.source.workflow
    }
    pub fn mappings(&self) -> &[NativeResultPointerMapping] {
        &self.source.mappings
    }
    pub fn contract_kind(&self) -> NativeResultContractKind {
        self.source.contract_kind
    }
    pub fn ensure_fresh(&self) -> Result<()> {
        self.fence.ensure_fresh()
    }
    pub async fn ensure_fresh_on(&self, conn: &mut PgConnection) -> Result<()> {
        require_transaction(conn, &self.transaction).await?;
        self.fence.ensure_fresh_on(conn).await
    }
    /// Target phase only. Compare held source buffers/contracts, then publish
    /// this actual result observation. No source IAM lookup or new authority.
    pub async fn finalize(&self, conn: &mut PgConnection) -> Result<()> {
        self.require_current(conn).await?;
        if self.archived {
            return Err(denied());
        }
        let changed=sqlx::query("INSERT INTO runtime_native_result_view_release(snapshot,source_admission,source_execution,release_transaction) VALUES($1,$2,$3,pg_current_xact_id()::TEXT) ON CONFLICT DO NOTHING")
            .bind(self.snapshot).bind(self.source.admission).bind(self.source.execution).execute(&mut *conn).await?;
        if changed.rows_affected() != 1 {
            return Err(denied());
        }
        self.ensure_fresh_on(conn).await
    }
    pub async fn require_current(&self, conn: &mut PgConnection) -> Result<()> {
        self.ensure_fresh_on(conn).await?;
        if self.archived {
            require_release(conn, self.snapshot, &self.source).await?;
        } else {
            compare_current(conn, &self.source).await?;
        }
        self.ensure_fresh_on(conn).await
    }
}

impl NativeInputSnapshotRepository {
    pub(crate) async fn native_shorthand_source(
        conn: &mut PgConnection,
        renderer: Id,
        snapshot: Id,
        path: &str,
        key: Option<&str>,
        pending: bool,
    ) -> Result<(InputSite, Option<String>, Option<Value>)> {
        let (body, value) = if let Some(key) = key {
            let (body, value, _, _) = load(conn, snapshot, key).await?;
            (body, Some(value))
        } else {
            let (body, _, _, _) = load_encrypted(conn, snapshot).await?;
            (body, None)
        };
        let Source::ResultView(source) = &body.source else {
            return Err(denied());
        };
        let record = RuntimeAuthorityRepository::require_retained_admission(conn, renderer).await?;
        if body.renderer != renderer
            || body.execution != record.owner_id
            || body.authority != record.authority.0
        {
            return Err(denied());
        }
        if !pending || source.transaction != transaction(conn).await? {
            require_release(conn, snapshot, source).await?;
        }
        if let (Some(value), Some(key)) = (&value, key) {
            validate_value(conn, snapshot, source, value, key).await?;
        }
        let child =
            RuntimeAuthorityRepository::require_retained_admission(conn, source.admission).await?;
        let InvocationBinding::WorkflowTask {
            workflow_ref,
            task_path,
            ..
        } = &child.authority.binding
        else {
            return Err(denied());
        };
        if child.owner_id != source.execution
            || workflow_ref != record.authority.binding.action_ref()
        {
            return Err(denied());
        }
        let graph = workflow_definition(conn, &record).await?;
        let task = canonical_task_path(&graph, task_path).ok_or_else(denied)?;
        let prefix = format!("/workflow{task}");
        let suffix = path.strip_prefix(&prefix).ok_or_else(denied)?;
        let tokens = suffix
            .strip_prefix('/')
            .ok_or_else(denied)?
            .split('/')
            .collect::<Vec<_>>();
        let when = match tokens.as_slice() {
            ["publish", ordinal] if ordinal.parse::<usize>().is_ok() => {
                let raw_task = graph.pointer(&task).ok_or_else(denied)?;
                require_legacy_publish_success(raw_task, &source.version)?;
                None
            }
            ["next", index, "publish", ordinal]
                if index.parse::<usize>().is_ok() && ordinal.parse::<usize>().is_ok() =>
            {
                let when = format!("{prefix}/next/{index}/when");
                graph
                    .pointer(when.strip_prefix("/workflow").ok_or_else(denied)?)
                    .filter(|value| !value.is_null())
                    .map(|_| when)
            }
            _ => return Err(denied()),
        };
        let variable = graph
            .pointer(path.strip_prefix("/workflow").ok_or_else(denied)?)
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty() && !name.contains("{{"))
            .ok_or_else(denied)?;
        Ok((
            InputSite {
                execution: record.owner_id,
                kind: super::super::inherited_input::InputEntityKind::WorkflowVariables,
                purpose: InputSitePurpose::Value,
                path: format!("/{}", variable.replace('~', "~0").replace('/', "~1")),
            },
            when,
            value,
        ))
    }
    pub(super) async fn prepare_result_source(
        conn: &mut PgConnection,
        record: &super::super::runtime_authority::RuntimeAdmissionRecord,
        child: Id,
        key: &str,
    ) -> Result<(ResultViewSource, Value, ApprovalEffectFence)> {
        use super::super::{
            schema_contract::{BindingOwner, SchemaContractRepository},
            FindById,
        };
        let renderer = record.owner_id;
        let outcome = InheritedInputRepository::prepare_outcome(conn, renderer, child).await?;
        sqlx::query("SELECT id FROM execution WHERE id=$1 FOR SHARE")
            .bind(child)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(denied)?;
        let row = super::super::execution::ExecutionRepository::find_by_id(&mut *conn, child)
            .await?
            .ok_or_else(denied)?;
        let metadata = row.workflow_task.as_ref().ok_or_else(denied)?;
        if row.parent != Some(renderer)
            || outcome.execution() != child
            || outcome.task_name() != metadata.task_name
        {
            return Err(denied());
        }
        let admission = RuntimeAuthorityRepository::execution_admission(conn, child)
            .await?
            .ok_or_else(denied)?;
        let fence = RuntimeAuthorityRepository::retained_admission_fence(conn, record.id)
            .await?
            .intersect(
                &RuntimeAuthorityRepository::retained_admission_fence(conn, admission.id).await?,
            );
        let binding = SchemaContractRepository::find(conn, BindingOwner::Execution, child)
            .await?
            .ok_or_else(denied)?;
        binding.validate()?;
        let executable = row.executable_snapshot.as_ref().ok_or_else(denied)?;
        if row.action != Some(executable.executable.action.id)
            || row.action_ref != executable.executable.action.r#ref
            || row.pack_release != Some(executable.release.id)
            || row.pack_release_digest.as_deref() != Some(executable.release.digest.as_str())
            || binding.input.source
                != (crate::value_schema::SourceIdentity::Released {
                    component_ref: executable.executable.action.r#ref.clone(),
                    release_id: executable.release.id,
                    release_digest: executable.release.digest.clone(),
                })
        {
            return Err(denied());
        }
        let contract = binding
            .output
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;
        let raw = row.result.clone().unwrap_or(Value::Null);
        let contract_kind = if executable.executable.workflow_definition.is_some() {
            NativeResultContractKind::Workflow
        } else {
            NativeResultContractKind::Action {
                format: executable.executable.action.output_format,
            }
        };
        sqlx::query("SELECT id FROM execution_secret_value WHERE entity_type IN ('execution_result','execution_output_channel') AND entity_id=$1 ORDER BY entity_type,json_path FOR SHARE").bind(child).fetch_all(&mut *conn).await?;
        let fields = load_fields(conn, "execution_result", child).await?;
        let channel_fields = load_fields(conn, "execution_output_channel", child).await?;
        validate_output_fields(&raw, &fields, &channel_fields, child)?;
        let restored = crate::secret_values::restore_secret_values(
            raw.clone(),
            &fields.iter().map(ArchivedField::stored).collect::<Vec<_>>(),
            key,
        )?;
        require_only_channel_markers(&restored, child)?;
        let parents = Vec::new();
        let origins = vec![SecretOrigin::Entity {
            entity_type: "execution_result".into(),
            entity_id: child,
            path: String::new(),
        }];
        let schema_sources = schema_sources(&restored, &contract, contract_kind, child)?;
        if schema_sources.iter().any(|(path, _)| {
            !fields.iter().any(|field| {
                field.json_path == *path
                    || field.json_path.is_empty()
                    || path
                        .strip_prefix(&field.json_path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
        }) {
            return Err(denied());
        }
        let mut field_disclosures = Vec::new();
        let mut unavailable_fields = BTreeSet::new();
        let mut available_value = raw.clone();
        for field in &fields {
            let provenance = field.provenance()?;
            if provenance.origins.is_empty() {
                return Err(denied());
            }
            if !field_sources_available(conn, child, &provenance.origins, true).await? {
                unavailable_fields.insert(field.json_path.clone());
                continue;
            }
            let disclosure =
                prepare_field_disclosure(conn, child, field, &restored, &schema_sources, key)
                    .await?;
            available_value = crate::secret_values::restore_secret_values(
                available_value,
                &[field.stored()],
                key,
            )?;
            field_disclosures.push(disclosure);
        }
        // A completed producer's input CONTROL receipts authorized its earlier
        // invocation, not observation of its author-classified public output.
        // The consuming execution/outcome authority remains checked above;
        // selected protected fields carry their own exact receipt guards.
        let contributors = Vec::new();
        let resolved = RuntimeTargetRepository::resolve(
            conn,
            RuntimeTarget::Execution(child),
            record.authority.owner.sponsor_identity_id,
        )
        .await?
        .ok_or_else(denied)?;
        let (value, mappings) = project(&available_value)?;
        let mut version:Value=sqlx::query_scalar("SELECT jsonb_build_object('updated',updated,'status',status,'workflow_task',workflow_task) FROM execution WHERE id=$1").bind(child).fetch_one(&mut *conn).await?;
        version["projection_digest"] = json!(hash(&raw)?);
        version["ciphertext_digest"] = json!(hash(&serde_json::to_value(&fields)?)?);
        version["contract_digest"] = json!(contract.as_ref().map(hash).transpose()?);
        version["contract_kind"] = serde_json::to_value(contract_kind)?;
        version["output_policy"] = serde_json::to_value(binding.output_policy)?;
        version["field_disclosures_digest"] = json!(hash(&serde_json::to_value((
            &field_disclosures,
            &unavailable_fields
        ))?)?);
        version["channel_ciphertext_digest"] =
            json!(hash(&serde_json::to_value(&channel_fields)?)?);
        let source = ResultViewSource {
            execution: child,
            admission: admission.id,
            workflow: metadata.workflow_execution,
            task_name: metadata.task_name.clone(),
            status: serde_json::to_value(row.status)?
                .as_str()
                .ok_or_else(denied)?
                .into(),
            timed_out: metadata.timed_out,
            target: bound_target(child, &resolved)?,
            read_owner: super::super::runtime_read::RuntimeReadOwner::of(&resolved),
            transaction: transaction(conn).await?,
            raw,
            version,
            contract,
            contract_kind,
            output_policy: binding.output_policy,
            channel_fields,
            binding_digest: hash(&serde_json::to_value(&binding)?)?,
            fields,
            field_disclosures,
            unavailable_fields,
            contributors,
            parents,
            origins,
            mappings,
        };
        validate_storage(&source)?;
        fence.ensure_fresh_on(conn).await?;
        Ok((source, value, fence))
    }

    pub async fn prepare_native_result_view(
        conn: &mut PgConnection,
        renderer: Id,
        child: Id,
        key: &str,
    ) -> Result<PreparedNativeResultView> {
        let record = DeclaredInputRepository::require_source(conn, renderer).await?;
        let (source, value, fence) = Self::prepare_result_source(conn, &record, child, key).await?;
        let body = Body {
            renderer: record.id,
            execution: renderer,
            task_path: String::new(),
            authority: record.authority.0.clone(),
            approval_deadline: fence.approval_deadline(),
            source: Source::ResultView(source.clone()),
        };
        let snapshot = save(conn, &body, &value, key).await?;
        for (receipt, _) in source.parents.iter().chain(
            source
                .field_disclosures
                .iter()
                .flat_map(|field| field.parents.iter()),
        ) {
            sqlx::query("INSERT INTO runtime_native_input_snapshot_parent(snapshot,receipt) VALUES($1,$2) ON CONFLICT DO NOTHING").bind(snapshot).bind(receipt).execute(&mut *conn).await?;
        }
        sqlx::query(
            "INSERT INTO runtime_native_input_snapshot_admission(snapshot,admission) VALUES($1,$2)",
        )
        .bind(snapshot)
        .bind(source.admission)
        .execute(&mut *conn)
        .await?;
        archive_wait(conn, snapshot, &source.fields).await?;
        fence.ensure_fresh_on(conn).await?;
        Ok(PreparedNativeResultView {
            transaction: source.transaction.clone(),
            renderer: record.id,
            snapshot,
            value,
            task_name: source.task_name.clone(),
            fence,
            unavailable_fields: source.unavailable_fields.clone(),
            source,
            archived: false,
        })
    }

    pub async fn replay_native_result_view(
        conn: &mut PgConnection,
        renderer: Id,
        snapshot: Id,
        key: &str,
    ) -> Result<PreparedNativeResultView> {
        let (body, value, _, _) = load(conn, snapshot, key).await?;
        let Source::ResultView(source) = body.source else {
            return Err(denied());
        };
        let record = DeclaredInputRepository::require_source(conn, renderer).await?;
        if body.renderer != record.id
            || body.execution != renderer
            || body.authority != record.authority.0
        {
            return Err(denied());
        }
        require_release(conn, snapshot, &source).await?;
        validate_value(conn, snapshot, &source, &value, key).await?;
        let mut fence = RuntimeAuthorityRepository::retained_admission_fence(conn, record.id)
            .await?
            .intersect(
                &RuntimeAuthorityRepository::retained_admission_fence(conn, source.admission)
                    .await?,
            )
            .intersect(&ApprovalEffectFence::from_input_approval(
                body.approval_deadline,
            )?);
        fence = fence.intersect(&result_parent_fence(conn, &source.parents, key).await?);
        let mut unavailable_fields = source.unavailable_fields.clone();
        for field in &source.field_disclosures {
            if result_field_available(conn, source.execution, field).await? {
                let field_fence = ApprovalEffectFence::from_input_approval(field.deadline)?
                    .intersect(&result_parent_fence(conn, &field.parents, key).await?);
                fence = fence.intersect(&field_fence);
            } else {
                unavailable_fields.insert(field.path.clone());
            }
        }
        let value = if unavailable_fields == source.unavailable_fields {
            value
        } else {
            // Keep the authenticated storage and its pointer mappings intact.
            // The new projection can omit aliases of a withheld field.
            let restored = restore_available_fields(&source, &unavailable_fields, key)?;
            if unavailable_fields.contains("") {
                restored
            } else {
                let (value, mappings) =
                    project_with_data_aliases(&restored, !unavailable_fields.contains("/data"))?;
                if mappings
                    .iter()
                    .any(|mapping| !source.mappings.contains(mapping))
                {
                    return Err(denied());
                }
                value
            }
        };
        fence.ensure_fresh_on(conn).await?;
        Ok(PreparedNativeResultView {
            transaction: transaction(conn).await?,
            renderer: record.id,
            snapshot,
            value,
            task_name: source.task_name.clone(),
            fence,
            unavailable_fields,
            source,
            archived: true,
        })
    }
}

/// The canonical parser gives a publish-only legacy task an implicit succeeded
/// transition. Authenticate that finite gate from the actual archived child
/// version, not a fabricated /when declaration or a supplied outcome Boolean.
fn require_legacy_publish_success(task: &Value, version: &Value) -> Result<()> {
    if version.get("status").and_then(Value::as_str) != Some("completed")
        || task
            .get("publish")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return Err(denied());
    }
    // Task::normalize_transitions gives populated explicit next precedence.
    // Empty next still normalizes the finite legacy publish-only form.
    if task
        .get("next")
        .is_some_and(|next| next.as_array().is_none_or(|next| !next.is_empty()))
        || ["on_success", "on_failure", "on_complete", "on_timeout"]
            .iter()
            .any(|name| task.get(*name).is_some_and(|value| !value.is_null()))
        || task.get("decision").is_some_and(|decisions| {
            decisions
                .as_array()
                .is_none_or(|decisions| !decisions.is_empty())
        })
    {
        return Err(denied());
    }
    Ok(())
}

async fn prepare_field_disclosure(
    conn: &mut PgConnection,
    child: Id,
    field: &ArchivedField,
    restored: &Value,
    schema_sources: &[(String, Vec<SecretOrigin>)],
    key: &str,
) -> Result<ResultFieldDisclosure> {
    let provenance = field.provenance()?;
    let mut parents = Vec::new();
    let mut origins = Vec::new();
    let mut ordinary = Vec::new();
    let mut fence = ApprovalEffectFence::from_input_approval(None)?;
    let mut value_source = false;
    if provenance.origins.is_empty() {
        return Err(denied());
    }
    for origin in provenance.origins {
        if super::super::immutable_input_origin::is_input_receipt(&origin) {
            let parent = InheritedInputRepository::receipt_source_site(conn, &origin).await?;
            let context =
                InheritedInputRepository::receipt_context(conn, &parent.1, &origin, key).await?;
            let original_path = if parent.1.execution == child
                && parent.1.kind == super::super::inherited_input::InputEntityKind::ExecutionResult
                && covers(&field.json_path, &parent.1.path)
            {
                &parent.1.path
            } else {
                &field.json_path
            };
            if parent.1.purpose == InputSitePurpose::Value
                && Some(context.accepted_value()) != restored.pointer(original_path)
            {
                return Err(denied());
            }
            value_source |= parent.1.purpose == InputSitePurpose::Value;
            fence = fence.intersect(context.accepted_fence());
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        } else if schema_sources
            .iter()
            .any(|(path, origins)| covers(&field.json_path, path) && origins.contains(&origin))
        {
            // Canonical schema redaction, including the producer's
            // protected whole-result fallback for an invalid output.
            value_source = true;
        } else {
            if matches!(origin, SecretOrigin::Local { .. }) {
                return Err(denied());
            }
            ordinary.push(origin.clone());
            value_source = true;
        }
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    if !value_source {
        return Err(denied());
    }

    let contributors = if ordinary.is_empty() {
        Vec::new()
    } else {
        let (authorities, manifests) =
            super::super::accepted_input::AcceptedInputRepository::source_contributors(conn, child)
                .await?;
        super::super::immutable_input_origin::ImmutableInputOriginRepository::require(
            conn,
            &authorities,
            &ordinary,
        )
        .await?;
        manifests
    };
    Ok(ResultFieldDisclosure {
        path: field.json_path.clone(),
        parents,
        origins,
        contributors,
        deadline: fence.approval_deadline(),
    })
}

/// Only explicit absence/revocation is an unavailable field. Structural receipt
/// validation and graph limits still fail the entire preparation on corruption.
async fn field_sources_available(
    conn: &mut PgConnection,
    child: Id,
    sources: &[SecretOrigin],
    check_grants: bool,
) -> Result<bool> {
    let mut pending: Vec<_> = sources
        .iter()
        .cloned()
        .map(|origin| (origin, false))
        .collect();
    let mut receipts = BTreeSet::new();
    let mut work = 0usize;
    while let Some((origin, receipt_leaf)) = pending.pop() {
        work += 1;
        if work > 256 {
            return Err(denied());
        }
        if super::super::immutable_input_origin::is_input_receipt(&origin) {
            let SecretOrigin::Entity { entity_id, .. } = &origin else {
                return Err(denied());
            };
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM runtime_input_receipt WHERE id=$1)",
            )
            .bind(entity_id)
            .fetch_one(&mut *conn)
            .await?;
            if !exists {
                return Ok(false);
            }
            if !receipts.insert(*entity_id) {
                continue;
            }
            InheritedInputRepository::receipt_source_site(conn, &origin).await?;
            // The typed inventory validates proof digests and bounded parent
            // identities before any availability decision is trusted.
            let inventory = InheritedInputRepository::retention_parents(conn, *entity_id).await?;
            let approvals:Vec<ApprovalAvailabilityRow>=sqlx::query_as("SELECT id,revoked_at,expires_at FROM runtime_external_approval WHERE id=ANY($1) ORDER BY id FOR SHARE").bind(inventory.approvals()).fetch_all(&mut *conn).await?;
            if approvals.len() != inventory.approvals().len()
                || approvals.iter().any(|(_, revoked, expires)| {
                    revoked.is_some()
                        || expires.is_some_and(|deadline| deadline <= chrono::Utc::now())
                })
            {
                return Ok(false);
            }
            let admissions:Vec<(Id,Option<chrono::DateTime<chrono::Utc>>)>=sqlx::query_as("SELECT id,revoked_at FROM runtime_authority_admission WHERE id=ANY($1) ORDER BY id FOR SHARE").bind(inventory.admissions()).fetch_all(&mut *conn).await?;
            if admissions.len() != inventory.admissions().len()
                || admissions.iter().any(|(_, revoked)| revoked.is_some())
            {
                return Ok(false);
            }
            for parent in inventory.receipts() {
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM runtime_input_receipt WHERE id=$1)",
                )
                .bind(parent)
                .fetch_one(&mut *conn)
                .await?;
                if !exists {
                    return Ok(false);
                }
                // Parent IDs are authenticated by the inventory, while site
                // descriptors are loaded and checked by the original reader.
                let row: Value =
                    sqlx::query_scalar("SELECT proof FROM runtime_input_receipt WHERE id=$1")
                        .bind(parent)
                        .fetch_one(&mut *conn)
                        .await?;
                let site: InputSite =
                    serde_json::from_value(row.get("site").cloned().ok_or_else(denied)?)?;
                pending.push((
                    SecretOrigin::Entity {
                        entity_type: site.kind.origin_kind(site.purpose),
                        entity_id: *parent,
                        path: site.path,
                    },
                    true,
                ));
            }
            pending.extend(
                inventory
                    .origins()
                    .iter()
                    .cloned()
                    .map(|origin| (origin, true)),
            );
        } else if let SecretOrigin::Entity {
            entity_type,
            entity_id,
            path,
        } = &origin
        {
            if entity_type == super::super::runtime_read::ENTITY_RUNTIME_READ {
                if !matches!(&origin,SecretOrigin::Entity{path,..} if path.is_empty()) {
                    return Err(denied());
                }
                let admission: Option<Id> = sqlx::query_scalar(
                    "SELECT admission FROM execution_runtime_read_origin WHERE id=$1 FOR SHARE",
                )
                .bind(entity_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some(admission) = admission else {
                    return Ok(false);
                };
                // Validate the immutable origin before treating its source's
                // explicit revocation as field unavailability.
                let read =
                    super::super::runtime_read::RuntimeReadRepository::find(&mut *conn, *entity_id)
                        .await?;
                let state: Option<Option<chrono::DateTime<chrono::Utc>>> = sqlx::query_scalar(
                    "SELECT revoked_at FROM runtime_authority_admission WHERE id=$1 FOR SHARE",
                )
                .bind(admission)
                .fetch_optional(&mut *conn)
                .await?;
                if !matches!(state, Some(None)) {
                    return Ok(false);
                }
                if !receipt_leaf {
                    let record = RuntimeAuthorityRepository::execution_admission(conn, child)
                        .await?
                        .ok_or_else(denied)?;
                    if !super::super::runtime_read::RuntimeReadRepository::target_available(
                        conn,
                        &read.target,
                        record.authority.owner.sponsor_identity_id,
                    )
                    .await?
                    {
                        return Ok(false);
                    }
                }
                pending.extend(
                    read.provenance
                        .into_iter()
                        .flat_map(|provenance| provenance.origins)
                        .map(|origin| (origin, receipt_leaf)),
                );
                pending.extend(
                    read.parents
                        .into_iter()
                        .flat_map(|parent| parent.provenance.origins)
                        .map(|origin| (origin, receipt_leaf)),
                );
            } else if matches!(
                entity_type.as_str(),
                crate::secret_values::ENTITY_INQUIRY_OPTIONS
                    | crate::secret_values::ENTITY_INQUIRY_RESPONSE
            ) {
                if !receipt_leaf
                    && !inquiry_source_available(conn, child, *entity_id, entity_type).await?
                {
                    return Ok(false);
                }
            } else if matches!(
                entity_type.as_str(),
                "execution_config" | "execution_result" | "workflow_variables"
            ) {
                if receipt_leaf {
                    continue;
                }
                let owner_exists: bool = if entity_type == "workflow_variables" {
                    sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM workflow_execution WHERE execution=$1)",
                    )
                    .bind(entity_id)
                    .fetch_one(&mut *conn)
                    .await?
                } else {
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM execution WHERE id=$1)")
                        .bind(entity_id)
                        .fetch_one(&mut *conn)
                        .await?
                };
                if !owner_exists {
                    return Ok(false);
                }
                let fields=super::super::execution_secret_value::ExecutionSecretValueRepository::find_bounded_provenance(&mut *conn,&[entity_type.as_str()],&[*entity_id]).await?;
                if fields.len() > 256 {
                    return Err(denied());
                }
                for field in fields.into_iter().filter(|field| {
                    covers(&field.json_path, path) || covers(path, &field.json_path)
                }) {
                    let provenance = if field.source_kind == "provenance" {
                        serde_json::from_str::<crate::secret_provenance::SecretProvenance>(
                            field.source_ref.as_deref().ok_or_else(denied)?,
                        )?
                    } else if field.source_kind == "parameter_schema"
                        && field.source_ref.as_deref() == Some(field.json_path.as_str())
                    {
                        crate::secret_values::SecretSource::ParameterSchema {
                            path: field.json_path,
                        }
                        .provenance()
                    } else {
                        return Err(denied());
                    };
                    if provenance.origins.is_empty() {
                        return Err(denied());
                    }
                    pending.extend(
                        provenance
                            .origins
                            .into_iter()
                            .map(|origin| (origin, receipt_leaf)),
                    );
                }
            } else if entity_type
                == super::super::component_configuration::ENTITY_COMPONENT_CONFIGURATION
            {
                use super::super::component_configuration::ComponentConfigurationRepository as Configurations;
                let Some(revision) = Configurations::find(&mut *conn, *entity_id).await? else {
                    return Ok(false);
                };
                if !Configurations::owner_survives(conn, &revision).await? {
                    return Ok(false);
                }
            } else if matches!(
                entity_type.as_str(),
                super::super::event_origin::EVENT_SOURCE_PAYLOAD
                    | super::super::event_origin::EVENT_SOURCE_CONFIG
            ) {
                use super::super::event_origin::EventOriginRepository as Events;
                let Some((_, evidence)) = Events::evidence_many(&mut *conn, &[*entity_id])
                    .await?
                    .pop()
                else {
                    return Ok(false);
                };
                let Some(event) = super::super::event::EventRepository::find_by_identity(
                    &mut *conn,
                    evidence.event,
                    evidence.created,
                )
                .await?
                else {
                    return Ok(false);
                };
                if !evidence.matches(&event) {
                    return Ok(false);
                }
                pending.extend(
                    evidence
                        .parent(entity_type, path)?
                        .origins
                        .iter()
                        .cloned()
                        .map(|origin| (origin, receipt_leaf)),
                );
            } else if matches!(
                entity_type.as_str(),
                super::super::sensor_schema::ENTITY_SENSOR_GENERATION_CONFIG
                    | super::super::sensor_schema::ENTITY_SENSOR_GENERATION_RULE_CONFIG
                    | super::super::sensor_schema::ENTITY_SENSOR_RULE_DELIVERY_CONFIG
            ) {
                let mut frontier =
                    super::super::sensor_read_origin::SensorOriginFrontier::default();
                frontier
                    .prepare_provenance(
                        conn,
                        &[crate::secret_provenance::SecretProvenance {
                            origins: vec![origin.clone()],
                            templates: vec![],
                        }],
                    )
                    .await?;
                let generation = if entity_type
                    == super::super::sensor_schema::ENTITY_SENSOR_RULE_DELIVERY_CONFIG
                {
                    frontier.delivery(*entity_id).ok_or_else(denied)?.0
                } else {
                    *entity_id
                };
                frontier.validated_binding(conn, generation).await?;
            } else if !receipt_leaf
                || !matches!(
                    entity_type.as_str(),
                    "cache_namespace"
                        | "queue_item_result"
                        | "ordinary_success_metadata"
                        | "wait_completion_metadata"
                        | "ordinary_iteration_outcome"
                        | "workflow_failure_metadata"
                )
            {
                return Err(denied());
            }
        } else if matches!(origin, SecretOrigin::QueueItem { .. }) {
            // The typed receipt reader validates accepted input values and
            // their fences. Ordinary result provenance needs the live target.
            if receipt_leaf {
                continue;
            }
            let record = RuntimeAuthorityRepository::execution_admission(conn, child)
                .await?
                .ok_or_else(denied)?;
            if RuntimeTargetRepository::resolve_recorded_queue_item(
                conn,
                record.authority.owner.sponsor_identity_id,
                &origin,
            )
            .await?
            .is_none()
            {
                return Ok(false);
            }
        } else if let SecretOrigin::Key(key) = origin {
            // Receipt validation owns the retained proof and its authority
            // fence. Ordinary Key provenance still requires a live source.
            if receipt_leaf {
                continue;
            }
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM key WHERE id=$1)")
                .bind(key.key_id)
                .fetch_one(&mut *conn)
                .await?;
            if !exists {
                return Ok(false);
            }
            if !check_grants {
                let record = RuntimeAuthorityRepository::execution_admission(conn, child)
                    .await?
                    .ok_or_else(denied)?;
                let mut ownership = super::super::iam_ownership::VerifiedKeyOrigins::default();
                if ownership
                    .retain_recorded(conn, record.authority.owner.sponsor_identity_id, &key)
                    .await?
                    .is_none()
                {
                    return Ok(false);
                }
                continue;
            }
            let (authorities, _) =
                super::super::accepted_input::AcceptedInputRepository::source_contributors(
                    conn, child,
                )
                .await?;
            for authority in &authorities {
                for action in [crate::rbac::Action::Read]
                    .into_iter()
                    .chain(key.encrypted.then_some(crate::rbac::Action::Decrypt))
                {
                    if !super::super::recorded_input_authority::RecordedInputAuthorityRepository::key_origin_allowed(conn,authority,&key,action).await? {return Ok(false);}
                }
            }
        }
    }
    Ok(true)
}

async fn result_field_available(
    conn: &mut PgConnection,
    execution: Id,
    field: &ResultFieldDisclosure,
) -> Result<bool> {
    Ok(field
        .deadline
        .is_none_or(|deadline| deadline > chrono::Utc::now())
        && field_sources_available(conn, execution, &field.origins, false).await?)
}

async fn result_parent_fence(
    conn: &mut PgConnection,
    parents: &[(Id, InputSite)],
    key: &str,
) -> Result<ApprovalEffectFence> {
    let mut fence = ApprovalEffectFence::from_input_approval(None)?;
    for (receipt, site) in parents {
        let origin = SecretOrigin::Entity {
            entity_type: site.kind.origin_kind(site.purpose),
            entity_id: *receipt,
            path: site.path.clone(),
        };
        let context = Box::pin(InheritedInputRepository::receipt_context(
            conn, site, &origin, key,
        ))
        .await?;
        fence = fence.intersect(context.accepted_fence());
    }
    Ok(fence)
}

async fn inquiry_source_available(
    conn: &mut PgConnection,
    child: Id,
    id: Id,
    kind: &str,
) -> Result<bool> {
    use super::super::{
        execution::ExecutionRepository, inquiry::InquiryRepository,
        inquiry_schema::InquirySchemaRepository, FindById,
    };

    let record = RuntimeAuthorityRepository::execution_admission(conn, child)
        .await?
        .ok_or_else(denied)?;
    let principal = record.authority.owner.sponsor_identity_id;
    let Some(target) =
        RuntimeTargetRepository::resolve(conn, RuntimeTarget::Inquiry(id), principal).await?
    else {
        return Ok(false);
    };
    let Some(inquiry) = InquiryRepository::find_by_id(&mut *conn, id).await? else {
        return Ok(false);
    };
    if kind == crate::secret_values::ENTITY_INQUIRY_RESPONSE
        && (inquiry.status != crate::models::InquiryStatus::Responded || inquiry.response.is_none())
    {
        return Ok(false);
    }
    let Some(schema) = InquirySchemaRepository::find(&mut *conn, id).await? else {
        return Ok(false);
    };
    let Some(creator) =
        ExecutionRepository::find_by_id(&mut *conn, inquiry.created_by_execution).await?
    else {
        return Ok(false);
    };
    let Some(snapshot) = creator.executable_snapshot.as_ref() else {
        return Ok(false);
    };
    Ok(
        schema.binding.contract.source.component_ref() == creator.action_ref
            && snapshot.executable.action.r#ref == creator.action_ref
            && target.pack_id() == Some(snapshot.executable.action.pack),
    )
}

pub(super) fn validate_storage(source: &ResultViewSource) -> Result<()> {
    validate_output_fields(
        &source.raw,
        &source.fields,
        &source.channel_fields,
        source.execution,
    )?;
    if source.version.get("projection_digest") != Some(&json!(hash(&source.raw)?))
        || source.version.get("ciphertext_digest")
            != Some(&json!(hash(&serde_json::to_value(&source.fields)?)?))
        || source.version.get("contract_digest")
            != Some(&json!(source.contract.as_ref().map(hash).transpose()?))
        || source.version.get("contract_kind") != Some(&serde_json::to_value(source.contract_kind)?)
        || source.version.get("output_policy") != Some(&serde_json::to_value(source.output_policy)?)
        || source.version.get("field_disclosures_digest")
            != Some(&json!(hash(&serde_json::to_value((
                &source.field_disclosures,
                &source.unavailable_fields
            ))?)?))
        || source.version.get("channel_ciphertext_digest")
            != Some(&json!(hash(&serde_json::to_value(
                &source.channel_fields
            )?)?))
    {
        return Err(denied());
    }
    if source.execution <= 0
        || source.admission <= 0
        || source.workflow <= 0
        || source.target.id != source.execution
        || source.target.kind != "execution"
        || source.task_name.is_empty()
        || source.transaction.is_empty()
        || source.fields.len()
            + source.channel_fields.len()
            + source
                .field_disclosures
                .iter()
                .map(|field| field.parents.len() + field.origins.len() + field.contributors.len())
                .sum::<usize>()
            + source.parents.len()
            + source.origins.len()
            + source.contributors.len()
            + source.mappings.len()
            > 256
    {
        return Err(denied());
    }
    if !matches!(
        source.status.as_str(),
        "completed" | "failed" | "timeout" | "cancelled" | "abandoned"
    ) {
        return Err(denied());
    }
    if source.binding_digest.is_empty()
        || source.version.get("status").and_then(Value::as_str) != Some(source.status.as_str())
        || source
            .version
            .pointer("/workflow_task/task_name")
            .and_then(Value::as_str)
            != Some(source.task_name.as_str())
        || source
            .version
            .pointer("/workflow_task/workflow_execution")
            .and_then(Value::as_i64)
            != Some(source.workflow)
        || source
            .version
            .pointer("/workflow_task/timed_out")
            .and_then(Value::as_bool)
            != Some(source.timed_out)
        || !source.origins.contains(&SecretOrigin::Entity {
            entity_type: "execution_result".into(),
            entity_id: source.execution,
            path: String::new(),
        })
    {
        return Err(denied());
    }
    let expected = source
        .fields
        .iter()
        .map(|field| field.json_path.clone())
        .collect::<BTreeSet<_>>();
    let disclosed = source
        .field_disclosures
        .iter()
        .map(|field| field.path.clone())
        .collect::<BTreeSet<_>>();
    if disclosed.len() != source.field_disclosures.len()
        || !disclosed.is_disjoint(&source.unavailable_fields)
        || disclosed
            .union(&source.unavailable_fields)
            .cloned()
            .collect::<BTreeSet<_>>()
            != expected
    {
        return Err(denied());
    }
    for disclosure in &source.field_disclosures {
        if disclosure.parents.len() + disclosure.origins.len() + disclosure.contributors.len() > 256
        {
            return Err(denied());
        }
        for manifest in &disclosure.contributors {
            manifest.validate()?;
        }
        let stored = source
            .fields
            .iter()
            .find(|field| field.json_path == disclosure.path)
            .ok_or_else(denied)?
            .provenance()?;
        if stored.origins != disclosure.origins {
            return Err(denied());
        }
        for origin in &disclosure.origins {
            if super::super::immutable_input_origin::is_input_receipt(origin) {
                let SecretOrigin::Entity {
                    entity_type,
                    entity_id,
                    path,
                } = origin
                else {
                    return Err(denied());
                };
                if !disclosure.parents.iter().any(|(receipt, site)| {
                    receipt == entity_id
                        && site.kind.origin_kind(site.purpose) == *entity_type
                        && site.path == *path
                }) {
                    return Err(denied());
                }
            }
        }
    }
    for manifest in &source.contributors {
        manifest.validate()?;
    }
    Ok(())
}
/// Structured slots replace public markers. Original channels are separate typed
/// objects and never replace a sanitized string in the native public result.
fn validate_output_fields(
    raw: &Value,
    fields: &[ArchivedField],
    channels: &[ArchivedField],
    execution: Id,
) -> Result<()> {
    use std::collections::BTreeSet;
    let projections = crate::output_classification::output_channel_projections(raw, execution)?;
    let channel_paths = projections
        .keys()
        .map(|channel| channel.json_path().to_owned())
        .collect::<BTreeSet<_>>();
    let stored_paths = channels
        .iter()
        .map(|field| field.json_path.clone())
        .collect::<BTreeSet<_>>();
    if channels.len() != stored_paths.len() || stored_paths != channel_paths {
        return Err(denied());
    }
    let mut structured = raw.clone();
    for path in &channel_paths {
        if let Some(value) = structured.pointer_mut(path) {
            *value = Value::Null;
        }
    }
    if fields
        .iter()
        .any(|field| channel_paths.contains(&field.json_path))
    {
        return Err(denied());
    }
    validate_field_paths(&structured, fields)
}

fn require_only_channel_markers(raw: &Value, execution: Id) -> Result<()> {
    let projections = crate::output_classification::output_channel_projections(raw, execution)?;
    let mut public = raw.clone();
    for channel in projections.keys() {
        let name = serde_json::to_value(channel)?;
        if let Some(value) = public.get_mut(name.as_str().ok_or_else(denied)?) {
            *value = Value::Null;
        }
    }
    if crate::secret_values::redacted_paths(&public).is_empty() {
        Ok(())
    } else {
        Err(denied())
    }
}

fn validate_field_paths(raw: &Value, fields: &[ArchivedField]) -> Result<()> {
    use std::collections::BTreeSet;
    let actual: BTreeSet<_> = crate::secret_values::redacted_paths(raw)
        .into_iter()
        .collect();
    let expected: BTreeSet<_> = fields.iter().map(|field| field.json_path.clone()).collect();
    if fields.len() != expected.len() || actual != expected {
        return Err(denied());
    }
    Ok(())
}
fn covers(parent: &str, child: &str) -> bool {
    parent.is_empty()
        || parent == child
        || child
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn schema_sources(
    restored: &Value,
    contract: &Option<Value>,
    kind: NativeResultContractKind,
    _execution: Id,
) -> Result<Vec<(String, Vec<SecretOrigin>)>> {
    use crate::secret_values::{SecretSource, SecretValueInput};
    let contract = contract
        .as_ref()
        .map(|value| serde_json::from_value::<crate::value_schema::Contract>(value.clone()))
        .transpose()?;
    let redact_value = |value: Value| -> Result<Vec<SecretValueInput>> {
        match &contract {
            Some(contract) => {
                let compiled =
                    crate::value_schema::CompiledContract::new(contract).map_err(|_| denied())?;
                Ok(
                    crate::secret_values::merge_contract_secret_redactions(value, &[], &compiled)?
                        .1,
                )
            }
            None => Ok(Vec::new()),
        }
    };
    let fields = match kind {
        NativeResultContractKind::Action { format } => {
            let mut fields = match restored.get("data") {
                Some(data) => crate::output_classification::action_data_secret_inputs(
                    data,
                    contract.as_ref(),
                    format,
                )?,
                None => Vec::new(),
            };
            // queue_ack duplicates a field of data, so it must retain the same
            // schema-local source even when native consumers read controls.
            let duplicates = fields
                .iter()
                .filter_map(|field| {
                    if field.json_path == "/data" {
                        Some(("/queue_ack".to_owned(), field.source_ref.clone()))
                    } else {
                        field
                            .json_path
                            .strip_prefix("/data/queue_ack")
                            .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                            .map(|suffix| (format!("/queue_ack{suffix}"), field.source_ref.clone()))
                    }
                })
                .collect::<Vec<_>>();
            for (path, source_ref) in duplicates {
                if let Some(value) = restored.pointer(&path) {
                    fields.push(SecretValueInput {
                        json_path: path,
                        value: value.clone(),
                        source_kind: "provenance".into(),
                        source_ref,
                    });
                }
            }
            fields
        }
        NativeResultContractKind::Workflow => redact_value(restored.clone())?,
    };
    fields
        .into_iter()
        .map(|field| {
            let provenance = if matches!(kind, NativeResultContractKind::Action { .. }) {
                // The canonical action classifier records envelope-qualified
                // local paths, including queue acknowledgement duplicates.
                SecretSource::ParameterSchema {
                    path: field.json_path.clone(),
                }
                .provenance()
            } else {
                match field.source_kind.as_str() {
                    "parameter_schema" => SecretSource::ParameterSchema {
                        path: field.source_ref.ok_or_else(denied)?,
                    }
                    .provenance(),
                    "provenance" => {
                        serde_json::from_str::<crate::secret_provenance::SecretProvenance>(
                            field.source_ref.as_deref().ok_or_else(denied)?,
                        )?
                    }
                    _ => return Err(denied()),
                }
            };
            Ok((field.json_path, provenance.origins))
        })
        .collect()
}
fn selection_path<'a>(task: &str, path: &'a str) -> Option<&'a str> {
    let name = task.replace('~', "~0").replace('/', "~1");
    [
        "/result".to_owned(),
        format!("/task/{name}"),
        format!("/tasks/{name}"),
    ]
    .iter()
    .find_map(|prefix| {
        path.strip_prefix(prefix)
            .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    })
}

fn mapped_source_path(mappings: &[NativeResultPointerMapping], selected: &str) -> Option<String> {
    let mapping = mappings
        .iter()
        .filter(|mapping| covers(&mapping.view, selected))
        .max_by_key(|mapping| mapping.view.len())?;
    Some(if mapping.decoded.is_some() {
        // Decoded JSON still came from the original stdout field.
        mapping.source.clone()
    } else {
        format!(
            "{}{}",
            mapping.source,
            selected.strip_prefix(&mapping.view)?
        )
    })
}

/// Introspection only, derived from the already authenticated projection.
/// Never turn a protected field or a view alias into a public source assertion.
pub(super) fn public_selection_sites(
    source: &ResultViewSource,
    path: &str,
) -> Result<Vec<InputSite>> {
    let selected = selection_path(&source.task_name, path).ok_or_else(denied)?;
    let actual = mapped_source_path(&source.mappings, selected).ok_or_else(denied)?;
    if source.raw.pointer(&actual).is_none()
        || source
            .raw
            .pointer(&actual)
            .is_some_and(|value| !crate::secret_values::redacted_paths(value).is_empty())
        || source
            .fields
            .iter()
            .any(|field| covers(&field.json_path, &actual) || covers(&actual, &field.json_path))
    {
        return Ok(Vec::new());
    }
    Ok(vec![InputSite {
        execution: source.execution,
        kind: super::super::inherited_input::InputEntityKind::ExecutionResult,
        purpose: InputSitePurpose::Value,
        path: actual,
    }])
}

fn available_selection_path(
    task: &str,
    mappings: &[NativeResultPointerMapping],
    unavailable: &BTreeSet<String>,
    path: &str,
) -> Option<String> {
    let selected = selection_path(task, path)?;
    let actual = mapped_source_path(mappings, selected)?;
    (!unavailable
        .iter()
        .any(|field| covers(field, &actual) || covers(&actual, field)))
    .then_some(actual)
}

pub(super) fn context_path(source: &ResultViewSource, path: &str) -> bool {
    available_selection_path(
        &source.task_name,
        &source.mappings,
        &source.unavailable_fields,
        path,
    )
    .is_some()
}

pub(super) fn storage_receipts(source: &ResultViewSource) -> Vec<(Id, InputSite)> {
    let mut parents = source.parents.clone();
    for field in &source.field_disclosures {
        for parent in &field.parents {
            if !parents.contains(parent) {
                parents.push(parent.clone());
            }
        }
    }
    parents
}

pub(super) fn storage_origins(source: &ResultViewSource) -> Vec<SecretOrigin> {
    let mut origins = source.origins.clone();
    for field in &source.field_disclosures {
        for origin in &field.origins {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
    }
    origins
}

pub(super) fn storage_contributors(
    source: &ResultViewSource,
) -> Vec<super::super::accepted_input::AcceptedContributorManifest> {
    let mut contributors = source.contributors.clone();
    for field in &source.field_disclosures {
        for manifest in &field.contributors {
            if !contributors.contains(manifest) {
                contributors.push(manifest.clone());
            }
        }
    }
    contributors
}

pub(super) fn selection_source_path(source: &ResultViewSource, path: &str) -> Result<String> {
    if !context_path(source, path) {
        return Err(denied());
    }
    mapped_source_path(
        &source.mappings,
        selection_path(&source.task_name, path).ok_or_else(denied)?,
    )
    .ok_or_else(denied)
}

pub(super) fn selection_fields(
    source: &ResultViewSource,
    path: &str,
) -> Result<Vec<ArchivedField>> {
    let actual = selection_source_path(source, path)?;
    Ok(source
        .fields
        .iter()
        .filter(|field| covers(&field.json_path, &actual) || covers(&actual, &field.json_path))
        .cloned()
        .collect())
}

pub(super) fn selection_contributors(
    source: &ResultViewSource,
    path: &str,
) -> Result<Vec<super::super::accepted_input::AcceptedContributorManifest>> {
    let actual = selection_source_path(source, path)?;
    let mut contributors = source.contributors.clone();
    for field in source
        .field_disclosures
        .iter()
        .filter(|field| covers(&field.path, &actual) || covers(&actual, &field.path))
    {
        for manifest in &field.contributors {
            if !contributors.contains(manifest) {
                contributors.push(manifest.clone());
            }
        }
    }
    Ok(contributors)
}

/// Actual evaluator-selected source scope. A parent object is a selection of
/// every descendant; withheld markers cannot become arithmetic or string data.
pub(super) async fn selection_evidence(
    conn: &mut PgConnection,
    source: &ResultViewSource,
    path: &str,
    key: &str,
) -> Result<(Vec<SecretOrigin>, Vec<(Id, InputSite)>, ApprovalEffectFence)> {
    if !context_path(source, path) {
        return Err(denied());
    }
    let actual = mapped_source_path(
        &source.mappings,
        selection_path(&source.task_name, path).ok_or_else(denied)?,
    )
    .ok_or_else(denied)?;
    let mut origins = source
        .origins
        .iter()
        .cloned()
        .map(|origin| match origin {
            SecretOrigin::Entity {
                entity_type,
                entity_id,
                path,
            } if entity_type == "execution_result"
                && entity_id == source.execution
                && path.is_empty() =>
            {
                SecretOrigin::Entity {
                    entity_type,
                    entity_id,
                    path: actual.clone(),
                }
            }
            other => other,
        })
        .collect::<Vec<_>>();
    let mut parents = source.parents.clone();
    let mut fence = ApprovalEffectFence::from_input_approval(None)?;
    for field in source
        .field_disclosures
        .iter()
        .filter(|field| covers(&field.path, &actual) || covers(&actual, &field.path))
    {
        if !result_field_available(conn, source.execution, field).await? {
            return Err(denied());
        }
        fence = fence.intersect(&ApprovalEffectFence::from_input_approval(field.deadline)?);
        fence = fence.intersect(&result_parent_fence(conn, &field.parents, key).await?);
        for parent in &field.parents {
            if !parents.contains(parent) {
                parents.push(parent.clone());
            }
        }
        for origin in &field.origins {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
    }
    fence.ensure_fresh_on(conn).await?;
    Ok((origins, parents, fence))
}
pub(super) async fn validate_value(
    conn: &mut PgConnection,
    snapshot: Id,
    source: &ResultViewSource,
    value: &Value,
    key: &str,
) -> Result<()> {
    validate_storage(source)?;
    if load_fields(conn, "native_input_snapshot", snapshot).await? != source.fields {
        return Err(denied());
    }
    if original_value(source, key)? != *value {
        return Err(denied());
    }
    Ok(())
}
pub(super) fn original_value(source: &ResultViewSource, key: &str) -> Result<Value> {
    validate_storage(source)?;
    let raw = restore_available_fields(source, &source.unavailable_fields, key)?;
    let mut check = raw.clone();
    for path in &source.unavailable_fields {
        let value = check.pointer_mut(path).ok_or_else(denied)?;
        if !crate::secret_values::is_redaction_marker(value) {
            return Err(denied());
        }
        *value = Value::Null;
    }
    require_only_channel_markers(&check, source.execution)?;
    let schema = schema_sources(
        &raw,
        &source.contract,
        source.contract_kind,
        source.execution,
    )?;
    if schema.iter().any(|(path, _)| {
        !source
            .fields
            .iter()
            .any(|field| covers(&field.json_path, path))
    }) {
        return Err(denied());
    }
    for field in source
        .fields
        .iter()
        .filter(|field| !source.unavailable_fields.contains(&field.json_path))
    {
        for origin in field.provenance()?.origins {
            if matches!(origin, SecretOrigin::Local { .. })
                && !schema.iter().any(|(path, origins)| {
                    covers(&field.json_path, path) && origins.contains(&origin)
                })
            {
                return Err(denied());
            }
        }
    }
    let (expected, mappings) = project(&raw)?;
    if mappings != source.mappings {
        return Err(denied());
    }
    if let Some(contract) = &source.contract {
        let contract: crate::value_schema::Contract = serde_json::from_value(contract.clone())?;
        crate::value_schema::CompiledContract::new(&contract).map_err(|_| denied())?;
    }
    Ok(expected)
}

fn restore_available_fields(
    source: &ResultViewSource,
    unavailable: &BTreeSet<String>,
    key: &str,
) -> Result<Value> {
    crate::secret_values::restore_secret_values(
        source.raw.clone(),
        &source
            .fields
            .iter()
            .filter(|field| !unavailable.contains(&field.json_path))
            .map(ArchivedField::stored)
            .collect::<Vec<_>>(),
        key,
    )
}
pub(super) async fn require_release(
    conn: &mut PgConnection,
    snapshot: Id,
    source: &ResultViewSource,
) -> Result<()> {
    let matched:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runtime_native_result_view_release WHERE snapshot=$1 AND source_admission=$2 AND source_execution=$3 AND release_transaction=$4)").bind(snapshot).bind(source.admission).bind(source.execution).bind(&source.transaction).fetch_one(conn).await?;
    if !matched {
        return Err(denied());
    }
    Ok(())
}
pub(super) async fn compare_current(
    conn: &mut PgConnection,
    source: &ResultViewSource,
) -> Result<()> {
    use super::super::FindById;
    let original =
        super::super::execution::ExecutionRepository::find_by_id(&mut *conn, source.execution)
            .await?
            .ok_or_else(denied)?;
    let snapshot = original.executable_snapshot.as_ref().ok_or_else(denied)?;
    let kind = if snapshot.executable.workflow_definition.is_some() {
        NativeResultContractKind::Workflow
    } else {
        NativeResultContractKind::Action {
            format: snapshot.executable.action.output_format,
        }
    };
    let row:Option<(Option<Value>,Value)>=sqlx::query_as("SELECT result,jsonb_build_object('updated',updated,'status',status,'workflow_task',workflow_task) FROM execution WHERE id=$1").bind(source.execution).fetch_optional(&mut *conn).await?;
    let (raw, mut version) = row.ok_or_else(denied)?;
    let fields = load_fields(conn, "execution_result", source.execution).await?;
    let channel_fields = load_fields(conn, "execution_output_channel", source.execution).await?;
    version["channel_ciphertext_digest"] = json!(hash(&serde_json::to_value(&channel_fields)?)?);
    version["output_policy"] = serde_json::to_value(source.output_policy)?;
    version["field_disclosures_digest"] = source.version["field_disclosures_digest"].clone();
    version["projection_digest"] = json!(hash(&raw.clone().unwrap_or(Value::Null))?);
    version["ciphertext_digest"] = json!(hash(&serde_json::to_value(&fields)?)?);
    version["contract_digest"] = source.version["contract_digest"].clone();
    version["contract_kind"] = serde_json::to_value(kind)?;
    if raw.unwrap_or(Value::Null) != source.raw
        || version != source.version
        || fields != source.fields
        || channel_fields != source.channel_fields
    {
        return Err(denied());
    }
    let binding = super::super::schema_contract::SchemaContractRepository::find(
        conn,
        super::super::schema_contract::BindingOwner::Execution,
        source.execution,
    )
    .await?
    .ok_or_else(denied)?;
    if binding
        .output
        .as_ref()
        .map(serde_json::to_value)
        .transpose()?
        != source.contract
        || binding.output_policy != source.output_policy
        || hash(&serde_json::to_value(binding)?)? != source.binding_digest
    {
        return Err(denied());
    }
    Ok(())
}

fn project(raw: &Value) -> Result<(Value, Vec<NativeResultPointerMapping>)> {
    project_with_data_aliases(raw, true)
}

fn project_with_data_aliases(
    raw: &Value,
    include_data_aliases: bool,
) -> Result<(Value, Vec<NativeResultPointerMapping>)> {
    bounded(raw)?;
    let mut mappings = vec![NativeResultPointerMapping {
        view: String::new(),
        source: String::new(),
        decoded: None,
    }];
    let Some(object) = raw.as_object() else {
        return Ok((raw.clone(), mappings));
    };
    let mut merged = object.clone();
    for name in object.keys() {
        let path = format!("/{}", name.replace('~', "~0").replace('/', "~1"));
        mappings.push(NativeResultPointerMapping {
            view: path.clone(),
            source: path,
            decoded: None,
        });
    }
    if let Some(Value::Object(data)) = object.get("data").filter(|_| include_data_aliases) {
        for (name, value) in data {
            if !merged.contains_key(name) {
                let path = format!("/{}", name.replace('~', "~0").replace('/', "~1"));
                merged.insert(name.clone(), value.clone());
                mappings.push(NativeResultPointerMapping {
                    view: path.clone(),
                    source: format!("/data{path}"),
                    decoded: None,
                });
            }
        }
    } else if !object.contains_key("data") {
        if let Some(stdout) = object.get("stdout").and_then(Value::as_str) {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(stdout.trim()) {
                for (name, value) in parsed {
                    if !merged.contains_key(&name) {
                        let path = format!("/{}", name.replace('~', "~0").replace('/', "~1"));
                        merged.insert(name, value);
                        mappings.push(NativeResultPointerMapping {
                            view: path.clone(),
                            source: "/stdout".into(),
                            decoded: Some(path),
                        });
                    }
                }
            }
        }
    }
    let value = Value::Object(merged);
    bounded(&value)?;
    if mappings.len() > 256 {
        return Err(denied());
    }
    Ok((value, mappings))
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_action_sources_share_record_and_traversal_limit_fallbacks() {
        use crate::{
            models::OutputFormat,
            output_classification::classify_action_output,
            output_policy::OutputPolicy,
            secret_provenance::SecretProvenance,
            secret_values::is_redaction_marker,
            value_schema::{compile, Limits, RegistryView, SchemaContext, SourceIdentity},
        };
        for format in [OutputFormat::Jsonl, OutputFormat::Json] {
            let limits = if format == OutputFormat::Json {
                Limits {
                    max_value_nodes: 32,
                    ..Limits::default()
                }
            } else {
                Limits::default()
            };
            let contract = compile(
                SourceIdentity::Authoring {
                    component_ref: "fixture.output".into(),
                },
                SchemaContext::FlatDocument,
                &serde_json::json!({"token":{"type":"string","secret":true}}),
                &RegistryView::default(),
                limits,
            )
            .unwrap();
            let data = if format == OutputFormat::Jsonl {
                serde_json::Value::Array(vec![
                    serde_json::json!({"token":"private"});
                    contract.limits.max_literal_checks + 1
                ])
            } else {
                serde_json::json!({"token":"private","public":vec![1;64]})
            };
            let raw = serde_json::json!({"data":data,"succeeded":true});
            let classified = classify_action_output(
                raw.clone(),
                Some(&contract),
                format,
                OutputPolicy::default()
                    .resolve(Some(&contract), format)
                    .unwrap(),
                42,
                &SecretProvenance::default(),
            )
            .unwrap();
            assert!(is_redaction_marker(&classified.public_result["data"]));
            assert_eq!(classified.structured_secrets.len(), 1);
            let expected: SecretProvenance = serde_json::from_str(
                classified.structured_secrets[0]
                    .source_ref
                    .as_deref()
                    .unwrap(),
            )
            .unwrap();
            let sources = super::schema_sources(
                &raw,
                &Some(serde_json::to_value(&contract).unwrap()),
                super::NativeResultContractKind::Action { format },
                42,
            )
            .unwrap();
            assert_eq!(sources, vec![("/data".into(), expected.origins)]);
        }
    }

    #[test]
    fn public_selection_keeps_original_pointer_when_aliases_collide() {
        let (_, mappings) = super::project(&serde_json::json!({
            "collision":"actual", "data":{"collision":"not selected", "nested":{"leaf":1}}
        }))
        .unwrap();
        assert_eq!(
            super::mapped_source_path(&mappings, "/collision"),
            Some("/collision".into())
        );
        assert_eq!(
            super::mapped_source_path(&mappings, "/nested/leaf"),
            Some("/data/nested/leaf".into())
        );
        assert_eq!(
            super::selection_path("source", "/task/source/collision"),
            Some("/collision")
        );
        assert_eq!(
            super::selection_path("source", "/task/source_other/collision"),
            None
        );
    }

    #[test]
    fn decoded_public_selection_refers_to_stdout_not_a_fabricated_raw_field() {
        let (_, mappings) =
            super::project(&serde_json::json!({"stdout":"{\"nested\":{\"leaf\":1}}"})).unwrap();
        assert_eq!(
            super::mapped_source_path(&mappings, "/nested/leaf"),
            Some("/stdout".into())
        );
    }

    #[test]
    fn legacy_publish_gate_matches_the_actual_parser_success_normalization() {
        let raw = serde_json::json!({"name":"source","action":"fixture.leaf","publish":["whole"],"next":[]});
        super::require_legacy_publish_success(&raw, &serde_json::json!({"status":"completed"}))
            .unwrap();
        let mut task: crate::workflow::Task = serde_json::from_value(raw).unwrap();
        task.normalize_transitions();
        assert_eq!(task.next.len(), 1);
        assert_eq!(task.next[0].when.as_deref(), Some("{{ succeeded() }}"));
        assert_eq!(task.next[0].publish.len(), 1);
    }

    #[test]
    fn legacy_publish_denies_noncompleted_or_missing_original_child_versions() {
        let task = serde_json::json!({"publish":["whole"]});
        for status in ["failed", "timeout", "cancelled", "abandoned", "running"] {
            assert!(super::require_legacy_publish_success(
                &task,
                &serde_json::json!({"status":status})
            )
            .is_err());
        }
        assert!(super::require_legacy_publish_success(&task, &serde_json::json!({})).is_err());
    }

    #[test]
    fn explicit_next_cannot_authorize_an_ignored_legacy_publish_directive() {
        let raw = serde_json::json!({"name":"source","action":"fixture.leaf","publish":["ignored"],"next":[{"publish":["explicit"]}]});
        assert!(super::require_legacy_publish_success(
            &raw,
            &serde_json::json!({"status":"completed"})
        )
        .is_err());
        let mut task: crate::workflow::Task = serde_json::from_value(raw).unwrap();
        task.normalize_transitions();
        assert!(task.publish.is_empty());
        assert_eq!(task.next[0].when, None);
        assert_eq!(task.next[0].publish.len(), 1);
    }

    #[test]
    fn other_legacy_successor_and_decision_forms_do_not_gain_an_implicit_gate() {
        for task in [
            serde_json::json!({}),
            serde_json::json!({"publish":{"0":"whole"}}),
            serde_json::json!({"publish":[]}),
        ] {
            assert!(super::require_legacy_publish_success(
                &task,
                &serde_json::json!({"status":"completed"})
            )
            .is_err());
        }
        for field in ["on_success", "on_failure", "on_complete", "on_timeout"] {
            let mut task = serde_json::json!({"publish":["whole"]});
            task[field] = serde_json::json!("other");
            assert!(super::require_legacy_publish_success(
                &task,
                &serde_json::json!({"status":"completed"})
            )
            .is_err());
        }
        assert!(super::require_legacy_publish_success(&serde_json::json!({"publish":["whole"],"decision":[{"when":"{{ true }}","next":"other"}]}),&serde_json::json!({"status":"completed"})).is_err());
    }
    use super::*;
    #[test]
    fn schema_sources_use_the_actual_worker_data_envelope_and_workflow_whole_result() {
        use crate::value_schema::{compile_inline, SchemaContext};
        let contract = Some(
            serde_json::to_value(
                compile_inline(
                    "fixture.result",
                    SchemaContext::FlatDocument,
                    &json!({"token":{"type":"string","secret":true,"required":true}}),
                )
                .unwrap(),
            )
            .unwrap(),
        );
        let action =
            json!({"data":{"token":"{{ opaque data }}"},"stdout":"diagnostic","succeeded":true});
        let expected = schema_sources(
            &action,
            &contract,
            NativeResultContractKind::Action {
                format: crate::models::OutputFormat::Json,
            },
            1,
        )
        .unwrap();
        let (_, origins) = expected
            .iter()
            .find(|(path, _)| path == "/data/token")
            .unwrap();
        assert!(origins.contains(&SecretOrigin::Local {
            source_kind: "parameter_schema".into(),
            source_ref: Some("/data/token".into())
        }));
        assert!(!expected.iter().any(|(path, _)| path == "/stdout"));
        assert!(!expected.iter().any(|(path, _)| path == "/token"));
        let mut invalid = action.clone();
        invalid["data"]["token"] = json!(42);
        assert!(schema_sources(
            &invalid,
            &contract,
            NativeResultContractKind::Action {
                format: crate::models::OutputFormat::Json
            },
            1
        )
        .unwrap()
        .iter()
        .any(|(path, _)| path == "/data/token"));
        let workflow = json!({"token":"{{ opaque workflow }}"});
        assert!(
            schema_sources(&workflow, &contract, NativeResultContractKind::Workflow, 1)
                .unwrap()
                .iter()
                .any(|(path, _)| path == "/token")
        );
        let invalid = json!({"token":42});
        assert!(
            schema_sources(&invalid, &contract, NativeResultContractKind::Workflow, 1)
                .unwrap()
                .iter()
                .any(|(path, _)| path == "/token")
        );
    }
    #[test]
    fn stdout_is_decoded_once_as_data_and_aliases_keep_real_source_pointers() {
        let (view, mapping) = project(
            &json!({"stdout":"{\"token\":\"{{ keystore['never'] }}\",\"same\":2}","same":1}),
        )
        .unwrap();
        assert_eq!(view["token"], json!("{{ keystore['never'] }}"));
        assert_eq!(view["same"], json!(1));
        let token = mapping
            .iter()
            .find(|mapping| mapping.view == "/token")
            .unwrap();
        assert_eq!(token.source_path(), "/stdout");
        assert_eq!(token.decoded_path(), Some("/token"));
        let (view, mapping) =
            project(&json!({"data":{"a/b":3},"stdout":"{\"ignored\":true}"})).unwrap();
        assert_eq!(view["a/b"], json!(3));
        assert!(view.get("ignored").is_none());
        assert_eq!(
            mapping
                .iter()
                .find(|mapping| mapping.view == "/a~1b")
                .unwrap()
                .source_path(),
            "/data/a~1b"
        );
    }

    #[test]
    fn ciphertext_must_replace_the_actual_original_marker_not_an_alias_pointer() {
        let raw = json!({"data":crate::secret_values::redaction_marker()});
        let mut field = ArchivedField {
            json_path: "/data".into(),
            encrypted_value: Value::Null,
            encryption_key_hash: None,
            source_kind: "parameter_schema".into(),
            source_ref: Some("/data".into()),
        };
        validate_field_paths(&raw, &[field.clone()]).unwrap();
        field.json_path = "/token".into();
        assert!(validate_field_paths(&raw, &[field]).is_err());
        assert!(validate_field_paths(&raw, &[]).is_err());
    }

    #[test]
    fn unavailable_secret_paths_deny_aliases_containers_and_marker_properties_only() {
        let raw = json!({"data":{"public":"ok","private":crate::secret_values::redaction_marker(),"a/b":crate::secret_values::redaction_marker()}});
        let (_, mappings) = project(&raw).unwrap();
        let unavailable = ["/data/private".to_owned(), "/data/a~1b".to_owned()]
            .into_iter()
            .collect();
        for path in [
            "/result/public",
            "/result/data/public",
            "/task/source/public",
            "/tasks/source/data/public",
        ] {
            assert_eq!(
                available_selection_path("source", &mappings, &unavailable, path),
                Some("/data/public".into())
            );
        }
        for path in [
            "/result",
            "/result/data",
            "/result/private",
            "/result/private/redacted",
            "/task/source/private",
            "/tasks/source/data/private",
            "/result/a~1b",
        ] {
            assert!(
                available_selection_path("source", &mappings, &unavailable, path).is_none(),
                "{path} must not cross an unavailable protected subtree"
            );
        }
    }

    #[test]
    fn sanitized_channel_original_is_not_a_structured_marker_replacement() {
        let raw = json!({"data":{"status":"ok"},"stdout":"{\"status\":\"ok\"}","output_channels":{"stdout":{"policy":"sanitized","original":{"execution_id":42,"channel":"stdout"}}}});
        let original = ArchivedField {
            json_path: "/stdout".into(),
            encrypted_value: Value::Null,
            encryption_key_hash: None,
            source_kind: "provenance".into(),
            source_ref: None,
        };
        validate_output_fields(&raw, &[], std::slice::from_ref(&original), 42).unwrap();
        require_only_channel_markers(&raw, 42).unwrap();
        assert!(validate_output_fields(&raw, std::slice::from_ref(&original), &[], 42).is_err());
        assert!(validate_output_fields(&raw, &[], &[original], 43).is_err());
    }

    #[test]
    fn protected_channel_marker_does_not_require_a_structured_slot() {
        let raw = json!({"data":{"status":"ok"},"stdout":crate::secret_values::redaction_marker(),"output_channels":{"stdout":{"policy":"secret","original":{"execution_id":42,"channel":"stdout"}}}});
        let original = ArchivedField {
            json_path: "/stdout".into(),
            encrypted_value: Value::Null,
            encryption_key_hash: None,
            source_kind: "provenance".into(),
            source_ref: None,
        };
        validate_output_fields(&raw, &[], &[original], 42).unwrap();
        require_only_channel_markers(&raw, 42).unwrap();
        let mut missing = raw.clone();
        missing.as_object_mut().unwrap().remove("output_channels");
        assert!(require_only_channel_markers(&missing, 42).is_err());
    }

    #[test]
    fn whole_result_and_data_aliases_preserve_envelope_and_literal_values() {
        let raw = json!({"token":"envelope","data":{"token":"hidden collision","nested":{"literal":"{{ result().never }}"}}});
        let (view, mappings) = project(&raw).unwrap();
        assert_eq!(view["token"], raw["token"]);
        assert_eq!(view["data"], raw["data"]);
        assert_eq!(view["nested"]["literal"], raw["data"]["nested"]["literal"]);
        assert_eq!(
            mappings
                .iter()
                .find(|mapping| mapping.view == "/nested")
                .unwrap()
                .source,
            "/data/nested"
        );
        assert!(!mappings
            .iter()
            .any(|mapping| mapping.source == "/data/token"));
        assert_eq!(project(&json!(42)).unwrap().0, json!(42));
    }
}
