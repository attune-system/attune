//! First typed receipts for accepted contributor material. Acceptance is sealed
//! once, in the admission transaction. Inheritance reads ciphertext and frozen
//! contributor evidence, never a current Key or a human's IAM assignments.
use super::{
    accepted_batch_dependency::{
        batch_proof_budget, bounded_queue_origins, ACCEPTED_BATCH_PROBE_LIMIT,
        MAX_ACCEPTED_BATCH_ITEMS,
    },
    execution_secret_value::ExecutionSecretValueRepository,
    inherited_input::{
        InheritedInputRepository, InputEntityKind, InputSite, InputSitePurpose,
        PreparedInputSource, ReceiptContext,
    },
    runtime_authority::{ApprovalEffectFence, RuntimeAdmissionRecord, RuntimeAuthorityRepository},
    schema_contract::{BindingOwner, SchemaContractRepository},
};
use crate::{
    models::Id,
    secret_provenance::{SecretOrigin, SecretProvenance},
    secret_values::{PreparedSecretValue, StoredSecretValue},
    value_schema::digest,
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;

mod controls;
use controls::AcceptedControl;

pub const ENTITY_ACCEPTED_INPUT: &str = "accepted_input";
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Field {
    json_path: String,
    encrypted_value: Value,
    encryption_key_hash: Option<String>,
    source_kind: String,
    source_ref: Option<String>,
}
impl From<StoredSecretValue> for Field {
    fn from(field: StoredSecretValue) -> Self {
        Self {
            json_path: field.json_path,
            encrypted_value: field.encrypted_value,
            encryption_key_hash: field.encryption_key_hash,
            source_kind: field.source_kind,
            source_ref: field.source_ref,
        }
    }
}
impl Field {
    fn stored(&self) -> StoredSecretValue {
        StoredSecretValue {
            json_path: self.json_path.clone(),
            encrypted_value: self.encrypted_value.clone(),
            encryption_key_hash: self.encryption_key_hash.clone(),
            source_kind: self.source_kind.clone(),
            source_ref: self.source_ref.clone(),
        }
    }
    fn provenance(&self) -> Result<SecretProvenance> {
        if self.source_kind == "provenance" {
            return serde_json::from_str(self.source_ref.as_deref().ok_or_else(denied)?)
                .map_err(|_| denied());
        }
        if self.source_kind == "parameter_schema"
            && self.source_ref.as_deref() == Some(self.json_path.as_str())
        {
            return Ok(crate::secret_values::SecretSource::ParameterSchema {
                path: self.json_path.clone(),
            }
            .provenance());
        }
        Err(denied())
    }
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AcceptedContributorManifest {
    kind: String,
    item: Id,
    name: String,
    expected: Id,
    body: Value,
    digest: String,
}
impl AcceptedContributorManifest {
    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn item(&self) -> Id {
        self.item
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn expected(&self) -> Id {
        self.expected
    }
    pub fn body(&self) -> &Value {
        &self.body
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.body.is_null() || hash(&self.body)? != self.digest {
            return Err(denied());
        }
        Ok(())
    }
}
type Contributor = AcceptedContributorManifest;

/// Only the typed ciphertext fields change. Config/schema/contributor payloads
/// are deliberately opaque, even if user JSON resembles encryption metadata.
pub(in crate::repositories) fn convert_encryption_metadata(
    value: &Value,
    conversion: &super::encryption_conversion::VerifierConversion<'_>,
) -> Result<Value> {
    let mut body: Body = serde_json::from_value(value.clone())?;
    if serde_json::to_value(&body)? != *value {
        return Err(denied());
    }
    controls::validate(&body)?;
    for contributor in &body.contributors {
        contributor.validate()?;
    }
    for field in &mut body.fields {
        field.provenance()?;
        conversion.field(&field.encrypted_value, &mut field.encryption_key_hash)?;
    }
    let converted = serde_json::to_value(body)?;
    bounded_body(&converted)?;
    Ok(converted)
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Body {
    execution: Id,
    admission: Id,
    config: Value,
    fields: Vec<Field>,
    contributors: Vec<Contributor>,
    schema: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    controls: Vec<AcceptedControl>,
}

pub(crate) struct AcceptedFieldEvidence {
    pub(crate) accepted: Id,
    pub(crate) admission: RuntimeAdmissionRecord,
    pub(crate) value: Value,
    pub(crate) provenance: SecretProvenance,
    pub(crate) fence: ApprovalEffectFence,
    pub(crate) parents: Vec<(Id, InputSite)>,
}
pub(super) struct AcceptedInputRetentionEvidence {
    pub admission: Id,
    pub origins: Vec<SecretOrigin>,
    pub bytes: usize,
    pub queue_bytes: usize,
    pub parents: Vec<Id>,
}

pub struct AcceptedInputRepository;
impl AcceptedInputRepository {
    /// Revalidate a completed original acceptance without creating, repairing or
    /// resealing it. Public empty input still requires its genuine contributors.
    pub async fn revalidate_execution(
        conn: &mut PgConnection,
        execution: Id,
        key: &str,
    ) -> Result<ApprovalEffectFence> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        let (id, body, expected, key_hash) = saved(conn, record.id).await?.ok_or_else(denied)?;
        validate_saved(&body, &expected, &key_hash, key)?;
        let original: Body = serde_json::from_value(body)?;
        let current = load_body(conn, execution, record.id)
            .await?
            .ok_or_else(denied)?;
        if original != current || fields(conn, ENTITY_ACCEPTED_INPUT, id).await? != original.fields
        {
            return Err(denied());
        }
        Self::source_contributors(conn, execution).await?;
        let mut fence =
            RuntimeAuthorityRepository::retained_admission_fence(conn, record.id).await?;
        for control in controls::reopen(conn, &original, key).await? {
            fence = fence.intersect(control.accepted_fence());
            control.ensure_fresh_on(conn).await?;
        }
        fence.ensure_fresh_on(conn).await?;
        Ok(fence)
    }
    /// Observe complete independent original ceilings, never current human IAM.
    /// This is not input DELIVERY to the source: terminal execution observations
    /// retain their source admission and original consents without a live API
    /// token or permission to deliver new parameters to the completed producer.
    /// The native observer archives these manifests in its authenticated body.
    pub(crate) async fn source_contributors(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<(
        Vec<crate::delegation::DelegationAuthority>,
        Vec<AcceptedContributorManifest>,
    )> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        let manifests = contributors(conn, execution, record.id).await?;
        for manifest in &manifests {
            manifest.validate()?;
        }
        let source_fence =
            RuntimeAuthorityRepository::retained_admission_fence(conn, record.id).await?;
        let mut authorities = Vec::new();
        let queue = manifests.iter().any(|manifest| manifest.kind == "queue");
        let human = manifests
            .iter()
            .any(|manifest| manifest.kind == "execution");
        if queue {
            let retained=super::recorded_input_authority::RecordedInputAuthorityRepository::queue_authorities(conn,execution).await?.ok_or_else(denied)?;
            if retained.is_empty() {
                return Err(denied());
            }
            authorities.extend(retained);
        }
        if human {
            authorities.push(
                super::recorded_input_authority::RecordedInputAuthorityRepository::load(
                    conn,
                    "execution",
                    execution,
                )
                .await?
                .ok_or_else(denied)?,
            );
        }
        if manifests.iter().any(|manifest| manifest.kind == "rule") {
            authorities.push(
                super::rule_authority::RuleAuthorityRepository::runtime(
                    conn,
                    "execution",
                    execution,
                )
                .await?
                .ok_or_else(denied)?
                .input_authority(conn)
                .await?,
            );
        }
        if authorities.is_empty()
            || authorities.len() > MAX_ACCEPTED_BATCH_ITEMS + 2
            || authorities.len() != manifests.len()
        {
            return Err(denied());
        }
        source_fence.ensure_fresh_on(conn).await?;
        Ok((authorities, manifests))
    }
    pub(super) async fn retention_evidence(
        conn: &mut PgConnection,
        id: Id,
        site: &InputSite,
    ) -> Result<AcceptedInputRetentionEvidence> {
        let row: Option<(Id, Value, String)> = sqlx::query_as(
            "SELECT admission,body,body_digest FROM runtime_accepted_input WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let (admission, body, expected) = row.ok_or_else(denied)?;
        bounded_body(&body)?;
        if hash(&body)? != expected {
            return Err(denied());
        }
        let body_bytes = serde_json::to_vec(&body)?.len();
        let queue_bytes = if queue_contributor_count(&body) > 256 {
            body_bytes
        } else {
            0
        };
        let body: Body = serde_json::from_value(body)?;
        if body.admission != admission
            || body.execution != site.execution
            || site.kind != InputEntityKind::ExecutionConfig
            || site.purpose != InputSitePurpose::Value
            || fields(conn, ENTITY_ACCEPTED_INPUT, id).await? != body.fields
        {
            return Err(denied());
        }
        let bytes = body_bytes - queue_bytes + serde_json::to_vec(&body.fields)?.len();
        let mut origins = Vec::new();
        let mut parents = Vec::new();
        controls::validate(&body)?;
        controls::require_current(conn, &body).await?;
        for control in &body.controls {
            origins.push(control.origin());
            parents.push(control.receipt);
        }
        for field in body.fields {
            for origin in field.provenance()?.origins {
                if overlaps(&field.json_path, &site.path) && typed_receipt(&origin) {
                    let (parent, _) =
                        InheritedInputRepository::receipt_source_site(conn, &origin).await?;
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                if !origins.contains(&origin) {
                    origins.push(origin);
                }
            }
        }
        if !bounded_queue_origins(&origins) || parents.len() > 256 {
            return Err(denied());
        }
        Ok(AcceptedInputRetentionEvidence {
            admission,
            origins,
            bytes,
            queue_bytes,
            parents,
        })
    }
    /// After ALL contributors/schema/config/encrypted fields and the batch
    /// manifest are committed to this transaction, before consuming authority.
    pub async fn seal_execution(
        conn: &mut PgConnection,
        execution: Id,
        encryption_key: &str,
    ) -> Result<()> {
        Self::seal_execution_with_controls(conn, execution, encryption_key, &[]).await
    }

    /// Root controls must have been prepared before destination locks, in this
    /// physical transaction. An omitted root fails even on an existing seal.
    pub async fn seal_execution_with_controls(
        conn: &mut PgConnection,
        execution: Id,
        encryption_key: &str,
        controls: &[ReceiptContext],
    ) -> Result<()> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        let mut fence =
            RuntimeAuthorityRepository::retained_admission_fence(conn, record.id).await?;
        let body = load_body(conn, execution, record.id)
            .await?
            .ok_or_else(denied)?;
        bounded_body(&serde_json::to_value(&body)?)?;
        controls::require_held(conn, &body, encryption_key, controls).await?;
        for control in controls {
            fence = fence.intersect(control.accepted_fence());
        }
        if let Some((id, saved, expected, key_hash)) = saved(conn, record.id).await? {
            validate_saved(&saved, &expected, &key_hash, encryption_key)?;
            if serde_json::to_value(&body)? != saved {
                return Err(denied());
            }
            Self::publish_first_receipts(conn, id, execution, &body.fields, encryption_key).await?;
            for control in controls {
                control.ensure_fresh_on(conn).await?;
            }
            return fence.ensure_fresh_on(conn).await;
        }
        let original:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runtime_accepted_input_epoch WHERE admission = $1 AND transaction_id = pg_current_xact_id()::TEXT)")
            .bind(record.id).fetch_one(&mut *conn).await?;
        if !original {
            return Err(denied());
        }
        validate_inherited_queue_contributors(conn, &record, &body, encryption_key).await?;
        let mut authorities =
            super::execution_runtime_admission::ExecutionAdmissionRepository::input_authorities(
                conn, execution, None,
            )
            .await?;
        // Canonical loading chooses the dispatch frontier. Preserve any other
        // accepted root snapshots as independent ceilings too, never a union.
        let queue_frontier = body
            .contributors
            .iter()
            .any(|contributor| contributor.kind == "queue" && !contributor.body.is_null());
        let human_frontier = body
            .contributors
            .iter()
            .any(|contributor| contributor.kind == "execution");
        if queue_frontier && human_frontier {
            if let Some(authority) =
                super::recorded_input_authority::RecordedInputAuthorityRepository::load(
                    conn,
                    "execution",
                    execution,
                )
                .await?
            {
                authorities.push(authority);
            }
        }
        if (queue_frontier || human_frontier)
            && body
                .contributors
                .iter()
                .any(|contributor| contributor.kind == "rule")
        {
            let snapshot = super::rule_authority::RuleAuthorityRepository::runtime(
                conn,
                "execution",
                execution,
            )
            .await?
            .ok_or_else(denied)?;
            authorities.push(snapshot.input_authority(conn).await?);
        }
        if authorities.len() > MAX_ACCEPTED_BATCH_ITEMS + 2 || body.contributors.is_empty() {
            return Err(denied());
        }
        let schema = SchemaContractRepository::find(conn, BindingOwner::Execution, execution)
            .await?
            .ok_or_else(denied)?;
        schema.validate()?;
        let compiled =
            crate::value_schema::CompiledContract::new(&schema.input).map_err(|_| denied())?;
        let restored = restore(&body, encryption_key)?;
        compiled.validate(&restored).map_err(|_| denied())?;
        let local_paths = compiled.secret_paths(&restored).map_err(|_| denied())?;
        let mut required = Vec::new();
        for field in &body.fields {
            let provenance = field.provenance()?;
            let declared_origins = provenance.origins.clone();
            if provenance.origins.is_empty() {
                return Err(denied());
            }
            let mut authored = Vec::new();
            let mut value_source = false;
            for origin in &provenance.origins {
                if typed_receipt(origin) {
                    let (_, site) =
                        InheritedInputRepository::receipt_source_site(conn, origin).await?;
                    let context = InheritedInputRepository::receipt_context(
                        conn,
                        &site,
                        origin,
                        encryption_key,
                    )
                    .await?;
                    context.require_published(conn).await?;
                    if site.purpose == InputSitePurpose::Value {
                        value_source = true;
                        if Some(context.accepted_value()) != restored.pointer(&field.json_path) {
                            return Err(denied());
                        }
                        if site.execution != execution
                            || site.kind != InputEntityKind::ExecutionConfig
                            || site.path != field.json_path
                        {
                            let source = InheritedInputRepository::prepare_source(
                                conn,
                                execution,
                                &site,
                                origin,
                                encryption_key,
                            )
                            .await?;
                            if Some(source.value()) != restored.pointer(&field.json_path) {
                                return Err(denied());
                            }
                        }
                        authored.extend(context.source_origins().iter().cloned());
                    }
                    fence = fence.intersect(context.accepted_fence());
                }
            }
            for origin in provenance.origins {
                if typed_receipt(&origin) || authored.contains(&origin) {
                    continue;
                }
                match &origin {
                    SecretOrigin::Local {
                        source_kind,
                        source_ref,
                    } if source_kind == "parameter_schema"
                        && source_ref.as_deref() == Some(field.json_path.as_str())
                        && local_paths
                            .iter()
                            .any(|path| contains(path, &field.json_path)) =>
                    {
                        value_source = true;
                    }
                    SecretOrigin::QueueItem {
                        queue_id,
                        queue_ref,
                        pack_ref,
                        item_id,
                        path,
                    } if body.contributors.iter().any(|contributor| {
                        contributor.kind == "queue" && contributor.item == *item_id
                    }) =>
                    {
                        // Caller-supplied queue payload needs no invented Read
                        // grant on another contributor's data. It must be this
                        // accepted batch's exact original item and field.
                        validate_local_queue_source(
                            conn,
                            *queue_id,
                            queue_ref,
                            pack_ref.as_deref(),
                            *item_id,
                            path,
                            encryption_key,
                            &declared_origins,
                        )
                        .await?;
                        value_source = true;
                    }
                    SecretOrigin::Local { .. } => return Err(denied()),
                    _ => {
                        value_source = true;
                        if !required.contains(&origin) {
                            required.push(origin);
                        }
                    }
                }
            }
            if !value_source {
                return Err(denied());
            }
        }
        // Includes Keys, config and generic frozen read origins, EACH original
        // contributor independently. No API-ref or current-IAM fallback.
        if !required.is_empty()
            && body
                .contributors
                .iter()
                .any(|contributor| contributor.kind == "queue" && contributor.body.is_null())
        {
            return Err(denied());
        }
        super::immutable_input_origin::ImmutableInputOriginRepository::require(
            conn,
            &authorities,
            &required,
        )
        .await?;
        let value = serde_json::to_value(&body)?;
        bounded_body(&value)?;
        let id:Id=sqlx::query_scalar("INSERT INTO runtime_accepted_input(execution,admission,body,body_digest,encryption_key_hash) VALUES ($1,$2,$3,$4,$5) RETURNING id")
            .bind(execution).bind(record.id).bind(&value).bind(hash(&value)?).bind(crate::crypto::hash_encryption_key(encryption_key)).fetch_one(&mut *conn).await?;
        let archived = body
            .fields
            .iter()
            .map(|field| {
                Ok(PreparedSecretValue {
                    json_path: field.json_path.clone(),
                    encrypted_value: field.encrypted_value.clone(),
                    encryption_key_hash: field.encryption_key_hash.clone().ok_or_else(denied)?,
                    source_kind: field.source_kind.clone(),
                    source_ref: field.source_ref.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        ExecutionSecretValueRepository::upsert_many_with_conn(
            conn,
            ENTITY_ACCEPTED_INPUT,
            id,
            &archived,
        )
        .await?;
        Self::publish_first_receipts(conn, id, execution, &body.fields, encryption_key).await?;
        for control in controls {
            control.ensure_fresh_on(conn).await?;
        }
        fence.ensure_fresh_on(conn).await
    }

    async fn publish_first_receipts(
        conn: &mut PgConnection,
        accepted: Id,
        execution: Id,
        fields: &[Field],
        key: &str,
    ) -> Result<()> {
        for field in fields {
            let site = InputSite {
                execution,
                kind: InputEntityKind::ExecutionConfig,
                purpose: InputSitePurpose::Value,
                path: field.json_path.clone(),
            };
            let evidence = Self::field(conn, &site, key).await?;
            let context =
                InheritedInputRepository::record_accepted(conn, &site, evidence, key).await?;
            let SecretOrigin::Entity { entity_id, .. } = context.origin() else {
                return Err(denied());
            };
            sqlx::query("INSERT INTO runtime_accepted_input_delivery(accepted,json_path,receipt) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING").bind(accepted).bind(&field.json_path).bind(entity_id).execute(&mut *conn).await?;
            let receipt:Id=sqlx::query_scalar("SELECT receipt FROM runtime_accepted_input_delivery WHERE accepted = $1 AND json_path = $2").bind(accepted).bind(&field.json_path).fetch_one(&mut *conn).await?;
            let provenance = delivery_provenance(receipt, &field.json_path);
            let delivered = PreparedSecretValue {
                json_path: field.json_path.clone(),
                encrypted_value: field.encrypted_value.clone(),
                encryption_key_hash: field.encryption_key_hash.clone().ok_or_else(denied)?,
                source_kind: "provenance".into(),
                source_ref: Some(serde_json::to_string(&provenance)?),
            };
            ExecutionSecretValueRepository::upsert_many_with_conn(
                conn,
                InputEntityKind::ExecutionConfig.as_str(),
                execution,
                &[delivered],
            )
            .await?;
        }
        Ok(())
    }

    /// The complete original accepted CONFIG, before any child defaults are
    /// applied. Public roots need no invented secret origin or live-row pin.
    pub(crate) async fn prepare_config_root(
        conn: &mut PgConnection,
        renderer: Id,
        execution: Id,
        key: &str,
    ) -> Result<PreparedInputSource> {
        Self::prepare_config_source(conn, renderer, execution, "", key).await
    }

    /// One actual supplied top-level parameter, not the final defaulted child
    /// object. Prepare these from the original root's keys before child defaults.
    pub(crate) async fn prepare_config_path(
        conn: &mut PgConnection,
        renderer: Id,
        execution: Id,
        path: &str,
        key: &str,
    ) -> Result<PreparedInputSource> {
        config_key(path).ok_or_else(denied)?;
        Self::prepare_config_source(conn, renderer, execution, path, key).await
    }

    async fn prepare_config_source(
        conn: &mut PgConnection,
        renderer: Id,
        execution: Id,
        path: &str,
        key: &str,
    ) -> Result<PreparedInputSource> {
        let site = InputSite {
            execution,
            kind: InputEntityKind::ExecutionConfig,
            purpose: InputSitePurpose::Value,
            path: path.into(),
        };
        let evidence = Self::field(conn, &site, key).await?;
        let receipt = InheritedInputRepository::record_accepted(conn, &site, evidence, key).await?;
        InheritedInputRepository::prepare_source(conn, renderer, &site, &receipt.origin(), key)
            .await
    }

    /// The source is always the original accepted CONFIG field. A result or
    /// variables pointer cannot borrow its receipt, even at the same path.
    pub async fn prepare_source(
        conn: &mut PgConnection,
        renderer: Id,
        site: &InputSite,
        original: &SecretProvenance,
        encryption_key: &str,
    ) -> Result<PreparedInputSource> {
        let evidence = Self::field(conn, site, encryption_key).await?;
        let mut expected = original.clone();
        // Root controls are authenticated acceptance dependencies, not supplied
        // field provenance and never a claim about the field's value.
        for (receipt, parent) in &evidence.parents {
            if parent.execution == site.execution
                && parent.kind == InputEntityKind::ExecutionConfig
                && parent.purpose == InputSitePurpose::Control
                && parent.path.is_empty()
            {
                expected.merge(SecretProvenance {
                    origins: vec![SecretOrigin::Entity {
                        entity_type: parent.kind.origin_kind(parent.purpose),
                        entity_id: *receipt,
                        path: parent.path.clone(),
                    }],
                    templates: vec![],
                });
            }
        }
        if evidence.provenance != expected {
            return Err(denied());
        }
        let receipt =
            InheritedInputRepository::record_accepted(conn, site, evidence, encryption_key).await?;
        InheritedInputRepository::prepare_source(
            conn,
            renderer,
            site,
            &receipt.origin(),
            encryption_key,
        )
        .await
    }

    pub(crate) async fn field(
        conn: &mut PgConnection,
        site: &InputSite,
        encryption_key: &str,
    ) -> Result<AcceptedFieldEvidence> {
        if site.kind != InputEntityKind::ExecutionConfig
            || site.purpose != InputSitePurpose::Value
            || site.execution <= 0
        {
            return Err(denied());
        }
        let row:Option<(Id,Id,Value,String,String)>=sqlx::query_as("SELECT id,admission,body,body_digest,encryption_key_hash FROM runtime_accepted_input WHERE execution = $1")
            .bind(site.execution).fetch_optional(&mut *conn).await?;
        let (id, admission, body, expected, key_hash) = row.ok_or_else(denied)?;
        validate_saved(&body, &expected, &key_hash, encryption_key)?;
        let body: Body = serde_json::from_value(body)?;
        if body.execution != site.execution || body.admission != admission {
            return Err(denied());
        }
        let record =
            RuntimeAuthorityRepository::require_retained_admission(conn, admission).await?;
        if record.owner_kind != "execution" || record.owner_id != site.execution {
            return Err(denied());
        }
        let mut fence =
            RuntimeAuthorityRepository::retained_admission_fence(conn, admission).await?;
        let controls = controls::reopen(conn, &body, encryption_key).await?;
        for control in &controls {
            fence = fence.intersect(control.accepted_fence());
        }
        if let Some(current) = load_body(conn, site.execution, admission).await? {
            if current != body {
                return Err(denied());
            }
        }
        let archived = fields(conn, ENTITY_ACCEPTED_INPUT, id).await?;
        if archived != body.fields {
            return Err(denied());
        }
        let selected = body
            .fields
            .iter()
            .filter(|field| overlaps(&field.json_path, &site.path))
            .collect::<Vec<_>>();
        let has_selected_fields = !selected.is_empty();
        let mut provenance = SecretProvenance::default();
        for field in selected {
            provenance.merge(field.provenance()?);
        }
        if !bounded_queue_origins(&provenance.origins) {
            return Err(denied());
        }
        let restored = restore(&body, encryption_key)?;
        require_field_selection(&site.path, has_selected_fields, &restored)?;
        if site.path.is_empty() || !has_selected_fields {
            if !restored.is_object() {
                return Err(denied());
            }
            let schema: super::schema_contract::ActionSchemaBinding =
                serde_json::from_value(body.schema.clone())?;
            schema.validate()?;
            crate::value_schema::CompiledContract::new(&schema.input)
                .map_err(|_| denied())?
                .validate(&restored)
                .map_err(|_| denied())?;
        }
        let value = restored.pointer(&site.path).cloned().ok_or_else(denied)?;
        let mut parents = Vec::new();
        for control in &body.controls {
            provenance.merge(SecretProvenance {
                origins: vec![control.origin()],
                templates: vec![],
            });
        }
        if !bounded_queue_origins(&provenance.origins) {
            return Err(denied());
        }
        for origin in &provenance.origins {
            if typed_receipt(origin) {
                let parent = InheritedInputRepository::receipt_source_site(conn, origin).await?;
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
        }
        fence.ensure_fresh_on(conn).await?;
        for control in &controls {
            control.ensure_fresh_on(conn).await?;
        }
        Ok(AcceptedFieldEvidence {
            accepted: id,
            admission: record,
            value,
            provenance,
            fence,
            parents,
        })
    }

    /// An aggregate receipt need not appear on each original config field.
    /// Authenticate the exact buffers being restored against their individual
    /// accepted fields, including the canonical first-delivery substitutions.
    pub(crate) async fn matches_receipt_buffers(
        conn: &mut PgConnection,
        receipt: Id,
        site: &InputSite,
        raw: &Value,
        secrets: &[StoredSecretValue],
        key: &str,
    ) -> Result<bool> {
        if site.kind != InputEntityKind::ExecutionConfig || site.purpose != InputSitePurpose::Value
        {
            return Ok(false);
        }
        let row: Option<(Id, Value, String, String)> = sqlx::query_as(
            "SELECT a.id,a.body,a.body_digest,a.encryption_key_hash \
             FROM runtime_input_receipt_accepted r JOIN runtime_accepted_input a ON a.id=r.accepted \
             WHERE r.receipt=$1 AND a.execution=$2",
        )
        .bind(receipt)
        .bind(site.execution)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((id, body, expected, key_hash)) = row else {
            return Ok(false);
        };
        validate_saved(&body, &expected, &key_hash, key)?;
        let body: Body = serde_json::from_value(body)?;
        if body.execution != site.execution || &body.config != raw {
            return Err(denied());
        }
        let mut live = secrets.iter().cloned().map(Field::from).collect::<Vec<_>>();
        normalize_delivered(conn, site.execution, body.admission, &mut live).await?;
        if fields(conn, ENTITY_ACCEPTED_INPUT, id).await? != body.fields
            || !live.iter().eq(body
                .fields
                .iter()
                .filter(|field| overlaps(&field.json_path, &site.path)))
        {
            return Err(denied());
        }
        Ok(true)
    }

    /// Keyless public reads may prove only that the source has no controls.
    pub(crate) async fn require_no_input_controls(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<()> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        if let Some((_, body, expected, _)) = saved(conn, record.id).await? {
            require_uncontrolled_body(&body, &expected, execution, record.id)?;
        }
        if !controls::load(conn, execution, record.id).await?.is_empty() {
            return Err(denied());
        }
        Ok(())
    }

    /// A public source may precede acceptance only when no controls exist.
    pub(crate) async fn prepare_public_source_controls(
        conn: &mut PgConnection,
        execution: Id,
        key: &str,
    ) -> Result<Vec<ReceiptContext>> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        if saved(conn, record.id).await?.is_some() {
            return Self::prepare_input_controls(conn, execution, key).await;
        }
        if !controls::load(conn, execution, record.id).await?.is_empty() {
            return Err(denied());
        }
        Ok(vec![])
    }

    /// Reopen the authenticated original root manifest, never synthesize a seal.
    /// Keep the returned contexts through the effect and check them on its transaction.
    pub async fn prepare_input_controls(
        conn: &mut PgConnection,
        execution: Id,
        key: &str,
    ) -> Result<Vec<ReceiptContext>> {
        let record = RuntimeAuthorityRepository::execution_admission(conn, execution)
            .await?
            .ok_or_else(denied)?;
        let (id, body, expected, key_hash) = saved(conn, record.id).await?.ok_or_else(denied)?;
        validate_saved(&body, &expected, &key_hash, key)?;
        let body: Body = serde_json::from_value(body)?;
        if body.execution != execution
            || body.admission != record.id
            || fields(conn, ENTITY_ACCEPTED_INPUT, id).await? != body.fields
        {
            return Err(denied());
        }
        if let Some(current) = load_body(conn, execution, record.id).await? {
            if current != body {
                return Err(denied());
            }
        }
        let controls = controls::reopen(conn, &body, key).await?;
        RuntimeAuthorityRepository::retained_admission_fence(conn, record.id)
            .await?
            .ensure_fresh_on(conn)
            .await?;
        Ok(controls)
    }
}

// The immutable row and its canonical digest attest absence, not read authority.
fn require_uncontrolled_body(
    value: &Value,
    expected: &str,
    execution: Id,
    admission: Id,
) -> Result<()> {
    bounded_body(value)?;
    if hash(value)? != expected {
        return Err(denied());
    }
    let body: Body = serde_json::from_value(value.clone()).map_err(|_| denied())?;
    if body.execution != execution
        || body.admission != admission
        || !body.controls.is_empty()
        || hash(&serde_json::to_value(&body)?)? != expected
    {
        return Err(denied());
    }
    Ok(())
}

#[cfg(test)]
mod public_source_control_tests {
    use super::*;

    fn original() -> Value {
        serde_json::json!({"execution":1,"admission":2,"config":{},"fields":[],"contributors":[],"schema":{}})
    }

    #[test]
    fn keyless_absence_requires_canonical_uncontrolled_body() {
        let value = original();
        assert!(require_uncontrolled_body(&value, &hash(&value).unwrap(), 1, 2).is_ok());
        assert!(require_uncontrolled_body(&value, "wrong digest", 1, 2).is_err());
        assert!(require_uncontrolled_body(&value, &hash(&value).unwrap(), 3, 2).is_err());
        assert!(require_uncontrolled_body(&value, &hash(&value).unwrap(), 1, 3).is_err());
        for controls in [
            serde_json::json!([]),
            serde_json::json!([{}]),
            serde_json::json!({}),
            Value::Null,
        ] {
            let mut value = original();
            value["controls"] = controls;
            assert!(require_uncontrolled_body(&value, &hash(&value).unwrap(), 1, 2).is_err());
        }
    }
}

async fn saved(
    conn: &mut PgConnection,
    admission: Id,
) -> Result<Option<(Id, Value, String, String)>> {
    Ok(sqlx::query_as("SELECT id,body,body_digest,encryption_key_hash FROM runtime_accepted_input WHERE admission = $1").bind(admission).fetch_optional(conn).await?)
}
fn validate_saved(body: &Value, expected: &str, key_hash: &str, key: &str) -> Result<()> {
    bounded_body(body)?;
    if hash(body)? != expected || key_hash != crate::crypto::hash_encryption_key(key) {
        return Err(denied());
    }
    Ok(())
}
async fn load_body(conn: &mut PgConnection, execution: Id, admission: Id) -> Result<Option<Body>> {
    let config: Option<Option<Value>> =
        sqlx::query_scalar("SELECT config FROM execution WHERE id = $1")
            .bind(execution)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(config) = config else {
        return Ok(None);
    };
    let config = config.ok_or_else(denied)?;
    let mut fields = fields(conn, InputEntityKind::ExecutionConfig.as_str(), execution).await?;
    normalize_delivered(conn, execution, admission, &mut fields).await?;
    let contributors = contributors(conn, execution, admission).await?;
    let schema:Option<(Value,String)>=sqlx::query_as("SELECT contract,binding_digest FROM runtime_schema_binding WHERE entity_kind = 'execution' AND entity_id = $1").bind(execution).fetch_optional(&mut *conn).await?;
    let (schema, expected) = schema.ok_or_else(denied)?;
    if hash(&schema)? != expected {
        return Err(denied());
    }
    Ok(Some(Body {
        execution,
        admission,
        config,
        fields,
        contributors,
        schema,
        controls: controls::load(conn, execution, admission).await?,
    }))
}
async fn fields(conn: &mut PgConnection, kind: &str, id: Id) -> Result<Vec<Field>> {
    let values =
        ExecutionSecretValueRepository::find_stored_by_entity(&mut *conn, kind, id).await?;
    if values.len() > 256 {
        return Err(denied());
    }
    Ok(values.into_iter().map(Field::from).collect())
}
async fn contributors(
    conn: &mut PgConnection,
    execution: Id,
    admission: Id,
) -> Result<Vec<Contributor>> {
    let rows:Vec<(String,Id,String,Id,Value,String)>=sqlx::query_as("SELECT kind,item,name,expected,body,digest FROM (SELECT 'execution'::TEXT AS kind,0::BIGINT AS item,''::TEXT AS name,1::BIGINT AS expected,authority AS body,authority_digest AS digest FROM recorded_execution_input_authority WHERE owner_kind = 'execution' AND owner_id = $1 UNION ALL SELECT 'rule'::TEXT,0::BIGINT,''::TEXT,1::BIGINT,authority,authority_digest FROM runtime_input_authority WHERE owner_kind = 'execution' AND owner_id = $1 UNION ALL SELECT 'queue'::TEXT,item,contributor,expected_items::BIGINT,authority,authority_digest FROM recorded_queue_execution_input WHERE execution = $1) originals ORDER BY kind,item,name LIMIT $2")
        .bind(execution).bind(ACCEPTED_BATCH_PROBE_LIMIT + 2).fetch_all(&mut *conn).await?;
    if rows.len() > MAX_ACCEPTED_BATCH_ITEMS + 2 {
        return Err(denied());
    }
    let authority: Value =
        sqlx::query_scalar("SELECT authority FROM runtime_authority_admission WHERE id = $1")
            .bind(admission)
            .fetch_one(&mut *conn)
            .await?;
    let authority: crate::runtime_authority::SelectedRuntimeAuthority =
        serde_json::from_value(authority)?;
    use crate::runtime_authority::RequestAttribution;
    let (items, inherited) = match authority.attribution {
        RequestAttribution::QueueBatch { items, .. } => {
            (items.keys().copied().collect::<Vec<_>>(), false)
        }
        RequestAttribution::ParentExecution { .. } => (vec![], true),
        _ => (vec![], false),
    };
    let recorded_items: std::collections::BTreeSet<_> = rows
        .iter()
        .filter(|row| row.0 == "queue")
        .map(|row| row.1)
        .collect();
    let missing = items
        .iter()
        .copied()
        .filter(|item| !recorded_items.contains(item))
        .collect::<Vec<_>>();
    let queue_count = rows.iter().filter(|row| row.0 == "queue").count() + missing.len();
    if !items.is_empty()
        && rows
            .iter()
            .any(|row| row.0 == "queue" && items.binary_search(&row.1).is_err())
    {
        return Err(denied());
    }
    if items.is_empty() && !inherited && rows.iter().any(|row| row.0 == "queue") {
        return Err(denied());
    }
    if items.is_empty() && rows.is_empty() {
        return Err(denied());
    }
    let mut result = Vec::new();
    for (kind, item, name, expected, body, digest) in rows {
        if hash(&body)? != digest
            || (kind == "queue" && usize::try_from(expected).ok() != Some(queue_count))
        {
            return Err(denied());
        }
        result.push(Contributor {
            kind,
            item,
            name,
            expected,
            body,
            digest,
        });
    }
    for item in missing {
        result.push(Contributor {
            kind: "queue".into(),
            item,
            name: "$missing".into(),
            expected: queue_count as Id,
            body: Value::Null,
            digest: hash(&Value::Null)?,
        });
    }
    result.sort_by(|a, b| (&a.kind, a.item, &a.name).cmp(&(&b.kind, b.item, &b.name)));
    if result.is_empty() || queue_count > MAX_ACCEPTED_BATCH_ITEMS {
        return Err(denied());
    }
    Ok(result)
}

/// A workflow child seals the original contributors of its exact parent.
/// Subsequent use checks the child's authenticated seal and the retained
/// admission lineage, independently of the parent's mutable execution row.
async fn validate_inherited_queue_contributors(
    conn: &mut PgConnection,
    record: &RuntimeAdmissionRecord,
    body: &Body,
    key: &str,
) -> Result<()> {
    let crate::runtime_authority::RequestAttribution::ParentExecution {
        execution_id: parent,
    } = &record.authority.attribution
    else {
        return Ok(());
    };
    let inherited: Vec<_> = body
        .contributors
        .iter()
        .filter(|contributor| contributor.kind == "queue")
        .collect();
    let parent_record = RuntimeAuthorityRepository::execution_admission(conn, *parent)
        .await?
        .ok_or_else(denied)?;
    if let Some((_, original, digest, key_hash)) = saved(conn, parent_record.id).await? {
        validate_saved(&original, &digest, &key_hash, key)?;
        let original: Body = serde_json::from_value(original)?;
        if original.execution == *parent
            && original.admission == parent_record.id
            && original
                .contributors
                .iter()
                .filter(|contributor| contributor.kind == "queue")
                .eq(inherited)
        {
            return Ok(());
        }
        return Err(denied());
    }
    let parent_has_queue: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM recorded_queue_execution_input WHERE execution=$1)",
    )
    .bind(parent)
    .fetch_one(conn)
    .await?;
    if inherited.is_empty() && !parent_has_queue {
        Ok(())
    } else {
        Err(denied())
    }
}
fn restore(body: &Body, key: &str) -> Result<Value> {
    let expected = crate::crypto::hash_encryption_key(key);
    if body
        .fields
        .iter()
        .any(|field| field.encryption_key_hash.as_deref() != Some(expected.as_str()))
    {
        return Err(denied());
    }
    crate::secret_values::restore_secret_values(
        body.config.clone(),
        &body.fields.iter().map(Field::stored).collect::<Vec<_>>(),
        key,
    )
}
fn delivery_provenance(receipt: Id, path: &str) -> SecretProvenance {
    SecretProvenance {
        origins: vec![SecretOrigin::Entity {
            entity_type: "declared_input:execution_config:value".into(),
            entity_id: receipt,
            path: path.into(),
        }],
        templates: vec![],
    }
}
async fn normalize_delivered(
    conn: &mut PgConnection,
    execution: Id,
    admission: Id,
    current: &mut [Field],
) -> Result<()> {
    let Some((id, body, expected, _)) = saved(conn, admission).await? else {
        return Ok(());
    };
    if hash(&body)? != expected {
        return Err(denied());
    }
    let body: Body = serde_json::from_value(body)?;
    if body.execution != execution || body.admission != admission {
        return Err(denied());
    }
    let mappings:Vec<(String,Id)>=sqlx::query_as("SELECT json_path,receipt FROM runtime_accepted_input_delivery WHERE accepted = $1 ORDER BY json_path").bind(id).fetch_all(&mut *conn).await?;
    for field in current {
        let original = body
            .fields
            .iter()
            .find(|original| original.json_path == field.json_path)
            .ok_or_else(denied)?;
        if let Some((_, receipt)) = mappings.iter().find(|(path, _)| path == &field.json_path) {
            let reference = delivery_provenance(*receipt, &field.json_path);
            let linked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runtime_input_receipt_accepted WHERE receipt = $1 AND accepted = $2)").bind(receipt).bind(id).fetch_one(&mut *conn).await?;
            let (_, site) =
                InheritedInputRepository::receipt_source_site(conn, &reference.origins[0]).await?;
            if !linked
                || site.execution != execution
                || site.kind != InputEntityKind::ExecutionConfig
                || site.purpose != InputSitePurpose::Value
                || site.path != field.json_path
                || field.source_kind != "provenance"
                || field.source_ref.as_deref() != Some(serde_json::to_string(&reference)?.as_str())
            {
                return Err(denied());
            }
            field.source_kind = original.source_kind.clone();
            field.source_ref = original.source_ref.clone();
        }
        if &*field != original {
            return Err(denied());
        }
    }
    Ok(())
}
#[expect(
    clippy::too_many_arguments,
    reason = "Validate each recorded queue identity and provenance field explicitly"
)]
async fn validate_local_queue_source(
    conn: &mut PgConnection,
    queue: Id,
    reference: &str,
    pack: Option<&str>,
    item: Id,
    path: &str,
    key: &str,
    declared: &[SecretOrigin],
) -> Result<()> {
    let row:Option<(Id,String,Option<String>,Value)>=sqlx::query_as("SELECT i.queue,i.queue_ref,q.pack_ref,i.payload FROM work_queue_item i JOIN work_queue q ON q.id = i.queue WHERE i.id = $1 FOR SHARE OF i,q").bind(item).fetch_optional(&mut *conn).await?;
    let (actual, actual_ref, actual_pack, payload) = row.ok_or_else(denied)?;
    if actual != queue || actual_ref != reference || actual_pack.as_deref() != pack {
        return Err(denied());
    }
    // A local queue origin cannot hide a Key/generic parent behind a queue label.
    let source = fields(conn, crate::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, item).await?;
    let restored = crate::secret_values::restore_secret_values(
        payload,
        &source.iter().map(Field::stored).collect::<Vec<_>>(),
        key,
    )?;
    if restored.pointer(path).is_none() {
        return Err(denied());
    }
    for field in source
        .iter()
        .filter(|field| overlaps(&field.json_path, path))
    {
        for origin in field.provenance()?.origins {
            match origin {
                SecretOrigin::Local { source_kind, .. } if source_kind == "parameter_schema" => {}
                SecretOrigin::QueueItem {
                    item_id,
                    queue_id,
                    path: original,
                    ..
                } if item_id == item && queue_id == queue && original == path => {}
                other if declared.contains(&other) => {}
                _ => return Err(denied()),
            }
        }
    }
    Ok(())
}
fn contains(parent: &str, path: &str) -> bool {
    parent == path
        || parent.is_empty()
        || path
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
}
fn overlaps(a: &str, b: &str) -> bool {
    contains(a, b) || contains(b, a)
}
fn hash(value: &Value) -> Result<String> {
    digest(value).map_err(|_| denied())
}
fn queue_contributor_count(value: &Value) -> usize {
    value
        .get("contributors")
        .and_then(Value::as_array)
        .map_or(0, |contributors| {
            contributors
                .iter()
                .filter(|root| root.get("kind").and_then(Value::as_str) == Some("queue"))
                .count()
        })
}
fn bounded_body(value: &Value) -> Result<()> {
    let queue_contributors = queue_contributor_count(value);
    if queue_contributors > MAX_ACCEPTED_BATCH_ITEMS
        || serde_json::to_vec(value)?.len() > batch_proof_budget(queue_contributors)
    {
        return Err(denied());
    }
    Ok(())
}

fn denied() -> Error {
    Error::PermissionDenied(
        "Accepted input field, contributor manifest or acceptance seal does not match".into(),
    )
}
fn typed_receipt(origin: &SecretOrigin) -> bool {
    matches!(origin,SecretOrigin::Entity {entity_type,..} if entity_type.starts_with("declared_input:"))
}

/// Exactly one canonical JSON pointer segment, including escaped '/' and '~'.
fn config_key(path: &str) -> Option<String> {
    let segment = path.strip_prefix('/')?;
    if segment.contains('/') {
        return None;
    }
    let key = segment.replace("~1", "/").replace("~0", "~");
    (key.replace('~', "~0").replace('/', "~1") == segment).then_some(key)
}

fn require_field_selection(path: &str, selected: bool, config: &Value) -> Result<()> {
    if selected {
        return Ok(());
    }
    let object = config.as_object().ok_or_else(denied)?;
    if !path.is_empty() && !config_key(path).is_some_and(|key| object.contains_key(&key)) {
        return Err(denied());
    }
    Ok(())
}

#[cfg(test)]
mod config_root_tests {
    use super::{config_key, require_field_selection};

    #[test]
    fn public_config_requires_root_or_actual_top_level_key() {
        let config = serde_json::json!({"public": {"nested": 1}, "a/b~c": null, "": 2});
        assert!(require_field_selection("", false, &config).is_ok());
        assert!(require_field_selection("", true, &config).is_ok());
        assert!(require_field_selection("/public", false, &config).is_ok());
        assert!(require_field_selection("/a~1b~0c", false, &config).is_ok());
        assert!(require_field_selection("/", false, &config).is_ok());
        assert!(require_field_selection("/unknown", false, &config).is_err());
        assert!(require_field_selection("/public/nested", false, &config).is_err());
        assert!(require_field_selection("/secret/nested", true, &config).is_ok());
        assert!(require_field_selection("", false, &serde_json::json!([])).is_err());
    }

    #[test]
    fn config_path_requires_one_canonical_pointer_segment() {
        assert_eq!(config_key("/a~1b~0c").as_deref(), Some("a/b~c"));
        assert_eq!(config_key("/a~01b").as_deref(), Some("a~1b"));
        assert_eq!(config_key("/").as_deref(), Some(""));
        for path in ["", "public", "/a/b", "/a~", "/a~2b", "//"] {
            assert!(config_key(path).is_none(), "{path}");
        }
    }
}
