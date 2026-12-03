//! Sensor Service
//!
//! Main service orchestrator that coordinates sensor management
//! and rule lifecycle listening.
//!
//! Shutdown drains processes and staged files before withdrawing worker
//! registration and closing the service connections.

use crate::rule_lifecycle_listener::RuleLifecycleListener;
use crate::sensor_manager::{SensorManager, SensorManagerConfig};
use crate::sensor_worker_registration::SensorWorkerRegistration;
use anyhow::{Context, Result};
use attune_common::agent_runtime_detection::DetectedRuntime;
use attune_common::auth::WorkerTokenProvider;
use attune_common::config::Config;
use attune_common::db::Database;
use attune_common::mq::MessageQueue;
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Sensor Service state
#[derive(Clone)]
pub struct SensorService {
    inner: Arc<SensorServiceInner>,
}

struct SensorServiceInner {
    config: Config,
    db: PgPool,
    mq: MessageQueue,
    sensor_manager: Arc<SensorManager>,
    rule_lifecycle_listener: Arc<RuleLifecycleListener>,
    sensor_worker_registration: Arc<RwLock<SensorWorkerRegistration>>,
    heartbeat_interval: u64,
    heartbeat_task: Mutex<Option<HeartbeatTask>>,
    detected_runtimes: RwLock<Option<Vec<DetectedRuntime>>>,
}

struct HeartbeatTask {
    cancellation: CancellationToken,
    handle: JoinHandle<()>,
}

const HEARTBEAT_STOP_TIMEOUT: Duration = Duration::from_secs(5);

impl SensorService {
    async fn sync_worker_metrics(
        sensor_manager: &SensorManager,
        registration: &RwLock<SensorWorkerRegistration>,
        cancellation: &CancellationToken,
        budget: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + budget;
        let Some(mut registration) = cancellation
            .run_until_cancelled(tokio::time::timeout_at(deadline, registration.write()))
            .await
            .transpose()
            .context("Sensor worker metrics registration lock timed out")?
        else {
            return Ok(());
        };
        let Some(metrics) = sensor_manager
            .activity_metrics(cancellation, deadline)
            .await?
        else {
            return Ok(());
        };
        let update = async {
            registration
                .sync_capabilities([
                    (
                        "sensor_processes_monitored",
                        json!(metrics.monitored_sensors),
                    ),
                    ("sensor_processes_running", json!(metrics.running_sensors)),
                    ("active_rules", json!(metrics.active_rules)),
                ])
                .await
                .map_err(anyhow::Error::from)
        };
        if let Some(result) = cancellation
            .run_until_cancelled(tokio::time::timeout_at(deadline, update))
            .await
        {
            result.context("Sensor worker metrics write timed out")??;
        }
        Ok(())
    }

    /// Create a new sensor service
    pub async fn new(config: Config) -> Result<Self> {
        let child_environment =
            attune_common::child_process_environment::ChildProcessEnvironment::capture_for_service(
                config
                    .sensor
                    .as_ref()
                    .map(|sensor| sensor.passthrough_env.as_slice())
                    .unwrap_or(&[]),
                config.artifacts.transport == attune_common::artifact_transport::TransportMode::Api,
            )
            .await?;
        Self::new_with_child_environment(config, child_environment).await
    }

    pub async fn new_with_child_environment(
        config: Config,
        child_environment: attune_common::child_process_environment::ChildProcessEnvironment,
    ) -> Result<Self> {
        let child_environment = child_environment.with_preparation_storage(&config.storage);
        info!("Initializing Sensor Service");
        config.validate_deployed_pack_transport()?;
        config.validate_deployed_artifact_transport()?;
        let configured_api_url = std::env::var("ATTUNE_API_URL").ok();
        if config.packs.transport == attune_common::artifact_transport::TransportMode::Api {
            attune_common::pack_transport::validate_api_pack_transport(
                configured_api_url.as_deref(),
                config
                    .security
                    .jwt_secret
                    .as_deref()
                    .is_some_and(|secret| !secret.trim().is_empty()),
            )?;
        }
        if config.artifacts.transport == attune_common::artifact_transport::TransportMode::Api {
            attune_common::artifact_transport::validate_api_artifact_transport(
                configured_api_url.as_deref(),
                config
                    .security
                    .jwt_secret
                    .as_deref()
                    .is_some_and(|secret| !secret.trim().is_empty()),
            )?;
        }
        let (api_url, insecure_artifact_http_origin) = select_sensor_api_endpoint(
            configured_api_url.as_deref(),
            &config.server,
            config
                .sensor
                .as_ref()
                .and_then(|sensor| sensor.insecure_artifact_http_origin.as_deref()),
        )?;

        use attune_common::artifact_transport::{
            detect_transport_mode, ApiTransport, TransportMode,
        };
        let artifact_mode = match &config.artifacts.transport {
            TransportMode::Auto => detect_transport_mode(&config.artifacts_dir),
            mode => mode.clone(),
        };
        ApiTransport::validate_staged_recovery_endpoint(
            &api_url,
            insecure_artifact_http_origin.as_deref(),
        )?;

        // Connect to database
        info!("Connecting to database...");
        let database = Database::new_named(
            &config.database,
            attune_common::db::ConnectionIdentity::for_process("sensor", "main"),
        )
        .await?;
        let db = database.pool().clone();
        info!("Database connection established");

        // Connect to message queue
        info!("Connecting to message queue...");
        let mq_config = config
            .message_queue
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Message queue configuration is required"))?;
        let mq = MessageQueue::connect(&mq_config.url).await?;
        info!("Message queue connection established");

        // Setup common message queue infrastructure (exchanges and DLX)
        let mq_setup_config = attune_common::mq::MessageQueueConfig::default();
        match mq
            .get_connection()
            .setup_common_infrastructure(&mq_setup_config)
            .await
        {
            Ok(_) => info!("Common message queue infrastructure setup completed"),
            Err(e) => {
                warn!(
                    "Failed to setup common MQ infrastructure (may already exist): {}",
                    e
                );
            }
        }

        // Setup sensor-specific queues and bindings
        match mq
            .get_connection()
            .setup_sensor_infrastructure(&mq_setup_config)
            .await
        {
            Ok(_) => info!("Sensor message queue infrastructure setup completed"),
            Err(e) => {
                warn!(
                    "Failed to setup sensor MQ infrastructure (may already exist): {}",
                    e
                );
            }
        }

        // Create service components
        info!("Creating service components...");

        // Initialize pack file transport
        let mq_url = std::env::var("ATTUNE_MQ_URL").unwrap_or_else(|_| {
            config
                .message_queue
                .as_ref()
                .map(|mq| mq.url.clone())
                .unwrap_or_else(|| "amqp://guest:guest@127.0.0.1:5672".to_string())
        });

        let jwt_config = attune_common::auth::jwt::JwtConfig {
            secret: config
                .security
                .jwt_secret
                .clone()
                .unwrap_or_else(|| "insecure_default_secret_change_in_production".to_string()),
            access_token_expiration: config.security.jwt_access_expiration as i64,
            refresh_token_expiration: config.security.jwt_refresh_expiration as i64,
        };

        let worker_token_provider = Arc::new(WorkerTokenProvider::new(
            1,
            format!("sensor-{}", uuid::Uuid::new_v4()),
            jwt_config,
        ));

        let pack_transport: Arc<dyn attune_common::pack_transport::PackFileTransport> = {
            let transport =
                attune_common::pack_transport::build_pack_transport_with_worker_token_provider(
                    &config.packs_base_dir,
                    &config.runtime_envs_dir,
                    configured_api_url.as_deref(),
                    Some(worker_token_provider.clone()),
                    &config.packs.transport,
                )?;
            info!(
                "Pack file transport initialized: mode={}",
                transport.transport_mode()
            );
            Arc::from(transport)
        };

        let artifact_transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport> = {
            let transport =
                attune_common::artifact_transport::build_transport_with_worker_token_provider(
                    &config.artifacts_dir,
                    Some(&api_url),
                    Some(worker_token_provider.clone()),
                    &artifact_mode,
                )?;
            info!(
                "Artifact file transport initialized for sensor logs: mode={}",
                transport.transport_mode()
            );
            Arc::from(transport)
        };

        let default_sensor_log_config = crate::sensor_log::SensorLogConfig::default();
        let sensor_log_config = crate::sensor_log::SensorLogConfig {
            generation_binding_id: None,
            max_bytes: config.artifacts.sensor_log_max_bytes,
            max_files: config.artifacts.sensor_log_max_files,
            segment_writer: config.artifacts.log_segment_writer_config(),
            ..default_sensor_log_config
        };

        let notifier_ws_url = resolve_notifier_ws_url(&config).await?;
        let allow_insecure_notifier_ws = config
            .sensor
            .as_ref()
            .map(|sensor| sensor.allow_insecure_notifier_ws)
            .unwrap_or(false);
        let sensor_worker_registration = SensorWorkerRegistration::new(db.clone(), &config)
            .with_child_environment(child_environment.clone())
            .with_incarnation(worker_token_provider.instance_id());
        let worker_name = sensor_worker_registration.worker_name().to_string();

        let sensor_manager = Arc::new(SensorManager::new(
            db.clone(),
            SensorManagerConfig {
                encryption_key: config.security.encryption_key.clone(),
                child_environment,
                api_url,
                worker_token_provider: Some(worker_token_provider),
                notifier_ws_url,
                allow_insecure_notifier_ws,
                insecure_artifact_http_origin,
                mq_url,
                log_level: config.log.level.clone(),
                log_format: config.log.format.clone(),
                packs_base_dir: config.packs_base_dir.clone(),
                runtime_envs_dir: config.runtime_envs_dir.clone(),
                pack_transport: pack_transport.clone(),
                artifact_transport,
                sensor_log_config,
                mirror_runtime_stdout_to_stdio: config.log.mirror_runtime_stdout_to_stdio,
                mirror_runtime_stderr_to_stdio: config.log.mirror_runtime_stderr_to_stdio,
                worker_name,
            },
        ));

        // Create rule lifecycle listener
        let rule_lifecycle_listener = Arc::new(RuleLifecycleListener::new(
            mq.get_connection().clone(),
            sensor_manager.clone(),
        ));

        let heartbeat_interval = config
            .sensor
            .as_ref()
            .map(|s| s.heartbeat_interval)
            .unwrap_or(30);

        Ok(Self {
            inner: Arc::new(SensorServiceInner {
                config,
                db,
                mq,
                sensor_manager,
                rule_lifecycle_listener,
                sensor_worker_registration: Arc::new(RwLock::new(sensor_worker_registration)),
                heartbeat_interval,
                heartbeat_task: Mutex::new(None),
                detected_runtimes: RwLock::new(None),
            }),
        })
    }

    /// Pass agent-detected runtimes (with versions) to be stored in worker
    /// capabilities at registration time. Used by `attune-sensor-agent`.
    pub async fn with_detected_runtimes(self, runtimes: Vec<DetectedRuntime>) -> Self {
        *self.inner.detected_runtimes.write().await = Some(runtimes);
        self
    }

    /// Start the sensor service
    ///
    /// Spawns background tasks (heartbeat, rule listener, sensor manager) and returns.
    /// The caller is responsible for blocking on shutdown signals and calling `stop()`.
    pub async fn start(&self) -> Result<()> {
        let result = self.start_with_shutdown(CancellationToken::new()).await;
        if result.is_err() {
            self.stop_worker_heartbeat(HEARTBEAT_STOP_TIMEOUT).await;
        }
        result
    }

    pub(crate) async fn start_with_shutdown(&self, shutdown: CancellationToken) -> Result<()> {
        info!("Starting Sensor Service");

        // Register sensor worker
        info!("Registering sensor worker...");
        // If running as agent with auto-detected runtimes, push them into
        // capabilities BEFORE registration so they survive into the DB.
        let detected = self.inner.detected_runtimes.write().await.take();
        if let Some(detected) = detected {
            let mut reg = self.inner.sensor_worker_registration.write().await;
            info!(
                "Sensor agent mode: storing {} detected interpreter(s) in capabilities",
                detected.len()
            );
            reg.set_detected_runtimes(detected);
            reg.set_agent_mode(true);
        }
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let worker_id = self
            .inner
            .sensor_worker_registration
            .write()
            .await
            .register(&self.inner.config)
            .await?;
        if shutdown.is_cancelled() {
            return Ok(());
        }
        info!("Sensor worker registered with ID: {}", worker_id);
        self.inner.sensor_manager.set_worker_id(worker_id);

        // Start rule lifecycle listener
        info!("Starting rule lifecycle listener...");
        if let Err(e) = self.inner.rule_lifecycle_listener.start().await {
            error!("Failed to start rule lifecycle listener: {}", e);
            return Err(e);
        }
        info!("Rule lifecycle listener started");

        // Keep the registration live while initial sensor launches prepare runtimes.
        let sensor_manager = self.inner.sensor_manager.clone();
        let registration = self.inner.sensor_worker_registration.clone();
        let heartbeat_interval = Duration::from_secs(self.inner.heartbeat_interval);
        let heartbeat_io_budget = (heartbeat_interval / 2).min(HEARTBEAT_STOP_TIMEOUT);
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(heartbeat_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = task_cancellation.cancelled() => break,
                    _ = ticker.tick() => {}
                }

                let heartbeat = tokio::select! {
                    _ = task_cancellation.cancelled() => break,
                    result = tokio::time::timeout(heartbeat_io_budget, async {
                        registration.read().await.heartbeat().await
                    }) => result.context("Sensor worker heartbeat exceeded its time budget").and_then(|result| result.map_err(Into::into)),
                };
                if let Err(error) = heartbeat {
                    error!(%error, "Failed to send sensor worker heartbeat");
                }

                let metrics = Self::sync_worker_metrics(
                    &sensor_manager,
                    &registration,
                    &task_cancellation,
                    heartbeat_io_budget,
                )
                .await;
                if let Err(error) = metrics {
                    warn!(%error, "Failed to sync sensor worker metrics");
                }
            }

            info!("Heartbeat loop stopped");
        });
        *self.inner.heartbeat_task.lock().await = Some(HeartbeatTask {
            cancellation,
            handle,
        });

        info!("Starting sensor manager...");
        if let Err(error) = self
            .inner
            .sensor_manager
            .start_with_shutdown(shutdown.clone())
            .await
        {
            error!("Failed to start sensor manager: {}", error);
            return Err(error);
        }
        info!("Sensor manager started");

        if let Err(e) = Self::sync_worker_metrics(
            &self.inner.sensor_manager,
            &self.inner.sensor_worker_registration,
            &shutdown,
            heartbeat_io_budget,
        )
        .await
        {
            warn!("Failed to sync initial sensor worker metrics: {}", e);
        }

        info!("Sensor Service started successfully");

        Ok(())
    }

    /// Stop the sensor service gracefully
    ///
    /// Keep the worker active through the bounded child and artifact drain,
    /// then withdraw it and close the service connections.
    pub async fn stop(&self) -> Result<()> {
        let (drain, deadline) = self.begin_drain();
        let manager_result = self.drain_until(drain).await;
        let shutdown_result = self.finish_shutdown(deadline).await;
        manager_result.and(shutdown_result)
    }

    pub(crate) fn begin_drain(&self) -> (tokio::time::Instant, tokio::time::Instant) {
        let shutdown_timeout = Duration::from_secs(
            self.inner
                .config
                .sensor
                .as_ref()
                .map(|s| s.shutdown_timeout)
                .unwrap_or(30),
        );
        let deadline = tokio::time::Instant::now() + shutdown_timeout;
        let drain = deadline - (shutdown_timeout / 4).min(HEARTBEAT_STOP_TIMEOUT);
        self.inner.sensor_manager.begin_shutdown(drain);
        (drain, deadline)
    }

    pub(crate) async fn drain_until(&self, deadline: tokio::time::Instant) -> Result<()> {
        info!("Stopping Sensor Service - initiating graceful shutdown");
        let result = self.inner.sensor_manager.stop(deadline).await;
        if let Err(error) = &result {
            error!(%error, "Sensor manager shutdown was incomplete");
        }
        result
    }

    async fn stop_worker_heartbeat(&self, wait: Duration) {
        let mut heartbeat = self.inner.heartbeat_task.lock().await;
        if let Some(task) = heartbeat.as_mut() {
            stop_heartbeat_task(task, wait).await;
            *heartbeat = None;
        }
    }

    pub(crate) async fn finish_shutdown(&self, deadline: tokio::time::Instant) -> Result<()> {
        let service = self.clone();
        finish_shutdown_cleanup(deadline, async move {
            let result = service.finish_service_tasks(deadline).await;
            info!("Closing database connection...");
            service.inner.db.close().await;
            result
        })
        .await
    }

    async fn finish_service_tasks(&self, deadline: tokio::time::Instant) -> Result<()> {
        let heartbeat_wait = deadline.saturating_duration_since(tokio::time::Instant::now()) / 3;
        self.stop_worker_heartbeat(heartbeat_wait.min(HEARTBEAT_STOP_TIMEOUT))
            .await;
        let deregister = async {
            self.inner
                .sensor_worker_registration
                .read()
                .await
                .deregister()
                .await
        };
        let deregister_by = deadline.min(tokio::time::Instant::now() + HEARTBEAT_STOP_TIMEOUT);
        let deregistration = async {
            tokio::time::timeout_at(deregister_by, deregister)
                .await
                .context("Sensor worker deregistration timed out")?
                .map_err(anyhow::Error::from)
        };
        // After the manager drain, the broker cleanup can proceed while the
        // worker row is locked. Both finish before the database pool closes.
        let broker = async {
            info!("Stopping rule lifecycle listener...");
            if let Err(error) = self.inner.rule_lifecycle_listener.stop().await {
                error!(%error, "Failed to stop rule lifecycle listener");
            }
            info!("Closing message queue connection...");
            if let Err(error) = self.inner.mq.close().await {
                warn!(%error, "Error closing message queue");
            }
        };
        let (deregistration, ()) = tokio::join!(deregistration, broker);
        if let Err(error) = &deregistration {
            error!(%error, "Failed to deregister sensor worker");
        }

        deregistration
    }

    /// Get database pool
    pub fn db(&self) -> &PgPool {
        &self.inner.db
    }

    /// Get message queue
    pub fn mq(&self) -> &MessageQueue {
        &self.inner.mq
    }

    /// Get sensor manager
    pub fn sensor_manager(&self) -> Arc<SensorManager> {
        self.inner.sensor_manager.clone()
    }

    /// Get health status
    pub async fn health_check(&self) -> HealthStatus {
        // Check database connection
        if let Err(e) = sqlx::query("SELECT 1").execute(&self.inner.db).await {
            return HealthStatus::Unhealthy(format!("Database connection failed: {}", e));
        }

        // Check sensor manager health
        let active_sensors = self.inner.sensor_manager.active_count().await;
        let failed_sensors = self.inner.sensor_manager.failed_count().await;

        if active_sensors == 0 {
            return HealthStatus::Degraded("No active sensors".to_string());
        }

        if failed_sensors > 10 {
            return HealthStatus::Degraded(format!("{} sensors have failed", failed_sensors));
        }

        HealthStatus::Healthy
    }
}

async fn finish_shutdown_cleanup(
    deadline: tokio::time::Instant,
    cleanup: impl std::future::Future<Output = Result<()>> + Send + 'static,
) -> Result<()> {
    // The task owns every connection until cleanup finishes, even if the
    // caller's deadline expires before deregistration or listener shutdown.
    tokio::time::timeout_at(deadline, tokio::spawn(cleanup))
        .await
        .context("Sensor service cleanup reached the shutdown deadline")?
        .context("Sensor service cleanup task failed")?
}

async fn stop_heartbeat_task(task: &mut HeartbeatTask, wait: Duration) {
    task.cancellation.cancel();
    match tokio::time::timeout(wait, &mut task.handle).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.is_cancelled() => {}
        Ok(Err(error)) => error!("Heartbeat task failed during shutdown: {}", error),
        Err(_) => {
            warn!("Heartbeat task did not stop within {:?}; aborting", wait);
            task.handle.abort();
            let _ = (&mut task.handle).await;
        }
    }
}

/// Health status enumeration
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthStatus {
    /// Service is healthy
    Healthy,
    /// Service is degraded but operational
    Degraded(String),
    /// Service is unhealthy
    Unhealthy(String),
}

impl std::fmt::Display for HealthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HealthStatus::Healthy => write!(f, "healthy"),
            HealthStatus::Degraded(msg) => write!(f, "degraded: {}", msg),
            HealthStatus::Unhealthy(msg) => write!(f, "unhealthy: {}", msg),
        }
    }
}

async fn resolve_notifier_ws_url(config: &Config) -> Result<String> {
    let sensor_config = config.sensor.as_ref();
    let configured_url = select_notifier_ws_url(
        config,
        std::env::var("ATTUNE_NOTIFIER_WS_URL")
            .ok()
            .filter(|url| !url.trim().is_empty()),
    );

    validate_notifier_ws_url(
        configured_url.trim(),
        sensor_config
            .map(|sensor| sensor.allow_insecure_notifier_ws)
            .unwrap_or(false),
    )
    .await
}

fn select_sensor_api_endpoint(
    configured: Option<&str>,
    server: &attune_common::config::ServerConfig,
    trusted_http_origin: Option<&str>,
) -> Result<(String, Option<String>)> {
    let api_url = select_sensor_api_url(configured, server)?;
    let trusted_http_origin = trusted_http_origin
        .map(str::to_owned)
        .or_else(|| configured.is_none().then(|| api_url.clone()));
    let canonical = attune_common::http_client::validate_sensor_api_url(
        &api_url,
        trusted_http_origin.as_deref(),
    )?;
    Ok((
        canonical.as_str().trim_end_matches('/').to_owned(),
        trusted_http_origin,
    ))
}

fn select_sensor_api_url(
    configured: Option<&str>,
    server: &attune_common::config::ServerConfig,
) -> Result<String> {
    if let Some(url) = configured {
        return Ok(url.to_owned());
    }
    let host = server.host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(format!("http://localhost:{}", server.port));
    }
    let ip = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) if address.is_unspecified() => {
            std::net::Ipv4Addr::LOCALHOST.into()
        }
        Ok(std::net::IpAddr::V6(address)) if address.is_unspecified() => {
            std::net::Ipv6Addr::LOCALHOST.into()
        }
        Ok(address) if address.is_loopback() => address,
        _ => anyhow::bail!(
            "ATTUNE_API_URL is required when the API binds only to a non-loopback address"
        ),
    };
    Ok(format!(
        "http://{}",
        std::net::SocketAddr::new(ip, server.port)
    ))
}

fn select_notifier_ws_url(config: &Config, legacy_url: Option<String>) -> String {
    legacy_url
        .or_else(|| {
            config
                .sensor
                .as_ref()
                .and_then(|sensor| sensor.notifier_ws_url.clone())
        })
        // The bind address is not a client endpoint. This fallback is only for
        // a notifier running on the same host as the sensor.
        .unwrap_or_else(|| "ws://127.0.0.1:8081/ws".to_string()) // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Intentional loopback-only local fallback.
}

async fn validate_notifier_ws_url(value: &str, allow_insecure: bool) -> Result<String> {
    let url = reqwest::Url::parse(value)
        .map_err(|error| anyhow::anyhow!("invalid sensor notifier websocket URL: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("sensor notifier websocket URL must not contain credentials");
    }

    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("sensor notifier websocket URL must include a host"))?;
    match url.scheme() {
        "wss" => {}
        "ws" if allow_insecure => {}
        "ws" => {
            let port = url.port_or_known_default().ok_or_else(|| {
                anyhow::anyhow!("sensor notifier websocket URL must include a port")
            })?;
            let lookup_host = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host);
            let addresses = tokio::net::lookup_host((lookup_host, port))
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "failed to resolve sensor notifier websocket host '{host}': {error}"
                    )
                })?
                .collect::<Vec<_>>();
            if addresses.is_empty() || addresses.iter().any(|address| !address.ip().is_loopback()) {
                anyhow::bail!(
                    "non-loopback sensor notifier websocket URLs require wss:// or sensor.allow_insecure_notifier_ws=true"
                );
            }
        }
        _ => anyhow::bail!("sensor notifier websocket URL must use wss:// or ws://"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Validation error names the only accepted websocket schemes; it is not an endpoint.
    }

    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn test_health_status_display() {
        assert_eq!(HealthStatus::Healthy.to_string(), "healthy");
        assert_eq!(
            HealthStatus::Degraded("test".to_string()).to_string(),
            "degraded: test"
        );
        assert_eq!(
            HealthStatus::Unhealthy("error".to_string()).to_string(),
            "unhealthy: error"
        );
    }

    #[tokio::test]
    async fn heartbeat_stop_aborts_and_joins_an_unresponsive_task() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let task_dropped = dropped.clone();
        let mut task = HeartbeatTask {
            cancellation: CancellationToken::new(),
            handle: tokio::spawn(async move {
                let _dropped = Dropped(task_dropped);
                std::future::pending::<()>().await;
            }),
        };
        tokio::task::yield_now().await;

        let first_join = tokio::time::timeout(
            Duration::ZERO,
            stop_heartbeat_task(&mut task, Duration::from_secs(5)),
        )
        .await;
        assert!(first_join.is_err());
        stop_heartbeat_task(&mut task, Duration::ZERO).await;

        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn service_cleanup_survives_the_callers_deadline() {
        let (resume, blocked) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let result = finish_shutdown_cleanup(
            tokio::time::Instant::now() + Duration::from_secs(1),
            async move {
                blocked.await?;
                finished.send(()).unwrap();
                Ok(())
            },
        )
        .await;
        resume.send(()).expect("cleanup still owns the connections");
        tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .unwrap()
            .unwrap();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("shutdown deadline"));
    }

    #[tokio::test]
    async fn sensor_rejects_bad_api_artifact_config_before_connecting() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false},
            "sensor": {},
            "packs": {"transport": "volume"},
            "artifacts": {"transport": "api"}
        }))
        .unwrap();

        let error = match SensorService::new(config).await {
            Ok(_) => panic!("sensor startup should reject incomplete artifact API configuration"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("artifacts.transport is 'api'"));
    }

    #[test]
    fn sensor_api_fallback_matches_a_local_bind() {
        let mut server = attune_common::config::ServerConfig::default();
        for (host, expected) in [
            ("0.0.0.0", "127.0.0.1"),
            ("127.0.0.2", "127.0.0.2"),
            ("::", "[::1]"),
            ("::1", "[::1]"),
        ] {
            server.host = host.into();
            let (url, origin) = select_sensor_api_endpoint(None, &server, None).unwrap();
            assert_eq!(url, format!("http://{expected}:{}", server.port));
            assert_eq!(origin.as_deref(), Some(url.as_str()));
            assert!(select_sensor_api_endpoint(Some(&url), &server, None).is_err());
        }
        server.host = "192.0.2.1".into();
        assert!(select_sensor_api_url(None, &server)
            .unwrap_err()
            .to_string()
            .contains("ATTUNE_API_URL"));
        assert_eq!(
            select_sensor_api_url(Some("https://api.example.test"), &server).unwrap(),
            "https://api.example.test"
        );
        assert_eq!(
            select_sensor_api_endpoint(
                Some("https://API.EXAMPLE.TEST:443/gateway/ "),
                &server,
                None
            )
            .unwrap()
            .0,
            "https://api.example.test/gateway"
        );
    }

    #[tokio::test]
    async fn notifier_ws_url_allows_secure_remote_endpoint() {
        assert_eq!(
            validate_notifier_ws_url("wss://notify.example/ws", false)
                .await
                .unwrap(),
            "wss://notify.example/ws"
        );
    }

    #[tokio::test]
    async fn notifier_ws_url_allows_plaintext_only_when_every_address_is_loopback() {
        // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test for the loopback exception.
        assert!(validate_notifier_ws_url("ws://127.0.0.1:8081/ws", false)
            .await
            .is_ok());
        // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test for the IPv6 loopback exception.
        assert!(validate_notifier_ws_url("ws://[::1]:8081/ws", false)
            .await
            .is_ok());
        // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test that all localhost DNS results are loopback.
        assert!(validate_notifier_ws_url("ws://localhost:8081/ws", false)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn notifier_ws_url_requires_opt_in_for_plaintext_remote_endpoint() {
        let url = "ws://notifier:8081/ws"; // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test for rejecting non-loopback plaintext.
        assert!(validate_notifier_ws_url(url, false).await.is_err());
        assert!(validate_notifier_ws_url(url, true).await.is_ok());
    }

    #[tokio::test]
    async fn notifier_ws_url_rejects_credentials_and_malformed_hosts() {
        assert!(
            validate_notifier_ws_url("wss://user:secret@notify.example/ws", false)
                .await
                .is_err()
        );
        assert!(validate_notifier_ws_url("wss://[::1", false).await.is_err());
    }

    #[test]
    fn legacy_notifier_ws_url_takes_precedence_over_structured_config() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "sensor": {"notifier_ws_url": "wss://structured.example/ws"}
        }))
        .unwrap();

        assert_eq!(
            select_notifier_ws_url(&config, Some("wss://legacy.example/ws".to_string())),
            "wss://legacy.example/ws"
        );
    }

    #[test]
    fn missing_notifier_client_url_uses_only_loopback_fallback() {
        let config: Config = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(
            select_notifier_ws_url(&config, None),
            "ws://127.0.0.1:8081/ws" // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test for the local-only fallback.
        );
    }
}
