//! Per-sensor segmented logs.
//!
//! Each sensor instance gets its own stdout and stderr streams with
//! size-based artifact version rotation. Artifact-backed sensor logs are the authoritative
//! record. Deployments may also opt into structured stdout/stderr mirroring.
//!
//! Sensor logs use file-backed artifact metadata, with one version per rotation
//! window and immutable segments within each version.

use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStdout;
use tracing::{info, warn};

use attune_common::artifact_transport::ArtifactFileTransport;
use attune_common::manager_control::{LogChannel, ManagerControlClient, ManagerSession, OpenLog};
use attune_common::models::enums::{ArtifactClassification, RetentionPolicyType};
use attune_common::models::SensorWorkloadFence;
use attune_common::repositories::artifact::{classify_artifact, ArtifactVersionRepository};
use attune_common::repositories::log_stream::LogStreamRepository;
use attune_common::runtime_log_mirror::{RuntimeLogMirror, RuntimeLogSource, RuntimeLogStream};
use tokio::sync::watch;

/// Configuration for sensor log rotation.
#[derive(Debug, Clone)]
pub struct SensorLogConfig {
    /// Immutable admitted source for each version allocated by this process.
    pub generation_binding_id: Option<i64>,
    /// Maximum bytes per log file before rotation.
    pub max_bytes: u64,
    /// Number of legacy raw rotated files to keep when artifact versioning is unavailable.
    pub max_files: u32,
    /// Retention policy for registered sensor log artifact versions.
    pub retention_policy: RetentionPolicyType,
    /// Retention limit for registered sensor log artifact versions.
    pub retention_limit: i32,
    pub segment_writer: attune_common::log_stream::SegmentedLogConfig,
}

impl Default for SensorLogConfig {
    fn default() -> Self {
        Self {
            generation_binding_id: None,
            max_bytes: 10 * 1024 * 1024, // 10 MB
            max_files: 4,
            retention_policy: RetentionPolicyType::Versions,
            retention_limit: 4,
            segment_writer: attune_common::config::ArtifactsConfig::default()
                .log_segment_writer_config(),
        }
    }
}

impl SensorLogConfig {
    pub fn with_retention_overrides(
        &self,
        retention_policy: Option<RetentionPolicyType>,
        retention_limit: Option<i32>,
    ) -> Self {
        Self {
            retention_policy: retention_policy.unwrap_or(self.retention_policy),
            retention_limit: retention_limit.unwrap_or(self.retention_limit),
            ..self.clone()
        }
    }
}

/// A rotating log file writer for a single sensor stream (stdout or stderr).
///
/// Writes through the artifact file transport and rotates when the current
/// file exceeds `max_bytes`.
pub struct RotatingLogWriter {
    /// Relative path within artifacts_dir (e.g., `sensors/core.timer/stdout.log`).
    relative_path: String,
    /// File transport used to persist log bytes.
    transport: Arc<dyn ArtifactFileTransport>,
    current_size: u64,
    config: SensorLogConfig,
    versioning: SensorLogVersioning,
    writer: Option<attune_common::log_stream::SegmentedLogWriter>,
    active_version: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SensorLogArtifactTarget {
    artifact_id: i64,
    artifact_ref: String,
    sensor_ref: String,
    stream: String,
}

#[derive(Debug, Clone)]
pub struct SensorLogArtifacts {
    pub stdout: SensorLogArtifactTarget,
    pub stderr: SensorLogArtifactTarget,
}

enum SensorLogVersioning {
    Local {
        pool: sqlx::PgPool,
        target: SensorLogArtifactTarget,
    },
    Manager {
        api: ManagerControlClient,
        session: watch::Receiver<Arc<ManagerSession>>,
        fence: SensorWorkloadFence,
        channel: LogChannel,
        request: uuid::Uuid,
    },
}

impl RotatingLogWriter {
    pub fn new_versioned(
        transport: Arc<dyn ArtifactFileTransport>,
        sensor_ref: &str,
        stream: &str,
        config: SensorLogConfig,
        pool: sqlx::PgPool,
        target: SensorLogArtifactTarget,
    ) -> Self {
        Self {
            relative_path: format!("sensors/{}/{}.log", sensor_ref, stream),
            transport,
            current_size: 0,
            config,
            versioning: SensorLogVersioning::Local { pool, target },
            writer: None,
            active_version: None,
        }
    }

    pub(crate) fn new_managed(
        api: ManagerControlClient,
        session: watch::Receiver<Arc<ManagerSession>>,
        token: &str,
        fence: SensorWorkloadFence,
        channel: LogChannel,
    ) -> Self {
        let transport = Arc::new(api.artifact_transport(token, ""));
        Self {
            relative_path: String::new(),
            transport,
            current_size: 0,
            config: SensorLogConfig::default(),
            versioning: SensorLogVersioning::Manager {
                api,
                session,
                fence,
                channel,
                request: uuid::Uuid::new_v4(),
            },
            writer: None,
            active_version: None,
        }
    }

    /// Relative path within the artifacts directory.
    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }

    async fn ensure_writer(&mut self) -> anyhow::Result<()> {
        if self.writer.is_none() {
            self.allocate_new_version_file().await?;
        }
        Ok(())
    }

    /// Write bytes to the log stream, rotating without buffering whole lines.
    pub async fn write_bytes(&mut self, mut bytes: &[u8]) -> anyhow::Result<()> {
        while !bytes.is_empty() {
            self.ensure_writer().await?;
            if self.config.max_files > 0 && self.current_size >= self.config.max_bytes.max(1) {
                self.rotate().await?;
            }

            let take = if self.config.max_files > 0 {
                let available = self
                    .config
                    .max_bytes
                    .max(1)
                    .saturating_sub(self.current_size);
                usize::try_from(available)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len())
            } else {
                bytes.len()
            };
            if let (SensorLogVersioning::Local { pool, .. }, Some(generation), Some(version)) = (
                &self.versioning,
                self.config.generation_binding_id,
                self.active_version,
            ) {
                let mut connection = pool.acquire().await?;
                attune_common::repositories::sensor_schema::SensorSchemaRepository::attach_current_log_deliveries(
                    &mut connection, version, generation).await?;
            }
            self.writer
                .as_ref()
                .expect("writer allocated")
                .write_all(&bytes[..take])
                .await?;
            self.current_size = self.current_size.saturating_add(take as u64);
            bytes = &bytes[take..];
        }
        Ok(())
    }

    async fn rotate(&mut self) -> anyhow::Result<()> {
        self.seal_active().await?;
        self.allocate_new_version_file().await?;
        Ok(())
    }

    /// Flush and close the underlying file.
    pub async fn close(&mut self) -> anyhow::Result<()> {
        self.seal_active().await
    }

    async fn allocate_new_version_file(&mut self) -> anyhow::Result<()> {
        let (pool, target) = match &mut self.versioning {
            SensorLogVersioning::Manager {
                api,
                session,
                fence,
                channel,
                request,
            } => {
                let current = session.borrow().clone();
                let log = api
                    .open_sensor_log(
                        &current,
                        *fence,
                        &OpenLog {
                            channel: *channel,
                            request: *request,
                        },
                    )
                    .await?;
                // Keep the same request if returning the successful allocation
                // fails before the local writer is constructed.
                self.config.max_bytes = log.rotation_bytes;
                self.config.max_files = if log.rotates { 1 } else { 0 };
                let cfg = attune_common::log_stream::SegmentedLogConfig {
                    initial_segment_bytes: self
                        .config
                        .segment_writer
                        .initial_segment_bytes
                        .min(log.segment_bytes),
                    max_segment_bytes: log.segment_bytes,
                    ..self.config.segment_writer
                };
                self.writer = Some(attune_common::log_stream::SegmentedLogWriter::new(
                    self.transport.clone(),
                    log.version,
                    cfg,
                )?);
                self.active_version = Some(log.version);
                self.current_size = 0;
                *request = uuid::Uuid::new_v4();
                return Ok(());
            }
            SensorLogVersioning::Local { pool, target } => (pool, target),
        };
        let mut tx = pool.begin().await?;
        let version = ArtifactVersionRepository::create_file_backed_with_conn(
            &mut tx,
            target.artifact_id,
            &target.artifact_ref,
            "text/plain".to_string(),
            None,
            Some(serde_json::json!({
                "sensor_ref": target.sensor_ref,
                "stream": target.stream,
            })),
            Some("sensor".to_string()),
        )
        .await?;
        if let Some(binding_id) = self.config.generation_binding_id {
            attune_common::repositories::sensor_schema::SensorSchemaRepository::attach_log_version(
                &mut tx, version.id, binding_id,
            )
            .await?;
        }
        tx.commit().await?;
        info!(
            artifact_id = target.artifact_id,
            artifact_ref = %target.artifact_ref,
            version_id = version.id,
            sensor_ref = %target.sensor_ref,
            stream = %target.stream,
            "Allocated sensor runtime log artifact version"
        );

        let file_path = version
            .file_path
            .ok_or_else(|| anyhow::anyhow!("Allocated sensor log version has no file_path"))?;

        LogStreamRepository::create(
            &*pool,
            version.id,
            self.config.segment_writer.max_segment_bytes as u64,
            self.config.segment_writer.flush_interval_ms,
        )
        .await?;
        self.writer = Some(attune_common::log_stream::SegmentedLogWriter::new(
            self.transport.clone(),
            version.id,
            self.config.segment_writer,
        )?);
        self.relative_path = file_path;
        self.active_version = Some(version.id);
        self.current_size = 0;
        Ok(())
    }

    async fn seal_active(&mut self) -> anyhow::Result<()> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        writer.seal(false).await?;
        self.active_version = None;
        Ok(())
    }
}

/// Spawn a task that reads a sensor's stdout and writes to a rotating log file.
pub fn spawn_stdout_log_task(
    mut stdout: ChildStdout,
    sensor_ref: String,
    transport: Arc<dyn ArtifactFileTransport>,
    log_config: SensorLogConfig,
    pool: sqlx::PgPool,
    artifact_target: SensorLogArtifactTarget,
    mirror_source: Option<RuntimeLogSource>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut mirror = mirror_source
            .map(|source| RuntimeLogMirror::new(source, RuntimeLogStream::Stdout, None));
        let mut writer = RotatingLogWriter::new_versioned(
            transport,
            &sensor_ref,
            "stdout",
            log_config,
            pool,
            artifact_target,
        );
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut failure = None;

        loop {
            let read = match stdout.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    warn!(%error, sensor_ref = %sensor_ref, "Failed to read sensor stdout");
                    failure.get_or_insert(error.into());
                    break;
                }
            };
            let bytes = &buffer[..read];
            if let Err(e) = writer.write_bytes(bytes).await {
                warn!("Failed to write sensor {} stdout log: {}", sensor_ref, e);
                failure.get_or_insert(e);
            }
            if let Some(active_mirror) = mirror.as_mut() {
                if let Err(error) = active_mirror.push(bytes) {
                    warn!(%error, sensor_ref = %sensor_ref, "Failed to mirror sensor stdout");
                    mirror = None;
                }
            }
        }

        if let Some(mirror) = mirror.as_mut() {
            if let Err(error) = mirror.finish() {
                warn!(%error, sensor_ref = %sensor_ref, "Failed to finish mirrored sensor stdout");
            }
        }

        let sealed = writer.close().await;
        if let Err(error) = &sealed {
            warn!("Failed to seal sensor {} stdout log: {}", sensor_ref, error);
        }
        info!("Sensor {} stdout stream closed", sensor_ref);
        failure.map_or(sealed, Err)
    })
}

/// Spawn a task that reads a sensor's stderr and writes to a rotating log file.
pub fn spawn_stderr_log_task(
    mut stderr: tokio::process::ChildStderr,
    sensor_ref: String,
    transport: Arc<dyn ArtifactFileTransport>,
    log_config: SensorLogConfig,
    pool: sqlx::PgPool,
    artifact_target: SensorLogArtifactTarget,
    mirror_source: Option<RuntimeLogSource>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut mirror = mirror_source
            .map(|source| RuntimeLogMirror::new(source, RuntimeLogStream::Stderr, None));
        let mut writer = RotatingLogWriter::new_versioned(
            transport,
            &sensor_ref,
            "stderr",
            log_config,
            pool,
            artifact_target,
        );
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut failure = None;

        loop {
            let read = match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    warn!(%error, sensor_ref = %sensor_ref, "Failed to read sensor stderr");
                    failure.get_or_insert(error.into());
                    break;
                }
            };
            let bytes = &buffer[..read];
            if let Err(e) = writer.write_bytes(bytes).await {
                warn!("Failed to write sensor {} stderr log: {}", sensor_ref, e);
                failure.get_or_insert(e);
            }
            if let Some(active_mirror) = mirror.as_mut() {
                if let Err(error) = active_mirror.push(bytes) {
                    warn!(%error, sensor_ref = %sensor_ref, "Failed to mirror sensor stderr");
                    mirror = None;
                }
            }
        }

        if let Some(mirror) = mirror.as_mut() {
            if let Err(error) = mirror.finish() {
                warn!(%error, sensor_ref = %sensor_ref, "Failed to finish mirrored sensor stderr");
            }
        }

        let sealed = writer.close().await;
        if let Err(error) = &sealed {
            warn!("Failed to seal sensor {} stderr log: {}", sensor_ref, error);
        }
        info!("Sensor {} stderr stream closed", sensor_ref);
        failure.map_or(sealed, Err)
    })
}

/// Register sensor log artifacts in the database so they are discoverable
/// via the standard artifact API.
pub async fn register_sensor_log_artifacts(
    pool: &sqlx::PgPool,
    sensor_ref: &str,
    _transport: &dyn ArtifactFileTransport,
    log_config: &SensorLogConfig,
) -> anyhow::Result<SensorLogArtifacts> {
    use attune_common::models::enums::{ArtifactType, ArtifactVisibility, OwnerType};
    use attune_common::repositories::artifact::{
        ArtifactRepository, CreateArtifactInput, UpdateArtifactInput,
    };
    use attune_common::repositories::{Create, FindByRef, Update};

    let mut stdout = None;
    let mut stderr = None;

    for stream in &["stdout", "stderr"] {
        let artifact_ref = format!("sensor.{}.{}", sensor_ref, stream);
        let artifact = if let Some(existing) =
            attune_common::repositories::artifact::ArtifactRepository::find_by_ref(
                pool,
                &artifact_ref,
            )
            .await?
        {
            if existing.retention_policy != log_config.retention_policy
                || existing.retention_limit != log_config.retention_limit
                || existing.classification
                    != classify_artifact(&artifact_ref, ArtifactType::FileText)
                || existing.visibility != ArtifactVisibility::Private
            {
                ArtifactRepository::update(
                    pool,
                    existing.id,
                    UpdateArtifactInput {
                        visibility: Some(ArtifactVisibility::Private),
                        classification: Some(classify_artifact(
                            &artifact_ref,
                            ArtifactType::FileText,
                        )),
                        retention_policy: Some(log_config.retention_policy),
                        retention_limit: Some(log_config.retention_limit),
                        ..Default::default()
                    },
                )
                .await?;
            }
            existing
        } else {
            ArtifactRepository::create(
                pool,
                CreateArtifactInput {
                    r#ref: artifact_ref.clone(),
                    scope: OwnerType::Sensor,
                    owner: sensor_ref.to_string(),
                    r#type: ArtifactType::FileText,
                    visibility: ArtifactVisibility::Private,
                    classification: ArtifactClassification::RuntimeLog,
                    retention_policy: log_config.retention_policy,
                    retention_limit: log_config.retention_limit,
                    name: Some(format!("{} sensor {} log", sensor_ref, stream)),
                    description: Some(format!(
                        "Rotating {} log for sensor '{}'",
                        stream, sensor_ref
                    )),
                    content_type: Some("text/plain".to_string()),
                    data: None,
                },
            )
            .await?
        };

        let target = SensorLogArtifactTarget {
            artifact_id: artifact.id,
            artifact_ref,
            sensor_ref: sensor_ref.to_string(),
            stream: stream.to_string(),
        };
        match *stream {
            "stdout" => stdout = Some(target),
            "stderr" => stderr = Some(target),
            _ => {}
        }
    }

    Ok(SensorLogArtifacts {
        stdout: stdout.ok_or_else(|| anyhow::anyhow!("stdout log artifact target missing"))?,
        stderr: stderr.ok_or_else(|| anyhow::anyhow!("stderr log artifact target missing"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_log_defaults_keep_four_versions() {
        let config = SensorLogConfig::default();
        assert_eq!(config.max_files, 4);
        assert_eq!(config.retention_policy, RetentionPolicyType::Versions);
        assert_eq!(config.retention_limit, 4);
        assert_eq!(config.segment_writer.initial_segment_bytes, 64 * 1024);
        assert_eq!(config.segment_writer.max_segment_bytes, 1024 * 1024);
        assert_eq!(config.segment_writer.flush_interval_ms, 500);
    }

    #[test]
    fn sensor_log_retention_overrides_are_applied_independently() {
        let config = SensorLogConfig::default()
            .with_retention_overrides(Some(RetentionPolicyType::Days), Some(2));
        assert_eq!(config.max_files, 4);
        assert_eq!(config.retention_policy, RetentionPolicyType::Days);
        assert_eq!(config.retention_limit, 2);
    }
}
