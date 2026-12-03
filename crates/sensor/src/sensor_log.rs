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
use attune_common::log_stream::{LogWriterTask, SegmentedLogWriter};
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
    writer: Option<SegmentedLogWriter>,
    completion: SegmentWriterCompletion,
    active_version: Option<i64>,
    truncated: bool,
}

/// Retains the current writer while the pipe task allocates, rotates, or seals.
#[derive(Clone, Default)]
pub(crate) struct SegmentWriterCompletion(Arc<std::sync::Mutex<Option<LogWriterTask>>>);

impl SegmentWriterCompletion {
    pub(crate) fn retain_task(&self, task: LogWriterTask) {
        *self.0.lock().unwrap() = Some(task);
    }

    /// Called only after the pipe task has been joined.
    pub(crate) async fn abort_and_join(&self) -> anyhow::Result<()> {
        let task = self.0.lock().unwrap().clone();
        let Some(task) = task else {
            return Ok(());
        };
        let result = task.abort_and_join().await;
        self.0.lock().unwrap().take();
        result.map_err(Into::into)
    }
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
            completion: Default::default(),
            active_version: None,
            truncated: false,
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
            completion: Default::default(),
            active_version: None,
            truncated: false,
        }
    }

    /// Relative path within the artifacts directory.
    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }

    pub(crate) fn completion(&self) -> SegmentWriterCompletion {
        self.completion.clone()
    }

    fn install_writer(&mut self, writer: SegmentedLogWriter) {
        self.completion.retain_task(writer.task_handle());
        self.writer = Some(writer);
    }

    /// Write bytes to the log stream, rotating without buffering whole lines.
    pub async fn write_bytes(&mut self, mut bytes: &[u8]) -> anyhow::Result<()> {
        while !bytes.is_empty() {
            let ready = match self.writer {
                None => self.allocate_new_version_file().await,
                Some(_)
                    if self.config.max_files > 0
                        && self.current_size >= self.config.max_bytes.max(1) =>
                {
                    self.rotate().await
                }
                Some(_) => Ok(()),
            };
            if let Err(error) = ready {
                self.truncated = true;
                return Err(error);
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
            if let Err(error) = self.write_active(&bytes[..take]).await {
                self.truncated = true;
                return Err(error);
            }
            self.current_size = self.current_size.saturating_add(take as u64);
            bytes = &bytes[take..];
        }
        Ok(())
    }

    async fn write_active(&self, bytes: &[u8]) -> anyhow::Result<()> {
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
            .write_all(bytes)
            .await?;
        Ok(())
    }

    async fn rotate(&mut self) -> anyhow::Result<()> {
        self.close(false).await?;
        self.allocate_new_version_file().await?;
        Ok(())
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
                let writer = SegmentedLogWriter::new(self.transport.clone(), log.version, cfg)?;
                *request = uuid::Uuid::new_v4();
                self.install_writer(writer);
                self.active_version = Some(log.version);
                self.current_size = 0;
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
        self.install_writer(SegmentedLogWriter::new(
            self.transport.clone(),
            version.id,
            self.config.segment_writer,
        )?);
        self.relative_path = file_path;
        self.active_version = Some(version.id);
        self.current_size = 0;
        Ok(())
    }

    /// Flush and seal the stream, recording interruptions as truncation.
    pub async fn close(&mut self, truncated: bool) -> anyhow::Result<()> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        let sealed = writer.seal(truncated || self.truncated).await;
        self.completion.0.lock().unwrap().take();
        sealed?;
        self.truncated = false;
        self.active_version = None;
        Ok(())
    }
}

/// Spawn a task that reads a sensor's stdout and writes to a rotating log file.
pub(crate) fn spawn_stdout_log_task(
    stdout: ChildStdout,
    sensor_ref: String,
    transport: Arc<dyn ArtifactFileTransport>,
    log_config: SensorLogConfig,
    pool: sqlx::PgPool,
    artifact_target: SensorLogArtifactTarget,
    mirror_source: Option<RuntimeLogSource>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    SegmentWriterCompletion,
) {
    let writer = RotatingLogWriter::new_versioned(
        transport,
        &sensor_ref,
        "stdout",
        log_config,
        pool,
        artifact_target,
    );
    let completion = writer.completion();
    let pipe = tokio::spawn(async move {
        let mirror = mirror_source
            .map(|source| RuntimeLogMirror::new(source, RuntimeLogStream::Stdout, None));
        drain_sensor_log(stdout, writer, mirror, &sensor_ref, "stdout").await
    });
    (pipe, completion)
}

/// Spawn a task that reads a sensor's stderr and writes to a rotating log file.
pub(crate) fn spawn_stderr_log_task(
    stderr: tokio::process::ChildStderr,
    sensor_ref: String,
    transport: Arc<dyn ArtifactFileTransport>,
    log_config: SensorLogConfig,
    pool: sqlx::PgPool,
    artifact_target: SensorLogArtifactTarget,
    mirror_source: Option<RuntimeLogSource>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    SegmentWriterCompletion,
) {
    let writer = RotatingLogWriter::new_versioned(
        transport,
        &sensor_ref,
        "stderr",
        log_config,
        pool,
        artifact_target,
    );
    let completion = writer.completion();
    let pipe = tokio::spawn(async move {
        let mirror = mirror_source
            .map(|source| RuntimeLogMirror::new(source, RuntimeLogStream::Stderr, None));
        drain_sensor_log(stderr, writer, mirror, &sensor_ref, "stderr").await
    });
    (pipe, completion)
}

async fn drain_sensor_log(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    mut writer: RotatingLogWriter,
    mut mirror: Option<RuntimeLogMirror>,
    sensor_ref: &str,
    stream: &str,
) -> anyhow::Result<()> {
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut failure = None;
    let mut interrupted = false;
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                warn!(%error, sensor_ref, stream, "Failed to read sensor log");
                interrupted = true;
                failure.get_or_insert(error.into());
                break;
            }
        };
        let bytes = &buffer[..read];
        if let Err(error) = writer.write_bytes(bytes).await {
            warn!(%error, sensor_ref, stream, "Failed to write sensor log");
            failure.get_or_insert(error);
        }
        if let Some(active_mirror) = mirror.as_mut() {
            if let Err(error) = active_mirror.push(bytes) {
                warn!(%error, sensor_ref, stream, "Failed to mirror sensor log");
                mirror = None;
            }
        }
    }
    if let Some(mirror) = mirror.as_mut() {
        if let Err(error) = mirror.finish() {
            warn!(%error, sensor_ref, stream, "Failed to finish mirrored sensor log");
        }
    }
    let sealed = writer.close(interrupted).await;
    if let Err(error) = &sealed {
        warn!(%error, sensor_ref, stream, "Failed to seal sensor log");
    }
    info!(sensor_ref, stream, "Sensor log stream closed");
    failure.map_or(sealed, Err)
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

    #[tokio::test]
    async fn first_allocation_failure_retains_truncation() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
            .unwrap();
        pool.close().await;
        let transport = Arc::new(attune_common::artifact_transport::VolumeTransport::new(
            directory.path().to_str().unwrap(),
        ));
        let mut writer = RotatingLogWriter::new_versioned(
            transport,
            "fixture.sensor",
            "stdout",
            SensorLogConfig::default(),
            pool,
            SensorLogArtifactTarget {
                artifact_id: 1,
                artifact_ref: "sensor.fixture.sensor.stdout".into(),
                sensor_ref: "fixture.sensor".into(),
                stream: "stdout".into(),
            },
        );
        assert!(writer.write_bytes(b"lost opening bytes").await.is_err());
        assert!(writer.writer.is_none());
        writer.close(false).await.unwrap();
        assert!(writer.truncated);
    }

    #[tokio::test]
    async fn aborted_seal_keeps_the_segment_task_joinable() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(attune_common::artifact_transport::VolumeTransport::new(
            directory.path().to_str().unwrap(),
        ));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
            .unwrap();
        let config = SensorLogConfig::default();
        let segment = SegmentedLogWriter::new(transport.clone(), 1, config.segment_writer).unwrap();
        let mut writer = RotatingLogWriter::new_versioned(
            transport,
            "fixture.sensor",
            "stdout",
            config,
            pool,
            SensorLogArtifactTarget {
                artifact_id: 1,
                artifact_ref: "sensor.fixture.sensor.stdout".into(),
                sensor_ref: "fixture.sensor".into(),
                stream: "stdout".into(),
            },
        );
        writer.install_writer(segment);
        let completion = writer.completion();
        {
            let mut sealing = std::pin::pin!(writer.close(false));
            assert!(futures::poll!(sealing.as_mut()).is_pending());
        }
        assert!(completion.0.lock().unwrap().is_some());
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            completion.abort_and_join(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(completion.0.lock().unwrap().is_none());
    }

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
